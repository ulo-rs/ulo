//! `WsModule`'s hand-off inside a poem host served over TLS ends every `wss` connection with TLS
//! `close_notify` before the TCP close, however the connection ends: the scenarios of
//! `ulo-ws-conformance/support/tls_close.rs`. poem serves TLS through an acceptor whose accept
//! finishes the `tokio-rustls` handshake.

use std::io::Result as IoResult;
use std::net::SocketAddr;
use std::sync::Arc;

use poem::Route;
use poem::http::uri::Scheme;
use poem::listener::{Acceptor, TcpAcceptor};
use poem::web::{LocalAddr, RemoteAddr};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use ulo::app::{Bound, Connected};
use ulo::{App, BoxFuture, Signal};
use ulo_http_poem::{Embedded, Handle, endpoint};
use ulo_net::Tls;
use ulo_net::rustls::ServerConfig;
use ulo_ws::Port;

#[path = "../../ulo-ws-conformance/support/tls_close.rs"]
mod tls_close;

use tls_close::TlsHost;

struct PoemTls {
    embedded: Handle,
    config: Arc<ServerConfig>,
}

/// TCP connections, each handed to poem once its TLS handshake has finished.
struct Accepting {
    tcp: TcpAcceptor,
    tls: TlsAcceptor,
}

impl Acceptor for Accepting {
    type Io = TlsStream<<TcpAcceptor as Acceptor>::Io>;

    fn local_addr(&self) -> Vec<LocalAddr> {
        self.tcp.local_addr()
    }

    async fn accept(&mut self) -> IoResult<(Self::Io, LocalAddr, RemoteAddr, Scheme)> {
        let (stream, local, remote, scheme) = self.tcp.accept().await?;
        Ok((self.tls.accept(stream).await?, local, remote, scheme))
    }
}

impl TlsHost for PoemTls {
    const PORT: Port = Port::Http;

    fn bind(app: App<Connected>, tls: Tls) -> (App<Connected>, Self) {
        let config = tls.load(&[b"http/1.1".as_slice()]).expect("the fixture certificate loads");
        let server = Embedded::new();
        let embedded = server.handle();
        (app.bind(server), PoemTls { embedded, config })
    }

    async fn serve(self, app: App<Bound>) -> (SocketAddr, BoxFuture<'static, ()>) {
        let route = Route::new().nest("/", endpoint(&self.embedded));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("the host binds a port");
        let addr = listener.local_addr().expect("the host's listener has an address");
        listener.set_nonblocking(true).expect("the listener turns non-blocking");
        let tcp = TcpAcceptor::from_std(listener).expect("poem adopts the listener");
        let host = poem::Server::new_with_acceptor(Accepting { tcp, tls: TlsAcceptor::from(self.config) });
        let embedded = self.embedded;
        (addr, Box::pin(async move {
            let _ = ulo_http_poem::run(app, &embedded, host, route, std::future::pending::<Signal>()).await;
        }))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_the_server_sends_ends_with_close_notify() {
    tls_close::a_close_the_server_sends::<PoemTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_the_client_sends_ends_with_close_notify() {
    tls_close::a_close_the_client_sends::<PoemTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_drain_ends_with_close_notify() {
    tls_close::the_drain::<PoemTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_error_ends_with_close_notify() {
    tls_close::a_protocol_error::<PoemTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_lost_to_keep_alive_ends_with_close_notify() {
    tls_close::a_peer_lost_to_keep_alive::<PoemTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_refused_after_its_101_ends_with_close_notify() {
    tls_close::a_connection_refused_after_its_101::<PoemTls>().await;
}
