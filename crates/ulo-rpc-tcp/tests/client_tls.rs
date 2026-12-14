//! `Tcp::client_tls`: a client speaking TLS to a server with `Tcp::tls` set, the server's
//! certificate checked against the IP address or the host name the client connects to, the roots
//! named by a `ClientTls` built from a rustls configuration or from CA PEM. The server's
//! certificate is `ulo-test-certs`' self-signed one for `localhost` and `127.0.0.1`, or one a CA of
//! the test's own issued.

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ulo::{App, AppHandle, Bound, Module, ModuleDef, ModuleIdentity, Signal, controller, handlers};
use ulo_net::rustls::{self, ClientConfig, RootCertStore};
use ulo_net::{ClientTls, Tls};
use ulo_rpc::{Payload, RpcClient, Server};
use ulo_rpc_tcp::Tcp;
use ulo_runtime_tokio::Tokio;
use ulo_test_certs::{Ca, Certified, localhost};
use ulo_transport::ErrorKind;

const PATIENCE: Duration = Duration::from_secs(5);

#[controller]
struct Echo;

#[handlers]
impl Echo {
    #[ulo_rpc::message("echo")]
    async fn echo(&self, n: Payload<u32>) -> u32 {
        n.0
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

fn client_config(roots: RootCertStore) -> ClientTls {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    ClientTls::from_config(Arc::new(
        ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().expect("the default versions").with_root_certificates(roots).with_no_client_auth(),
    ))
}

fn server_link() -> Tcp {
    server_link_with(localhost())
}

fn server_link_with(cert: &Certified) -> Tcp {
    Tcp::new("127.0.0.1:0").tls(Tls::from_pem(cert.cert_pem(), cert.key_pem()))
}

async fn serving(link: Tcp) -> Result<(AppHandle, tokio::task::JoinHandle<()>, SocketAddr), ulo::StartupError> {
    let app = App::builder(Root).runtime(Tokio::current()).wire().expect("the app wires").connect().await.expect("the app connects").bind(Server::new(link)).listen().await?;
    let [bound] = app.addresses().try_into().expect("one bound address");
    assert!(bound.tls, "the server's bound address reports TLS");
    let handle = app.handle();
    let task = tokio::spawn(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    });
    Ok((handle, task, bound.addr))
}

fn client(endpoint: String, tls: ClientTls) -> RpcClient {
    RpcClient::new(Tcp::new(endpoint).client_tls(tls), Arc::new(Tokio::current()))
        .expect("the link is usable")
        .timeout(Bound::After(PATIENCE))
        .expect("a nonzero timeout")
}

/// `error`'s `Display` and that of each source under it.
fn printed(error: &(dyn Error + 'static)) -> String {
    let mut printed = String::new();
    let mut next = Some(error);
    while let Some(error) = next {
        printed.push_str(&format!("{error}\n"));
        next = error.source();
    }
    printed
}

/// A client with `client_tls` trusting the server's certificate is answered, connecting to the
/// address the certificate names and to the host name it names. Planted break: the client
/// connecting in plain TCP, which the server's handshake drops.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_with_client_tls_is_answered_by_a_tls_server() {
    let (handle, task, addr) = serving(server_link()).await.expect("the server listens");
    let config = client_config(localhost().roots());
    for endpoint in [addr.to_string(), format!("localhost:{}", addr.port())] {
        let answered: u32 = client(endpoint.clone(), config.clone()).request("echo", &7).await.unwrap_or_else(|error| panic!("a call to {endpoint}: {error}"));
        assert_eq!(answered, 7, "{endpoint}");
    }
    let _ = handle.close(Signal::new("test")).await;
    let _ = task.await;
}

/// `ClientTls::ca_pem` trusting the CA that issued the server's certificate is answered, and one
/// naming another CA fails the call `Unavailable`.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_trusting_ca_pem_is_answered_by_a_server_that_ca_issued() {
    let ca = Ca::new();
    let (handle, task, addr) = serving(server_link_with(&ca.issue(&["localhost", "127.0.0.1"]))).await.expect("the server listens");
    let answered: u32 = client(addr.to_string(), ClientTls::ca_pem(ca.cert_pem())).request("echo", &7).await.expect("a call trusting the issuing CA");
    assert_eq!(answered, 7);
    let refused =
        client(addr.to_string(), ClientTls::ca_pem(Ca::new().cert_pem())).request::<_, u32>("echo", &7).await.expect_err("a call trusting another CA was answered");
    assert_eq!(refused.kind(), ErrorKind::Unavailable, "{refused:?}");
    let _ = handle.close(Signal::new("test")).await;
    let _ = task.await;
}

/// A server certificate the client's roots do not trust fails the call `Unavailable`, the
/// handshake's error among its causes.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_certificate_the_roots_do_not_trust_fails_the_call_unavailable() {
    let (handle, task, addr) = serving(server_link()).await.expect("the server listens");
    let stranger = client_config(Ca::new().roots());
    let refused = client(addr.to_string(), stranger).request::<_, u32>("echo", &7).await.expect_err("a call to an untrusted server was answered");
    assert_eq!(refused.kind(), ErrorKind::Unavailable, "{refused:?}");
    let _ = handle.close(Signal::new("test")).await;
    let _ = task.await;
}

/// `client_tls` on a server's link is refused at `listen()`, and a host name no certificate can
/// carry, a label over 63 bytes, and CA PEM holding no certificate, where the client takes the
/// link.
#[tokio::test(flavor = "multi_thread")]
async fn client_tls_where_it_cannot_apply_is_refused_where_the_link_is_taken() {
    let config = client_config(localhost().roots());
    let refused = serving(server_link().client_tls(config.clone())).await.map(drop).expect_err("a server with `client_tls` listened");
    let text = printed(&refused);
    assert!(text.contains("`client_tls` sets a client's TLS"), "{text}");

    let long = format!("{}:7000", "a".repeat(64));
    let refused = RpcClient::new(Tcp::new(long).client_tls(config), Arc::new(Tokio::current())).map(drop).expect_err("a client on a host name no certificate carries");
    assert!(refused.to_string().contains("no name a TLS certificate can carry"), "{refused}");

    let refused = RpcClient::new(Tcp::new("127.0.0.1:7000").client_tls(ClientTls::ca_pem("not a certificate")), Arc::new(Tokio::current()))
        .map(drop)
        .expect_err("a client trusting PEM with no certificate");
    let text = printed(&refused);
    assert!(text.contains("no `CERTIFICATE` section found"), "{text}");
}
