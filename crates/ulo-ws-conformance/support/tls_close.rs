//! The TLS close scenarios every WebSocket server crate's `tests/tls_close.rs` shares, included
//! with `#[path]` from each. A server ending a `wss` connection, whichever way it ends it, sends TLS
//! `close_notify` before the TCP close, so a client reads a clean end of stream and not rustls's
//! `UnexpectedEof` ("peer closed connection without sending TLS close_notify"): a Close the
//! gateway sends, one the client sends, the drain's 1001, a protocol error's 1002 sent without
//! waiting for an answer, a peer lost to keep-alive, and a connection refused after its 101.
//!
//! Every wait is bounded by [`PATIENCE`], so a connection the server never ends fails its
//! scenario rather than hanging it.

#![allow(dead_code)]

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use ulo::app::{Bound, Connected};
use ulo::{App, AppHandle, BoxError, BoxFuture, Guard, Module, ModuleDef, ModuleIdentity, Signal};
use ulo_net::Tls;
use ulo_net::rustls::pki_types::ServerName;
use ulo_net::rustls::{self, ClientConfig};
use ulo_ws::{ConnectCx, Port, WsConnect, WsModule};

/// The longest any one wait lasts before it fails its scenario.
pub const PATIENCE: Duration = Duration::from_secs(5);

/// The code `/kick` closes with.
const KICK: u16 = 4000;

/// A WebSocket server serving TLS, as the scenarios drive it.
pub trait TlsHost: Sized + 'static {
    /// The gateways the server serves: `Port::Own` for the standalone server, `Port::Http` for one
    /// serving the HTTP server's port.
    const PORT: Port;

    /// Binds the server under test to `app`, connected and not yet listening, serving TLS with
    /// `tls` on a port the OS chooses.
    fn bind(app: App<Connected>, tls: Tls) -> (App<Connected>, Self);

    /// Serves `app`, which has listened: the address a client dials, and a future that ends once
    /// the serving has ended after the app's close.
    fn serve(self, app: App<Bound>) -> impl Future<Output = (SocketAddr, BoxFuture<'static, ()>)>;
}

/// The first address the listening app reports, and a future that serves the app until it closes:
/// what [`TlsHost::serve`] answers for a server the app binds itself.
pub fn serve_bound(app: App<Bound>) -> (SocketAddr, BoxFuture<'static, ()>) {
    let addr = app.addresses().first().expect("the server bound an address").addr;
    (addr, Box::pin(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    }))
}

/// Refuses every connection.
struct RefuseAll;

impl Guard<WsConnect> for RefuseAll {
    async fn can_activate(&self, _cx: &ConnectCx) -> Result<bool, BoxError> {
        Ok(false)
    }
}

macro_rules! gateways {
    ($port:ident) => {
        use std::time::Duration;

        use ulo::{Bound, ModuleDef, controller, handlers};
        use ulo_ws::{CloseCode, WsCx};

        use super::{KICK, RefuseAll};

        #[controller]
        struct Kick;

        #[handlers]
        #[ulo_ws::gateway(path = "/kick", port = $port)]
        impl Kick {
            /// Closes the connection from the server.
            #[ulo_ws::message("kick")]
            async fn kick(&self, cx: WsCx) -> &'static str {
                let code = CloseCode::new(KICK).expect("an application's code");
                cx.conn().close(code, "kicked").await.expect("the reason fits a Close frame");
                "closing"
            }
        }

        /// Pings every 50 ms and gives up on a peer whose Pong is 200 ms late.
        #[controller]
        struct Silent;

        #[handlers]
        #[ulo_ws::gateway(
            path = "/silent",
            port = $port,
            ping_interval = Bound::After(Duration::from_millis(50)),
            pong_timeout = Bound::After(Duration::from_millis(200)),
        )]
        impl Silent {
            #[ulo_ws::message("noop")]
            fn noop(&self) {}
        }

        /// Refuses every connection after its 101.
        #[controller]
        struct Refused;

        #[handlers]
        #[ulo_ws::gateway(path = "/refused", port = $port, refuse = close, connect_guards(value = RefuseAll))]
        impl Refused {
            #[ulo_ws::message("noop")]
            fn noop(&self) {}
        }

        pub(super) fn register(m: &mut ModuleDef<'_>) {
            m.controller::<Kick>();
            m.controller::<Silent>();
            m.controller::<Refused>();
        }
    };
}

mod own {
    gateways!(own);
}

mod http {
    gateways!(http);
}

struct Root {
    port: Port,
}

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(WsModule::for_root());
        match self.port {
            Port::Own => own::register(m),
            Port::Http => http::register(m),
        }
    }
}

struct Running {
    addr: SocketAddr,
    handle: AppHandle,
    serving: tokio::task::JoinHandle<()>,
}

async fn start<H: TlsHost>() -> Running {
    let cert = ulo_test_certs::localhost();
    let tls = Tls::from_pem(cert.cert_pem().as_bytes(), cert.key_pem().as_bytes());
    let app = App::builder(Root { port: H::PORT })
        .runtime(ulo_runtime_tokio::Tokio::current())
        .wire()
        .unwrap_or_else(|error| panic!("the app did not wire: {error}"))
        .connect()
        .await
        .unwrap_or_else(|error| panic!("the app did not connect: {error}"));
    let (app, host) = H::bind(app, tls);
    let app = app.listen().await.unwrap_or_else(|error| panic!("the app did not listen: {error}"));
    let handle = app.handle();
    let (addr, until_closed) = host.serve(app).await;
    Running { addr, handle, serving: tokio::spawn(until_closed) }
}

impl Running {
    async fn stop(self) {
        tokio::time::timeout(PATIENCE, async {
            let _ = self.handle.close(Signal::new("tls close")).await;
            let _ = self.serving.await;
        })
        .await
        .expect("the app closes in time");
    }

    /// A `wss` connection to `path`, trusting the fixture certificate.
    async fn wss(&self, path: &str) -> Wss {
        let mut config = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("the default versions")
            .with_root_certificates(ulo_test_certs::localhost().roots())
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tcp = TcpStream::connect(self.addr).await.expect("the server accepts");
        let name = ServerName::try_from("localhost").expect("a DNS name");
        let tls = within("the TLS handshake", TlsConnector::from(Arc::new(config)).connect(name, tcp))
            .await
            .expect("the TLS handshake succeeds");
        let url = format!("wss://localhost:{}{path}", self.addr.port());
        let (socket, response) = within("the upgrade", tokio_tungstenite::client_async(url, tls)).await.expect("the upgrade succeeds over TLS");
        assert_eq!(response.status(), 101, "the upgrade to {path}");
        socket
    }
}

type Wss = WebSocketStream<TlsStream<TcpStream>>;

async fn within<F: Future>(what: &str, fut: F) -> F::Output {
    tokio::time::timeout(PATIENCE, fut).await.unwrap_or_else(|_| panic!("{what} did not happen within {PATIENCE:?}"))
}

/// How a TLS connection's stream ended, as its client read it.
#[derive(Debug, PartialEq)]
enum End {
    /// `close_notify`, then the TCP close: a read answering zero bytes.
    Clean,
    /// The TCP close with no `close_notify` before it: rustls's `UnexpectedEof`.
    Truncated(String),
}

/// Reads the raw TLS stream under the WebSocket until it ends, discarding what it carries.
async fn end_of(socket: &mut Wss) -> End {
    let mut buf = [0u8; 1024];
    loop {
        match within("the end of the server's stream", socket.get_mut().read(&mut buf)).await {
            Ok(0) => return End::Clean,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return End::Truncated(error.to_string()),
            Err(error) => panic!("the stream failed other than at its end: {error}"),
        }
    }
}

/// Reads frames until the server's Close, writes the client's answer, then reads the stream to
/// its end.
async fn answer_close(socket: &mut Wss) -> (Option<u16>, End) {
    let frame: Option<CloseFrame> = loop {
        match within("the server's Close", socket.next()).await {
            Some(Ok(Message::Close(frame))) => break frame,
            Some(Ok(_)) => {}
            other => panic!("expected the server's Close, got {other:?}"),
        }
    };
    within("the client's answer", socket.flush()).await.expect("the answer is written");
    (frame.map(|frame| u16::from(frame.code)), end_of(socket).await)
}

/// A Close from the gateway (`/kick`, code 4000) ends the TLS stream with `close_notify`.
pub async fn a_close_the_server_sends<H: TlsHost>() {
    let running = start::<H>().await;
    let mut socket = running.wss("/kick").await;
    socket.send(Message::text(json!({ "event": "kick", "id": 1 }).to_string())).await.expect("the message is sent");
    let (code, end) = answer_close(&mut socket).await;
    assert_eq!(code, Some(KICK), "the gateway's Close");
    assert_eq!(end, End::Clean, "the server's end after the close handshake");
    running.stop().await;
}

/// A Close from the client, carrying no code, is answered and ends the TLS stream with
/// `close_notify`.
pub async fn a_close_the_client_sends<H: TlsHost>() {
    let running = start::<H>().await;
    let mut socket = running.wss("/kick").await;
    within("the client's Close", socket.close(None)).await.expect("the Close is written");
    let (code, end) = answer_close(&mut socket).await;
    assert_eq!(code, None, "the answer to a Close carrying no code carries none");
    assert_eq!(end, End::Clean, "the server's end after the close handshake");
    running.stop().await;
}

/// The drain's Close, code 1001, ends the TLS stream with `close_notify`.
pub async fn the_drain<H: TlsHost>() {
    let running = start::<H>().await;
    let mut socket = running.wss("/kick").await;
    let handle = running.handle.clone();
    let closing = tokio::spawn(async move { handle.close(Signal::new("tls close")).await });
    let (code, end) = answer_close(&mut socket).await;
    assert_eq!(code, Some(1001), "the drain's Close");
    assert_eq!(end, End::Clean, "the server's end after the close handshake");
    within("the app's close", async {
        let _ = closing.await;
        let _ = running.serving.await;
    })
    .await;
}

/// The server's 1002 is sent without waiting for an answer: the server ends the connection on its
/// own.
pub async fn a_protocol_error<H: TlsHost>() {
    let running = start::<H>().await;
    let mut socket = running.wss("/kick").await;
    // A masked text frame with RSV1 set, which no negotiated extension defines.
    socket.get_mut().write_all(&[0xC1, 0x80, 0, 0, 0, 0]).await.expect("the frame is written");
    socket.get_mut().flush().await.expect("the frame is flushed");
    assert_eq!(end_of(&mut socket).await, End::Clean, "the server's end after its 1002");
    running.stop().await;
}

/// A client that reads the raw stream and so answers no Ping is given up as lost, and its TLS
/// stream ends with `close_notify`.
pub async fn a_peer_lost_to_keep_alive<H: TlsHost>() {
    let running = start::<H>().await;
    let mut socket = running.wss("/silent").await;
    assert_eq!(end_of(&mut socket).await, End::Clean, "the server's end once no Pong arrived");
    running.stop().await;
}

/// A connection a connect guard refuses after its 101 is closed with 3003 and ends with
/// `close_notify`.
pub async fn a_connection_refused_after_its_101<H: TlsHost>() {
    let running = start::<H>().await;
    let mut socket = running.wss("/refused").await;
    let (code, end) = answer_close(&mut socket).await;
    assert_eq!(code, Some(3003), "the connect guard's refusal");
    assert_eq!(end, End::Clean, "the server's end after the close handshake");
    running.stop().await;
}
