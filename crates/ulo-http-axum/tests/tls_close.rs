//! `WsModule`'s hand-off inside an axum host served over TLS ends every `wss` connection with TLS
//! `close_notify` before the TCP close, however the connection ends: the scenarios of
//! `ulo-ws-conformance/support/tls_close.rs`. axum serves TLS through a listener whose accept
//! finishes the `tokio-rustls` handshake.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::serve::Listener;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tower::Layer;
use ulo::app::{Bound, Connected};
use ulo::{App, BoxFuture, Signal};
use ulo_http_axum::{Embedded, Handle, HostLayer};
use ulo_net::Tls;
use ulo_net::rustls::ServerConfig;
use ulo_ws::Port;

#[path = "../../ulo-ws-conformance/support/tls_close.rs"]
mod tls_close;

use tls_close::TlsHost;

struct AxumTls {
    embedded: Handle,
    config: Arc<ServerConfig>,
}

/// TCP connections, each handed to axum once its TLS handshake has finished; a failed handshake
/// is dropped and the next connection accepted.
struct Accepting {
    tcp: TcpListener,
    tls: TlsAcceptor,
}

impl Listener for Accepting {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, addr) = Listener::accept(&mut self.tcp).await;
            if let Ok(stream) = self.tls.accept(stream).await {
                return (stream, addr);
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Listener::local_addr(&self.tcp)
    }
}

impl TlsHost for AxumTls {
    const PORT: Port = Port::Http;

    fn bind(app: App<Connected>, tls: Tls) -> (App<Connected>, Self) {
        let config = tls.load(&[b"http/1.1".as_slice()]).expect("the fixture certificate loads");
        let server = Embedded::new();
        let embedded = server.handle();
        (app.bind(server), AxumTls { embedded, config })
    }

    async fn serve(self, app: App<Bound>) -> (SocketAddr, BoxFuture<'static, ()>) {
        let router = Router::new().fallback_service(HostLayer.layer(self.embedded.service()));
        let tcp = TcpListener::bind("127.0.0.1:0").await.expect("the host binds a port");
        let addr = tcp.local_addr().expect("the host's listener has an address");
        let serve = axum::serve(Accepting { tcp, tls: TlsAcceptor::from(self.config) }, router);
        let embedded = self.embedded;
        (addr, Box::pin(async move {
            let _ = ulo_http_axum::run(app, &embedded, serve, std::future::pending::<Signal>()).await;
        }))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_the_server_sends_ends_with_close_notify() {
    tls_close::a_close_the_server_sends::<AxumTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_the_client_sends_ends_with_close_notify() {
    tls_close::a_close_the_client_sends::<AxumTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_drain_ends_with_close_notify() {
    tls_close::the_drain::<AxumTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_error_ends_with_close_notify() {
    tls_close::a_protocol_error::<AxumTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_lost_to_keep_alive_ends_with_close_notify() {
    tls_close::a_peer_lost_to_keep_alive::<AxumTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_refused_after_its_101_ends_with_close_notify() {
    tls_close::a_connection_refused_after_its_101::<AxumTls>().await;
}
