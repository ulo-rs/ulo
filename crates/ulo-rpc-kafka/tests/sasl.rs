//! `Kafka::sasl` against a single-node KRaft broker whose only client listener asks for SASL
//! `PLAIN`, `SCRAM-SHA-256` or `SCRAM-SHA-512`, in a container of its own per test. The broker
//! advertises a relay bound before the container starts, as `conformance.rs` does, because a Kafka
//! client connects wherever the broker's metadata says.
//!
//! `PLAIN`'s user is the broker's JAAS setting. A SCRAM user lives in the cluster's metadata, and
//! the SCRAM tests, built with the `tls` feature that librdkafka's SCRAM needs, store one through
//! the broker's plaintext inter-broker listener before the link logs in.

#![cfg(feature = "integration")]

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use futures_util::StreamExt;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use ulo::{App, Module, ModuleDef, ModuleIdentity, Secret, Signal};
use ulo_rpc::{CallHeaders, Data, Frame, Instances, Link, Pattern, ReplyTo, Subscription};
use ulo_rpc_conformance::relay::{Relay, reachable, unshadowed};
use ulo_rpc_conformance::{report, startup_failed};
use ulo_rpc_kafka::{ConnectTimedOut, Kafka, LoginRejected, SaslMechanism};

const USER: &str = "alice-sentinel";
const PASSWORD: &str = "hunter2-sentinel";
/// A user the broker knows only through the SCRAM credential a test stores, so its login cannot
/// pass as `PLAIN`'s.
#[cfg(feature = "tls")]
const SCRAM_USER: &str = "scram-sentinel";
const PORT: u16 = 9092;
/// The inter-broker listener, plaintext, through which a test stores a SCRAM credential.
const INTER_BROKER_PORT: u16 = 9094;

fn image(advertised: &str) -> testcontainers::ContainerRequest<GenericImage> {
    GenericImage::new("apache/kafka-native", "3.8.0")
        .with_exposed_port(PORT.tcp())
        .with_exposed_port(INTER_BROKER_PORT.tcp())
        .with_wait_for(WaitFor::message_on_stdout("Kafka Server started"))
        .with_env_var("CLUSTER_ID", "ulo-rpc-kafka-sasl")
        .with_env_var("KAFKA_NODE_ID", "1")
        .with_env_var("KAFKA_PROCESS_ROLES", "broker,controller")
        .with_env_var("KAFKA_CONTROLLER_QUORUM_VOTERS", "1@localhost:9093")
        .with_env_var("KAFKA_CONTROLLER_LISTENER_NAMES", "CONTROLLER")
        .with_env_var("KAFKA_LISTENERS", "SASL://:9092,CONTROLLER://:9093,BROKER://:9094")
        .with_env_var("KAFKA_ADVERTISED_LISTENERS", advertised)
        .with_env_var("KAFKA_LISTENER_SECURITY_PROTOCOL_MAP", "SASL:SASL_PLAINTEXT,CONTROLLER:PLAINTEXT,BROKER:PLAINTEXT")
        .with_env_var("KAFKA_INTER_BROKER_LISTENER_NAME", "BROKER")
        .with_env_var("KAFKA_SASL_ENABLED_MECHANISMS", "PLAIN,SCRAM-SHA-256,SCRAM-SHA-512")
        .with_env_var(
            "KAFKA_LISTENER_NAME_SASL_PLAIN_SASL_JAAS_CONFIG",
            format!("org.apache.kafka.common.security.plain.PlainLoginModule required user_{USER}=\"{PASSWORD}\";"),
        )
        // The image writes `___` in a variable's name as `-` in the setting's.
        .with_env_var("KAFKA_LISTENER_NAME_SASL_SCRAM___SHA___256_SASL_JAAS_CONFIG", "org.apache.kafka.common.security.scram.ScramLoginModule required;")
        .with_env_var("KAFKA_LISTENER_NAME_SASL_SCRAM___SHA___512_SASL_JAAS_CONFIG", "org.apache.kafka.common.security.scram.ScramLoginModule required;")
        .with_env_var("KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR", "1")
        .with_env_var("KAFKA_OFFSETS_TOPIC_NUM_PARTITIONS", "1")
        .with_env_var("KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR", "1")
        .with_env_var("KAFKA_TRANSACTION_STATE_LOG_MIN_ISR", "1")
        .with_env_var("KAFKA_GROUP_INITIAL_REBALANCE_DELAY_MS", "0")
}

async fn started(advertised: &str) -> ContainerAsync<GenericImage> {
    let mut last = String::new();
    for attempt in 1..=3 {
        match image(advertised).start().await {
            Ok(container) => return container,
            Err(error) => {
                last = report(&error);
                eprintln!("the Kafka container did not start (attempt {attempt} of 3): {last}");
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    startup_failed!("the Kafka container did not start in any of 3 attempts; last error: {last}")
}

struct SaslBroker {
    relay: Relay,
    #[cfg_attr(not(feature = "tls"), allow(dead_code))]
    inter_broker: SocketAddr,
    _container: ContainerAsync<GenericImage>,
}

impl SaslBroker {
    async fn start() -> Self {
        let listener = Relay::bind().await;
        let advertised = format!(
            "SASL://{},BROKER://localhost:9094",
            listener.local_addr().unwrap_or_else(|error| startup_failed!("the relay has no address: {}", report(&error)))
        );
        let (container, addrs) = unshadowed("the Kafka container", || {
            let advertised = advertised.clone();
            async move {
                let container = started(&advertised).await;
                let mut addrs = Vec::new();
                for port in [PORT, INTER_BROKER_PORT] {
                    let port = container
                        .get_host_port_ipv4(port)
                        .await
                        .unwrap_or_else(|error| startup_failed!("the Kafka listener on {port} is not mapped: {}", report(&error)));
                    addrs.push(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
                }
                (container, addrs)
            }
        })
        .await;
        reachable(addrs[0], Duration::from_secs(10)).await;
        SaslBroker { relay: Relay::listen(listener, addrs[0]), inter_broker: addrs[1], _container: container }
    }

    fn link(&self) -> Kafka {
        Kafka::brokers(self.relay.addr().to_string())
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        let _ = m;
    }
}

async fn app() -> App<ulo::Connected> {
    App::builder(Root).runtime(ulo_runtime_tokio::Tokio::current()).wire().expect("the app wires").connect().await.expect("the app connects")
}

const PATTERN: &str = "sasl.call";
/// An event every instance reads, so `listen` creates the consumer that reads such events beside
/// the control topic's, each reading its topics' ends before it is assigned.
const EVERY: &str = "sasl.every";

/// A request from a client link to a server link and its reply back, both logged in as `user`
/// with `mechanism`. The broker refuses any client that lacks the login, so the round trip shows
/// the admin, the anchor's consumer, the group consumer, both consumers of the server's own, the
/// reply consumer and both producers authenticated.
async fn round_trip(broker: &SaslBroker, mechanism: SaslMechanism, user: &str) {
    let app = app().await;
    let login = |link: Kafka| link.sasl(mechanism, user, Secret::new(PASSWORD.to_owned()));
    let mut server = login(broker.link()).group("sasl");
    server.prepare(&app.handle()).await.expect("the server's link prepares");
    let subscriptions = [Pattern::from(PATTERN).into(), Subscription::new(EVERY, Instances::Every)];
    let mut inbound = server.listen(&subscriptions).await.expect("the logged-in server's link listens");
    let client = login(broker.link());
    let mut outbound = client.connect(app.handle().runtime().expect("the app has a runtime")).await.expect("the logged-in client's link connects");
    let request = Frame::req(1, PATTERN, CallHeaders::new(), Data::new(b"null".as_slice()));
    (outbound.send)(Pattern::from(PATTERN), request, Some(ReplyTo { id: 1 })).await.expect("the request is produced");
    let delivery = tokio::time::timeout(Duration::from_secs(60), inbound.next())
        .await
        .expect("the request did not reach the server within a minute")
        .expect("the server's inbound stream ended");
    let reply = delivery.reply.expect("a request carries a reply path");
    reply.send(Frame::res(1, Data::new(b"null".as_slice()))).await.expect("the reply is produced");
    let answered = tokio::time::timeout(Duration::from_secs(60), outbound.replies.next())
        .await
        .expect("the reply did not reach the client within a minute")
        .expect("the client's reply stream ended");
    assert!(matches!(answered, Frame::Res { id: 1, .. }), "{answered:?}");
    client.close().await.expect("the client's link closes");
    server.close().await.expect("the server's link closes");
    let _ = app.close(Signal::new("sasl")).await;
}

/// Planted breaks: the password left out of the settings every client starts from, or removed
/// from one kind of client's.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_login_authenticates_every_client_of_the_link() {
    let broker = SaslBroker::start().await;
    round_trip(&broker, SaslMechanism::Plain, USER).await;
}

/// `SCRAM_USER`'s credential for each SCRAM mechanism exists only in the broker's metadata, so the
/// round trip shows the link logging in with SCRAM rather than `PLAIN`. Planted break: the
/// mechanism's name written as `PLAIN`, which the broker refuses for this user.
#[cfg(feature = "tls")]
#[tokio::test(flavor = "multi_thread")]
async fn a_scram_sha_256_login_authenticates_every_client_of_the_link() {
    let broker = SaslBroker::start().await;
    scram::store(broker.inter_broker, scram::SHA_256, SCRAM_USER, &scram::SALTED_SHA_256).await;
    round_trip(&broker, SaslMechanism::ScramSha256, SCRAM_USER).await;
}

#[cfg(feature = "tls")]
#[tokio::test(flavor = "multi_thread")]
async fn a_scram_sha_512_login_authenticates_every_client_of_the_link() {
    let broker = SaslBroker::start().await;
    scram::store(broker.inter_broker, scram::SHA_512, SCRAM_USER, &scram::SALTED_SHA_512).await;
    round_trip(&broker, SaslMechanism::ScramSha512, SCRAM_USER).await;
}

/// A SCRAM credential stored as `kafka-configs --alter --add-config` stores one, written by hand:
/// the image carries no Kafka tool and rdkafka wraps no such admin call.
#[cfg(feature = "tls")]
mod scram {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    /// Kafka's numbering of the mechanisms in `AlterUserScramCredentials`.
    pub const SHA_256: i8 = 1;
    pub const SHA_512: i8 = 2;

    const SALT: &[u8] = b"ulo-rpc-kafka-sasl-salt";
    /// The fewest iterations Kafka accepts.
    const ITERATIONS: i32 = 4096;
    /// PBKDF2 over `PASSWORD` and `SALT` at `ITERATIONS`, with HMAC-SHA-256 and HMAC-SHA-512:
    /// `hashlib.pbkdf2_hmac('sha256', b'hunter2-sentinel', b'ulo-rpc-kafka-sasl-salt', 4096)`. A
    /// value that does not match `PASSWORD` fails the login, and the test with it.
    pub const SALTED_SHA_256: [u8; 32] = unhex("7c3f1ae973b53ca7ef73db9b5090bbf15d3e47c65ee420c2b20277b83ef96f95");
    pub const SALTED_SHA_512: [u8; 64] = unhex(
        "76285097ff5bc3d32c8978a9fd79efb746b583e657ed1f620ffac97f9d8b13b136c04e29b56c6d9566960f9b800d71d9b1b044609ee95c2a651a01ab398b6aca",
    );

    const fn unhex<const N: usize>(text: &str) -> [u8; N] {
        let text = text.as_bytes();
        assert!(text.len() == 2 * N);
        let mut out = [0; N];
        let mut i = 0;
        while i < N {
            out[i] = nibble(text[2 * i]) << 4 | nibble(text[2 * i + 1]);
            i += 1;
        }
        out
    }

    const fn nibble(digit: u8) -> u8 {
        match digit {
            b'0'..=b'9' => digit - b'0',
            b'a'..=b'f' => digit - b'a' + 10,
            _ => panic!("not a lowercase hex digit"),
        }
    }

    /// Stores `user`'s credential for `mechanism` through `inter_broker`, failing the test with
    /// the broker's error code and message when it refuses.
    pub async fn store(inter_broker: SocketAddr, mechanism: i8, user: &'static str, salted: &'static [u8]) {
        tokio::task::spawn_blocking(move || exchange(inter_broker, mechanism, user, salted))
            .await
            .expect("the SCRAM credential's request panicked");
    }

    fn compact(out: &mut Vec<u8>, bytes: &[u8]) {
        let len = u8::try_from(bytes.len() + 1).expect("a field under 127 bytes");
        assert!(len < 0x80, "a field under 127 bytes");
        out.push(len);
        out.extend_from_slice(bytes);
    }

    /// `AlterUserScramCredentials` v0, a flexible version: request header v2, response header v1.
    fn exchange(inter_broker: SocketAddr, mechanism: i8, user: &str, salted: &[u8]) {
        let mut request = Vec::new();
        request.extend(51i16.to_be_bytes());
        request.extend(0i16.to_be_bytes());
        request.extend(7i32.to_be_bytes());
        request.extend((-1i16).to_be_bytes());
        request.push(0);
        // No deletions, one upsertion.
        request.push(1);
        request.push(2);
        compact(&mut request, user.as_bytes());
        request.push(mechanism as u8);
        request.extend(ITERATIONS.to_be_bytes());
        compact(&mut request, SALT);
        compact(&mut request, salted);
        request.push(0);
        request.push(0);
        let mut stream = TcpStream::connect_timeout(&inter_broker, Duration::from_secs(10)).expect("the inter-broker listener accepts");
        stream.set_read_timeout(Some(Duration::from_secs(30))).expect("a read timeout");
        let size = i32::try_from(request.len()).expect("a small request");
        stream.write_all(&size.to_be_bytes()).and_then(|()| stream.write_all(&request)).expect("the request is written");
        let mut size = [0; 4];
        stream.read_exact(&mut size).expect("the response's size");
        let mut response = vec![0; usize::try_from(i32::from_be_bytes(size)).expect("a response size")];
        stream.read_exact(&mut response).expect("the response");
        // Correlation id, the header's empty tagged fields, the throttle time, one result.
        assert_eq!(response[..4], 7i32.to_be_bytes(), "{response:?}");
        assert_eq!(response[9], 2, "one result: {response:?}");
        let name = usize::from(response[10]) - 1;
        let at = 11 + name;
        let code = i16::from_be_bytes([response[at], response[at + 1]]);
        let message = match usize::from(response[at + 2]) {
            0 => String::new(),
            len => String::from_utf8_lossy(&response[at + 3..at + 2 + len]).into_owned(),
        };
        assert_eq!(code, 0, "the broker refused the SCRAM credential: {message}");
    }
}

/// The broker refuses a client with no login, so the test above shows the login at work and not a
/// broker that asks for none. The refusal is a `listen` that has not returned by `connect_within`.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_without_a_login_does_not_reach_the_broker() {
    let broker = SaslBroker::start().await;
    let app = app().await;
    let mut server = broker.link().connect_within(Duration::from_secs(8));
    server.prepare(&app.handle()).await.expect("the server's link prepares");
    let error = server.listen(&[Pattern::from(PATTERN).into()]).await.err().expect("a link with no login listened on a SASL broker");
    assert!(error.is::<ConnectTimedOut>(), "{error}");
    let _ = app.close(Signal::new("sasl")).await;
}

/// A wrong password fails the server's `listen` as `LoginRejected`, well inside `connect_within`,
/// and that error holds neither the user nor a password. Planted breaks: the link's settings quoted
/// in the error; `create_topics` creating its admin client with the default context, which leaves
/// `listen` to end as `ConnectTimedOut` at the bound.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_password_fails_listen_and_leaks_neither_it_nor_the_user() {
    let broker = SaslBroker::start().await;
    let app = app().await;
    let mut server = broker.link().sasl(SaslMechanism::Plain, USER, Secret::new("wrong-pw-sentinel".to_owned())).connect_within(Duration::from_secs(8));
    server.prepare(&app.handle()).await.expect("the server's link prepares");
    let error = server.listen(&[Pattern::from(PATTERN).into()]).await.err().expect("a wrong password listened");
    assert!(error.is::<LoginRejected>(), "{error}");
    for text in [format!("{error}"), format!("{error:?}")] {
        for secret in [USER, PASSWORD, "wrong-pw-sentinel"] {
            assert!(!text.contains(secret), "`{secret}` reached: {text}");
        }
    }
    let _ = app.close(Signal::new("sasl")).await;
}

/// A client's `connect` with a wrong password fails as `LoginRejected`, not at the admin client's
/// own bound of a minute, and the error holds neither the user nor a password.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_password_fails_a_client_s_connect_and_leaks_neither_it_nor_the_user() {
    let broker = SaslBroker::start().await;
    let app = app().await;
    let client = broker.link().sasl(SaslMechanism::Plain, USER, Secret::new("wrong-pw-sentinel".to_owned()));
    let handle = app.handle();
    let connecting = client.connect(handle.runtime().expect("the app has a runtime"));
    let error = tokio::time::timeout(Duration::from_secs(30), connecting)
        .await
        .expect("the client's connect was still pending after 30 s, the admin client's own bound being a minute")
        .err()
        .expect("a wrong password connected");
    let shown = format!("{error} {error:?}");
    assert!(error.is::<LoginRejected>(), "{shown}");
    for secret in [USER, PASSWORD, "wrong-pw-sentinel"] {
        assert!(!shown.contains(secret), "`{secret}` reached: {shown}");
    }
    let _ = app.close(Signal::new("sasl")).await;
}
