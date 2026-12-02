//! The standalone server on smol, whose listener wraps each connection with `futures-rustls`, ends
//! a `wss` connection with TLS `close_notify` before the TCP close, as `tls_close.rs` shows on
//! tokio: after the close handshake a client starts, and after a protocol error's 1002, which the
//! server sends without waiting for an answer. The client is `futures-rustls` over `async-net`,
//! writing its frames by hand, and no tokio runtime runs.

use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use async_net::TcpStream;
use futures_rustls::TlsConnector;
use futures_rustls::client::TlsStream;
use futures_util::io::{AsyncReadExt, AsyncWriteExt};
use ulo::{App, AppHandle, Module, ModuleDef, ModuleIdentity, Runtime, Signal, TaskHandle, Timer, controller, handlers};
use ulo_http_conformance::{Harness, OnSmol};
use ulo_listener_smol::SmolListener;
use ulo_net::Tls;
use ulo_net::rustls::pki_types::ServerName;
use ulo_net::rustls::{self, ClientConfig};
use ulo_test_certs::localhost;
use ulo_ws::Payload;

const PATIENCE: Duration = Duration::from_secs(5);

/// A masked Close frame carrying no code.
const CLOSE: [u8; 6] = [0x88, 0x80, 0, 0, 0, 0];

/// A masked text frame with RSV1 set, which no negotiated extension defines.
const RSV1: [u8; 6] = [0xC1, 0x80, 0, 0, 0, 0];

#[controller]
struct Echo;

#[handlers]
#[ulo_ws::gateway(path = "/echo", port = own)]
impl Echo {
    #[ulo_ws::message("echo")]
    fn echo(&self, text: Payload<String>) -> String {
        text.0
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Echo>();
    }
}

async fn within<F: Future>(timer: &dyn Timer, what: &str, fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let mut expired = timer.sleep(PATIENCE);
    poll_fn(|cx| {
        if let Poll::Ready(output) = fut.as_mut().poll(cx) {
            return Poll::Ready(output);
        }
        if expired.as_mut().poll(cx).is_ready() {
            panic!("{what} did not happen within {PATIENCE:?}");
        }
        Poll::Pending
    })
    .await
}

struct Served {
    addr: SocketAddr,
    runtime: Arc<dyn Runtime>,
    handle: AppHandle,
    serving: TaskHandle,
}

impl Served {
    async fn start() -> Served {
        let cert = localhost();
        let server = ulo_ws_hyper::ServerOn::<SmolListener>::new("127.0.0.1:0").tls(Tls::from_pem(cert.cert_pem(), cert.key_pem()));
        let app = App::builder(Root)
            .runtime(OnSmol::runtime())
            .wire()
            .unwrap_or_else(|error| panic!("the app did not wire: {error}"))
            .connect()
            .await
            .unwrap_or_else(|error| panic!("the app did not connect: {error}"));
        let runtime = Arc::clone(app.handle().runtime().expect("the app's runtime"));
        let app = app.bind(server).listen().await.unwrap_or_else(|error| panic!("the app did not listen: {error}"));
        let [bound] = app.addresses().try_into().expect("one bound address");
        let handle = app.handle();
        let serving = runtime.spawn(Box::pin(async move {
            let _ = app.serve(std::future::pending::<Signal>()).await;
        }));
        Served { addr: bound.addr, runtime, handle, serving }
    }

    /// A `wss` connection to `/echo`, past its 101.
    async fn wss(&self) -> TlsStream<TcpStream> {
        let mut config = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("the default versions")
            .with_root_certificates(localhost().roots())
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tcp = TcpStream::connect(self.addr).await.expect("the server accepts");
        let name = ServerName::try_from("localhost").expect("a DNS name");
        let mut stream = within(&*self.runtime, "the TLS handshake", TlsConnector::from(Arc::new(config)).connect(name, tcp))
            .await
            .expect("the TLS handshake succeeds");
        stream
            .write_all(
                b"GET /echo HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                  Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            )
            .await
            .expect("the upgrade request is written");
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            within(&*self.runtime, "the 101", stream.read_exact(&mut byte)).await.expect("the 101 is read");
            head.push(byte[0]);
        }
        assert!(head.starts_with(b"HTTP/1.1 101"), "the server switched protocols; answered {:?}", String::from_utf8_lossy(&head));
        stream
    }

    /// Writes `frame`, then reads the stream to its end: `Ok` with what it carried after a read
    /// answering zero bytes, which follows `close_notify`, or the read's error.
    async fn end_after(&self, stream: &mut TlsStream<TcpStream>, frame: &[u8]) -> std::io::Result<Vec<u8>> {
        stream.write_all(frame).await.expect("the frame is written");
        stream.flush().await.expect("the frame is flushed");
        let mut carried = Vec::new();
        let mut buf = [0u8; 512];
        loop {
            match within(&*self.runtime, "the end of the server's stream", stream.read(&mut buf)).await? {
                0 => return Ok(carried),
                n => carried.extend_from_slice(&buf[..n]),
            }
        }
    }

    async fn stop(self) {
        within(&*self.runtime, "the app's close", async {
            let _ = self.handle.close(Signal::new("tls close")).await;
            let _ = self.serving.await;
        })
        .await;
    }
}

#[test]
fn a_close_the_client_sends_ends_with_close_notify() {
    OnSmol::block_on(async {
        let served = Served::start().await;
        let mut stream = served.wss().await;
        let carried = served.end_after(&mut stream, &CLOSE).await.unwrap_or_else(|error| panic!("the server's end: {error}"));
        assert_eq!(carried, [0x88, 0x00], "the server's answer, a Close carrying no code");
        served.stop().await;
    });
}

#[test]
fn a_protocol_error_ends_with_close_notify() {
    OnSmol::block_on(async {
        let served = Served::start().await;
        let mut stream = served.wss().await;
        let carried = served.end_after(&mut stream, &RSV1).await.unwrap_or_else(|error| panic!("the server's end: {error}"));
        assert_eq!(carried[..4], [0x88, 0x02, 0x03, 0xEA], "the server's 1002");
        served.stop().await;
    });
}
