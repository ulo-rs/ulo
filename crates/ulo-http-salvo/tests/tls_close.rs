//! `WsModule`'s hand-off inside a salvo host served over TLS ends every `wss` connection with TLS
//! `close_notify` before the TCP close, however the connection ends: the scenarios of
//! `ulo-ws-conformance/support/tls_close.rs`. salvo serves TLS through an acceptor whose accept
//! finishes the `tokio-rustls` handshake.

use std::io::Result as IoResult;
use std::net::SocketAddr;
use std::sync::Arc;

use salvo::Router;
use salvo::conn::tcp::{TcpAcceptor, TcpCoupler};
use salvo::conn::{Accepted, Acceptor, Holding};
use salvo::fuse::ArcFuseFactory;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use ulo::app::{Bound, Connected};
use ulo::{App, BoxFuture, Signal};
use ulo_http_salvo::{Closing, Embedded, Handle, handler};
use ulo_net::Tls;
use ulo_net::rustls::ServerConfig;
use ulo_ws::Port;

#[path = "../../ulo-ws-conformance/support/tls_close.rs"]
mod tls_close;

use tls_close::TlsHost;

struct SalvoTls {
    embedded: Handle,
    config: Arc<ServerConfig>,
}

/// TCP connections, each handed to salvo once its TLS handshake has finished.
struct Accepting {
    tcp: TcpAcceptor,
    tls: TlsAcceptor,
}

type Plain = <TcpAcceptor as Acceptor>::Stream;

impl Acceptor for Accepting {
    type Coupler = TcpCoupler<TlsStream<Plain>>;
    type Stream = TlsStream<Plain>;

    fn holdings(&self) -> &[Holding] {
        self.tcp.holdings()
    }

    async fn accept(&mut self, fuse_factory: Option<ArcFuseFactory>) -> IoResult<Accepted<Self::Coupler, Self::Stream>> {
        let Accepted { stream, fusewire, local_addr, remote_addr, http_scheme, .. } = self.tcp.accept(fuse_factory).await?;
        let stream = self.tls.accept(stream).await?;
        Ok(Accepted { coupler: TcpCoupler::new(), stream, fusewire, local_addr, remote_addr, http_scheme })
    }
}

impl TlsHost for SalvoTls {
    const PORT: Port = Port::Http;

    fn bind(app: App<Connected>, tls: Tls) -> (App<Connected>, Self) {
        let config = tls.load(&[b"http/1.1".as_slice()]).expect("the fixture certificate loads");
        let server = Embedded::new();
        let embedded = server.handle();
        (app.bind(server), SalvoTls { embedded, config })
    }

    async fn serve(self, app: App<Bound>) -> (SocketAddr, BoxFuture<'static, ()>) {
        let router = Router::new().push(Router::with_path("{**rest}").goal(handler(&self.embedded)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("the host binds a port");
        let addr = listener.local_addr().expect("the host's listener has an address");
        let tcp = TcpAcceptor::try_from(listener).expect("salvo adopts the listener");
        let acceptor = Accepting { tcp, tls: TlsAcceptor::from(self.config) };
        let server = salvo::Server::new(Closing::new(&self.embedded, acceptor));
        let service = salvo::Service::new(router);
        let embedded = self.embedded;
        (addr, Box::pin(async move {
            let _ = ulo_http_salvo::run(app, &embedded, server, service, std::future::pending::<Signal>()).await;
        }))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_the_server_sends_ends_with_close_notify() {
    tls_close::a_close_the_server_sends::<SalvoTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_the_client_sends_ends_with_close_notify() {
    tls_close::a_close_the_client_sends::<SalvoTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_drain_ends_with_close_notify() {
    tls_close::the_drain::<SalvoTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_error_ends_with_close_notify() {
    tls_close::a_protocol_error::<SalvoTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_lost_to_keep_alive_ends_with_close_notify() {
    tls_close::a_peer_lost_to_keep_alive::<SalvoTls>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_refused_after_its_101_ends_with_close_notify() {
    tls_close::a_connection_refused_after_its_101::<SalvoTls>().await;
}
