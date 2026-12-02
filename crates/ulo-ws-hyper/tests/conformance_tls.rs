//! The WebSocket conformance suite on the standalone server over TLS: the host's `connect` speaks
//! TLS, so `close_ends_the_stream_with_an_end_of_file` reads the server's `close_notify`, which no
//! plain-TCP host can show.

use std::future::Future;
use std::io;
use std::sync::Arc;

use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};
use ulo::app::Connected;
use ulo::{App, BoundAddr};
use ulo_net::Tls;
use ulo_net::rustls::pki_types::ServerName;
use ulo_net::rustls::{self, ClientConfig};
use ulo_runtime_tokio::Tokio;
use ulo_ws::Port;
use ulo_ws_conformance::{Host, ws_conformance_suite};
use ulo_ws_hyper::ReadCount;

struct TlsStandalone {
    read_count: ReadCount,
}

impl Host for TlsStandalone {
    type Runtime = Tokio;
    type Stream = Compat<TlsStream<TcpStream>>;

    const PORT: Port = Port::Own;
    const CLOSES_IDLE_AT_DRAIN: bool = true;

    fn runtime() -> Tokio {
        Tokio::current()
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|error| ulo_ws_conformance::startup_failed!("a tokio runtime for the scenario: {error}"))
            .block_on(fut)
    }

    fn bind(app: App<Connected>) -> (App<Connected>, Self) {
        let cert = ulo_test_certs::localhost();
        let tls = Tls::from_pem(cert.cert_pem().as_bytes(), cert.key_pem().as_bytes());
        let server = ulo_ws_hyper::Server::new("127.0.0.1:0").tls(tls);
        let read_count = server.read_count();
        (app.bind(server), TlsStandalone { read_count })
    }

    fn connections_read(&self) -> Option<usize> {
        Some(self.read_count.get())
    }

    async fn connect(addresses: &[BoundAddr]) -> io::Result<Self::Stream> {
        let mut config = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(ulo_test_certs::localhost().roots())
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let tcp = TcpStream::connect(addresses[0].addr).await?;
        let name = ServerName::try_from("localhost").map_err(io::Error::other)?;
        let tls = TlsConnector::from(Arc::new(config)).connect(name, tcp).await?;
        Ok(tls.compat())
    }
}

ws_conformance_suite!(TlsStandalone);
