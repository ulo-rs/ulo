//! The hand-off on the HTTP server's port, served by `ulo-http-hyper` over TLS, ends every `wss`
//! connection with TLS `close_notify` before the TCP close, however the connection ends: the
//! scenarios of `ulo-ws-conformance/support/tls_close.rs`.

use std::net::SocketAddr;

use ulo::app::{Bound, Connected};
use ulo::{App, BoxFuture};
use ulo_net::Tls;
use ulo_ws::Port;

#[path = "../../ulo-ws-conformance/support/tls_close.rs"]
mod tls_close;

use tls_close::TlsHost;

struct HttpPort;

impl TlsHost for HttpPort {
    const PORT: Port = Port::Http;

    fn bind(app: App<Connected>, tls: Tls) -> (App<Connected>, Self) {
        (app.bind(ulo_http_hyper::Server::new("127.0.0.1:0").tls(tls)), HttpPort)
    }

    async fn serve(self, app: App<Bound>) -> (SocketAddr, BoxFuture<'static, ()>) {
        tls_close::serve_bound(app)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_the_server_sends_ends_with_close_notify() {
    tls_close::a_close_the_server_sends::<HttpPort>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_the_client_sends_ends_with_close_notify() {
    tls_close::a_close_the_client_sends::<HttpPort>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_drain_ends_with_close_notify() {
    tls_close::the_drain::<HttpPort>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_error_ends_with_close_notify() {
    tls_close::a_protocol_error::<HttpPort>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_lost_to_keep_alive_ends_with_close_notify() {
    tls_close::a_peer_lost_to_keep_alive::<HttpPort>().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_refused_after_its_101_ends_with_close_notify() {
    tls_close::a_connection_refused_after_its_101::<HttpPort>().await;
}
