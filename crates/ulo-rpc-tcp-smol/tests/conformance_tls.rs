//! The RPC conformance suite over the smol TCP link with TLS on both sides, on smol: the server's
//! certificate through `Tcp::tls`, the client's configuration through `Tcp::client_tls`, trusting
//! that certificate directly. The client reaches the server through the relay `disrupt` cuts,
//! which carries the TLS bytes as they are, and checks the certificate against the relay's
//! address, `127.0.0.1`. The certificate is `ulo-test-certs`' self-signed one for `localhost` and
//! `127.0.0.1`, made when the suite runs.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use ulo::BoundAddr;
use ulo_net::Tls;
use ulo_net::rustls::{self, ClientConfig};
use ulo_rpc_conformance::relay::Relay;
use ulo_rpc_conformance::{Broker, OnSmol, startup_failed};
use ulo_rpc_tcp_smol::Tcp;
use ulo_test_certs::localhost;

struct TlsLoopback {
    relay: Relay,
}

impl Broker for TlsLoopback {
    type Harness = OnSmol;
    type Link = Tcp;

    /// The relay, on a port of its own; it learns where to forward from `client_link`, once the
    /// server is bound.
    async fn start() -> Self {
        TlsLoopback { relay: Relay::without_upstream().await }
    }

    /// Port 0, with the test certificate.
    fn link(&self) -> Tcp {
        let cert = localhost();
        Tcp::new(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).tls(Tls::from_pem(cert.cert_pem(), cert.key_pem()))
    }

    /// The server's link refusing frames over `bytes`, below the client's 1 MiB.
    fn link_with_max_frame(&self, bytes: u64) -> Option<Tcp> {
        Some(self.link().max_frame(bytes))
    }

    /// Through the relay, aimed at the address the server bound.
    fn client_link(&self, server: &[BoundAddr]) -> Tcp {
        let [bound] = server else { startup_failed!("expected one bound server address, got {server:?}") };
        assert!(bound.tls, "the server's bound address reports TLS");
        self.relay.forward_to(bound.addr);
        Tcp::new(self.relay.addr()).client_tls(client_config())
    }

    async fn disrupt(&self) {
        self.relay.cut().await;
    }

    async fn client_connections(&self) -> Option<usize> {
        Some(self.relay.open().await)
    }
}

fn client_config() -> Arc<ClientConfig> {
    let roots = localhost().roots();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Arc::new(ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().expect("the default versions").with_root_certificates(roots).with_no_client_auth())
}

ulo_rpc_conformance::conformance_suite!(TlsLoopback; not_applicable {
    a_late_opened_releases_the_held_cancel: "U17: a request and its control frames share one ordered lane, so the link holds no `cancel` for an `opened`",
    a_held_cancel_is_dropped_when_its_hold_runs_out: "U17: a request and its control frames share one ordered lane, so the link holds no `cancel` for an `opened`",
    a_held_cancel_lasts_until_its_call_s_deadline: "U17: a request and its control frames share one ordered lane, so the link holds no `cancel` for an `opened`",
});
