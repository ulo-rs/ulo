//! The RPC conformance suite over the RabbitMQ link, each scenario against a RabbitMQ broker in a
//! container of its own, the client reaching it through a relay that `disrupt` cuts.
//!
//! Beside the suite, three tests drop the link without `close` and count, through a relay, the
//! connections the broker still holds: each side's link, and a server's link holding a call nobody
//! answers. A fourth has the broker close every connection and shows the server's recovers, a
//! fifth loses the broker between the server's two connections and shows `listen` fails at its
//! `connect_within`, a sixth shows a client call that gives up while the link connects leaves
//! the connect to the next call, a seventh that a connect finishing after its call gave up is taken
//! by the next call, and an eighth that a client dropped holding that connection closes it. Two
//! more show the broker takes names of AMQP's full 255 bytes, and that a client frame on a pattern
//! whose name would be longer fails alone. A server's link listens after `prepare` on an app with
//! a `Timer`, which `listen` refuses to go without.

#![cfg(feature = "integration")]

use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use testcontainers::core::{CmdWaitFor, ExecCommand, IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage};
use ulo::{App, BoundAddr, Module, ModuleDef, ModuleIdentity, Runtime, Signal, StartupError};
use ulo_rpc::link::ClientProbe;
use ulo_rpc::{CallHeaders, Data, ErrorKind, Frame, Link, Pattern, ReplyTo, RpcClient, Server};
use ulo_rpc_conformance::{Broker, report, startup_failed};
use ulo_rpc_conformance::relay::{Relay, reachable, unshadowed};
use ulo_rpc_rabbitmq::{ConnectTimedOut, RabbitMq};
use ulo_runtime_tokio::Tokio;

const PORT: u16 = 5672;

struct RabbitMqBroker {
    server: SocketAddr,
    relay: Relay,
    _container: ContainerAsync<GenericImage>,
}

impl Broker for RabbitMqBroker {
    type Harness = ulo_rpc_conformance::OnTokio;
    type Link = RabbitMq;

    fn probe(link: &RabbitMq) -> Option<&ClientProbe> {
        Some(link.probe())
    }

    async fn start() -> Self {
        let (container, addrs) = unshadowed("the RabbitMQ container", || async {
            let container = GenericImage::new("rabbitmq", "4.1-alpine")
                .with_exposed_port(PORT.tcp())
                .with_wait_for(WaitFor::message_on_stdout("Server startup complete"))
                .start()
                .await
                .unwrap_or_else(|error| startup_failed!("the RabbitMQ container did not start: {}", report(&error)));
            let port = container.get_host_port_ipv4(PORT).await
                .unwrap_or_else(|error| startup_failed!("the AMQP port is not mapped: {}", report(&error)));
            (container, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))])
        })
        .await;
        let server = addrs[0];
        reachable(server, Duration::from_secs(10)).await;
        RabbitMqBroker { server, relay: Relay::start(server).await, _container: container }
    }

    fn link(&self) -> RabbitMq {
        RabbitMq::url(format!("amqp://guest:guest@{}/%2f", self.server))
    }

    fn client_link(&self, _server: &[BoundAddr]) -> RabbitMq {
        RabbitMq::url(format!("amqp://guest:guest@{}/%2f", self.relay.addr()))
    }

    async fn disrupt(&self) {
        self.relay.cut().await;
    }

    async fn client_connections(&self) -> Option<usize> {
        Some(self.relay.open().await)
    }
}

ulo_rpc_conformance::conformance_suite!(RabbitMqBroker; not_applicable {
    a_reply_to_a_caller_its_link_lost_cancels_disconnected: "the link learns of no caller leaving: a reply goes to a direct reply-to name, which RabbitMQ 4.1 returns to a `mandatory` publish whether or not its requester is connected and which the 4.4 documentation counts as routed either way",
    a_parked_request_ends_too_large_when_its_server_s_link_refuses_an_item: "the link declares no frame bound, so no item is refused for its size",
});

/// How long a dropped link's connections have to close at the broker.
const RELEASE: Duration = Duration::from_secs(10);

/// Waits until `relay` carries no connection, the broker having closed each of its ends in turn,
/// failing the test with `what` and the count left after [`RELEASE`].
async fn released(relay: &Relay, what: &str) {
    let dropped = std::time::Instant::now();
    loop {
        let open = relay.open().await;
        if open == 0 {
            return;
        }
        assert!(dropped.elapsed() < RELEASE, "{what}: {open} connections still open at the broker {RELEASE:?} after the link's drop");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// F428: a server's link dropped without `close`, as it is when its app drops before the close
/// step, closes its connection: the tasks consuming its queues each hold a channel, which keeps the
/// connection open, and a spawned task runs on with no handle. The link reaches the broker through
/// a relay of its own, which counts the connections the broker still holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_link_dropped_without_close_closes_its_connection() {
    let broker = RabbitMqBroker::start().await;
    let relay = Relay::start(broker.server).await;
    let server = prepared(RabbitMq::url(format!("amqp://guest:guest@{}/%2f", relay.addr()))).await;
    let inbound = server.listen(&[Pattern::from("link.dropped").into()]).await.expect("the server's link listens");
    assert!(relay.open().await > 0, "the listening server's link holds no connection through its relay");
    drop(inbound);
    drop(server);
    released(&relay, "the server's link dropped without `close`").await;
}

/// F428: a client's link dropped without `close`, with the outbound it answered, as a dropped
/// `RpcClient` whose spawned close never ran drops them, closes its connection: the reply router
/// holds the reply consumer and a channel, and ends only when the connection does.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_link_dropped_without_close_closes_its_connection() {
    let broker = RabbitMqBroker::start().await;
    let client = broker.client_link(&[]);
    let runtime: Arc<dyn Runtime> = Arc::new(ulo_runtime_tokio::Tokio::current());
    let outbound = client.connect(&runtime).await.expect("the client's link connects");
    assert!(broker.relay.open().await > 0, "the connected client's link holds no connection through its relay");
    drop(outbound);
    drop(client);
    released(&broker.relay, "the client's link dropped without `close`").await;
}

/// How long a request has to reach the server's link.
const PATIENCE: Duration = Duration::from_secs(10);

/// F429: a server's link dropped holding a call whose delivery nobody answers closes its
/// connection, undrained and drained. A held call's reply path holds the writer's queue and the
/// table the call is held in, and the table holds the path; the writer holds a channel, which
/// keeps the connection open. The side's drop clears the table, and the drain's watcher, which
/// waits on the table, holds the side weakly. The request comes from a client connected to the
/// broker directly, so the server's relay counts the server's connection alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_link_dropped_holding_a_call_closes_its_connection() {
    let broker = RabbitMqBroker::start().await;
    let client = broker.link();
    let runtime: Arc<dyn Runtime> = Arc::new(ulo_runtime_tokio::Tokio::current());
    let outbound = client.connect(&runtime).await.expect("the client's link connects");
    for (id, drained) in [(1, false), (2, true)] {
        let pattern = if drained { "link.held.drained" } else { "link.held" };
        let relay = Relay::start(broker.server).await;
        let server = prepared(RabbitMq::url(format!("amqp://guest:guest@{}/%2f", relay.addr()))).await;
        let mut inbound = server.listen(&[Pattern::from(pattern).into()]).await.expect("the server's link listens");
        let request = Frame::req(id, pattern, CallHeaders::new(), Data::new(b"null".as_slice()));
        (outbound.send)(Pattern::from(pattern), request, Some(ReplyTo { id })).await.expect("the request is published");
        let delivery = tokio::time::timeout(PATIENCE, inbound.next())
            .await
            .unwrap_or_else(|_| panic!("the request did not reach the server within {PATIENCE:?}"))
            .expect("the server's inbound stream ended");
        assert!(matches!(delivery.frame, Frame::Req { .. }), "the server received something other than the request: {:?}", delivery.frame);
        if drained {
            server.drain().await;
        }
        drop(delivery);
        drop(inbound);
        drop(server);
        let what = if drained { "the drained server's link dropped holding a call" } else { "the server's link dropped holding a call" };
        released(&relay, what).await;
    }
    client.close().await.expect("the client's link closes");
}

/// The peer ports of the connections the broker holds, read with `rabbitmqctl`.
async fn peer_ports(broker: &RabbitMqBroker) -> Vec<u16> {
    let listed = rabbitmqctl(broker, &["list_connections", "-q", "--no-table-headers", "peer_port"]).await;
    listed.split_whitespace().map(|port| port.parse().unwrap_or_else(|_| panic!("`rabbitmqctl` listed `{port}` as a peer port"))).collect()
}

/// `rabbitmqctl` in the broker's container. A CLI that hangs, which one run under load did, fails
/// the test at `PATIENCE` rather than holding it.
async fn rabbitmqctl(broker: &RabbitMqBroker, args: &[&str]) -> String {
    let command = ExecCommand::new(std::iter::once("rabbitmqctl").chain(args.iter().copied())).with_cmd_ready_condition(CmdWaitFor::exit_code(0));
    let ran = async {
        let mut ran = broker._container.exec(command).await.unwrap_or_else(|error| panic!("`rabbitmqctl {}` failed: {}", args.join(" "), report(&error)));
        ran.stdout_to_vec().await.unwrap_or_else(|error| panic!("`rabbitmqctl {}`'s output: {}", args.join(" "), report(&error)))
    };
    let stdout = tokio::time::timeout(PATIENCE, ran).await.unwrap_or_else(|_| panic!("`rabbitmqctl {}` did not finish within {PATIENCE:?}", args.join(" ")));
    String::from_utf8_lossy(&stdout).into_owned()
}

/// Q17-P3: the server's link checks the broker on a connection without lapin's auto-recovery,
/// closes it, and serves on one that recovers. Once `listen` returns the broker holds the server's
/// one connection, and after the broker closes every connection the same inbound stream takes a
/// request on a connection it had not held before and the delivery's reply path answers it.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_s_connection_recovers_after_the_broker_closes_it() {
    let broker = RabbitMqBroker::start().await;
    let server = prepared(broker.link()).await;
    let pattern = "link.recovered";
    let mut inbound = server.listen(&[Pattern::from(pattern).into()]).await.expect("the server's link listens");
    let listening = std::time::Instant::now();
    let held = loop {
        let held = peer_ports(&broker).await;
        if held.len() == 1 {
            break held;
        }
        assert!(listening.elapsed() < RELEASE, "the broker holds {} connections for the listening server, not one: {held:?}", held.len());
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    rabbitmqctl(&broker, &["close_all_connections", "the recovery test"]).await;

    let client = broker.link();
    let runtime: Arc<dyn Runtime> = Arc::new(ulo_runtime_tokio::Tokio::current());
    let mut outbound = client.connect(&runtime).await.expect("the client's link connects");
    let request = Frame::req(1, pattern, CallHeaders::new(), Data::new(b"null".as_slice()));
    (outbound.send)(Pattern::from(pattern), request, Some(ReplyTo { id: 1 })).await.expect("the request is published");
    let delivery = tokio::time::timeout(PATIENCE, inbound.next())
        .await
        .unwrap_or_else(|_| panic!("the request did not reach the recovered server within {PATIENCE:?}"))
        .expect("the server's inbound stream ended at the broker's close");
    let Frame::Req { id, .. } = delivery.frame else { panic!("the server received something other than the request: {:?}", delivery.frame) };
    let reply = delivery.reply.as_ref().expect("a request carries its reply path");
    reply.send(Frame::res(id, Data::new(b"7".as_slice()))).await.expect("the recovered server's reply is published");
    let answer = tokio::time::timeout(PATIENCE, outbound.replies.next())
        .await
        .unwrap_or_else(|_| panic!("the recovered server's reply did not arrive within {PATIENCE:?}"))
        .expect("the client's reply lane ended");
    assert!(matches!(&answer, Frame::Res { id: 1, data, .. } if data.as_bytes() == b"7"), "the client received something other than the reply: {answer:?}");

    let after = peer_ports(&broker).await;
    assert!(after.iter().all(|port| !held.contains(port)), "the server's connection from before the close is still held: {held:?} then {after:?}");
    delivery.ack.ack();
    client.close().await.expect("the client's link closes");
    server.close().await.expect("the server's link closes");
}

/// Forwards the first connection made to it to `upstream` and then stops listening, so every later
/// connect is refused, as it is once the broker is gone. `cut_for` closes connections the relay
/// accepts rather than refusing them, and it starts at a moment of the test's choosing, which
/// cannot fall between `listen`'s close of its first connection and its second connect.
fn relay_first_connection(upstream: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a loopback port");
    let addr = listener.local_addr().expect("the relay's address");
    std::thread::spawn(move || {
        let Ok((client, _)) = listener.accept() else { return };
        drop(listener);
        let Ok(broker) = TcpStream::connect(upstream) else { return };
        let pairs = [(client.try_clone(), broker.try_clone()), (broker.try_clone(), client.try_clone())];
        for (from, to) in pairs {
            let (Ok(mut from), Ok(mut to)) = (from, to) else { return };
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut from, &mut to);
                let _ = to.shutdown(Shutdown::Write);
            });
        }
    });
    addr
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

/// The bound the broker-lost test gives `listen`, short of lapin's backoff, whose sixteen attempts
/// take minutes.
const LOST_WITHIN: Duration = Duration::from_secs(3);

/// How long past [`LOST_WITHIN`] the failure may take to arrive.
const LOST_MARGIN: Duration = Duration::from_secs(5);

/// Q19-P2: a broker lost after the server's first connection, which checks it and is closed, and
/// before the serving one, fails `listen` as `Bind` at `connect_within`, carrying
/// `ConnectTimedOut`, rather than holding it while lapin retries the serving connection's connect
/// on its backoff. The relay carries the first connection to the broker and refuses the second.
#[tokio::test(flavor = "multi_thread")]
async fn a_broker_lost_between_the_two_connections_fails_listen_at_the_bound() {
    let broker = RabbitMqBroker::start().await;
    let relay = relay_first_connection(broker.server);
    let app = App::builder(Root).runtime(Tokio::current()).wire().expect("the app wires").connect().await.expect("the app connects");
    let link = RabbitMq::url(format!("amqp://guest:guest@{relay}/%2f")).connect_within(LOST_WITHIN);
    let started = Instant::now();
    // A hang is the failure: the bound is a watchdog, not a timing the link keeps.
    let watchdog = LOST_WITHIN + LOST_MARGIN + PATIENCE;
    let listened = tokio::time::timeout(watchdog, app.bind(Server::new(link)).listen()).await;
    let elapsed = started.elapsed();
    let error = match listened {
        Err(_) => panic!("`listen` with the broker lost after its first connection did not return within {watchdog:?}"),
        Ok(Ok(app)) => {
            let _ = app.handle().close(Signal::new("lost")).await;
            panic!("a server listened with its broker lost after the first connection");
        }
        Ok(Err(error)) => error,
    };
    assert!(!ulo::is_permanent(&error), "a lost broker is marked permanent, though a later start may reach it: {error}");
    let StartupError::Bind { source, .. } = error else { panic!("expected a `Bind` failure, got: {error}") };
    let cause = source.original();
    let timed_out = cause.downcast_ref::<ConnectTimedOut>().unwrap_or_else(|| panic!("the `Bind` does not carry `ConnectTimedOut`: {cause:?}"));
    assert_eq!((timed_out.within(), timed_out.address()), (LOST_WITHIN, relay.to_string().as_str()));
    assert!(
        elapsed >= LOST_WITHIN && elapsed < LOST_WITHIN + LOST_MARGIN,
        "`listen` failed after {elapsed:?}, not at its {LOST_WITHIN:?} bound"
    );
}

/// A server's link after `prepare` on an app that hands it the tokio runtime's clock, which
/// `listen` times its `connect_within` on.
async fn prepared(mut link: RabbitMq) -> RabbitMq {
    let app = App::builder(Root).runtime(Tokio::current()).wire().expect("the app wires").connect().await.expect("the app connects");
    link.prepare(&app.handle()).await.expect("the server's link prepares");
    link
}

/// A listener that accepts every connection, counting each, and holds it unanswered until
/// [`open`](Self::open), then relays it to `upstream`.
struct Gate {
    addr: SocketAddr,
    accepted: Arc<AtomicUsize>,
    opened: Arc<(Mutex<bool>, Condvar)>,
}

impl Gate {
    fn start(upstream: SocketAddr) -> Gate {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a loopback port");
        let addr = listener.local_addr().expect("the gate's address");
        let (accepted, opened) = (Arc::new(AtomicUsize::new(0)), Arc::new((Mutex::new(false), Condvar::new())));
        let (counted, waited) = (Arc::clone(&accepted), Arc::clone(&opened));
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                counted.fetch_add(1, Ordering::SeqCst);
                let waited = Arc::clone(&waited);
                std::thread::spawn(move || {
                    let (open, changed) = &*waited;
                    let guard = open.lock().unwrap_or_else(PoisonError::into_inner);
                    drop(changed.wait_while(guard, |open| !*open).unwrap_or_else(PoisonError::into_inner));
                    let Ok(broker) = TcpStream::connect(upstream) else { return };
                    for (from, to) in [(client.try_clone(), broker.try_clone()), (broker.try_clone(), client.try_clone())] {
                        let (Ok(mut from), Ok(mut to)) = (from, to) else { return };
                        std::thread::spawn(move || {
                            let _ = std::io::copy(&mut from, &mut to);
                            let _ = to.shutdown(Shutdown::Write);
                        });
                    }
                });
            }
        });
        Gate { addr, accepted, opened }
    }

    fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    fn open(&self) {
        let (open, changed) = &*self.opened;
        *open.lock().unwrap_or_else(PoisonError::into_inner) = true;
        changed.notify_all();
    }
}

/// How long the first call waits before it gives up, the gate still holding its connection.
const GIVES_UP: Duration = Duration::from_millis(500);

/// Q20-P4: a call whose own timeout ends it while the client connects leaves the connect running,
/// and the next call is answered on the connection it opens. The gate holds the client's
/// connection unanswered until the first call has timed out, then relays it to the broker; it
/// accepts one connection, and the second call's request, which no queue takes, comes back from
/// the broker as `no_destination`.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_gives_up_leaves_the_connect_to_the_next_call() {
    let broker = RabbitMqBroker::start().await;
    let gate = Gate::start(broker.server);
    let runtime: Arc<dyn Runtime> = Arc::new(Tokio::current());
    let client = RpcClient::new(RabbitMq::url(format!("amqp://guest:guest@{}/%2f", gate.addr)), runtime).expect("the link is usable");
    let gave_up = client.request::<_, u32>("link.ungated", &()).timeout(GIVES_UP).await.expect_err("a call was answered through a closed gate");
    assert_eq!(gave_up.kind(), ErrorKind::Timeout, "the first call ended other than at its own timeout: {gave_up:?}");
    assert_eq!(gate.accepted(), 1, "the first call's connect did not reach the gate");
    gate.open();
    let answered = client.request::<_, u32>("link.ungated", &()).timeout(PATIENCE).await.expect_err("a pattern no server declared was answered");
    assert_eq!((answered.kind(), answered.reason()), (ErrorKind::Unavailable, Some("no_destination")), "{answered:?}");
    assert_eq!(gate.accepted(), 1, "the second call connected again rather than taking the first call's connect");

    // Two `connect`s on one link waiting on one connect, as `RpcClient`'s lock never lets them:
    // the first takes the connection, and the second starts the next connect and takes that.
    let link = RabbitMq::url(format!("amqp://guest:guest@{}/%2f", gate.addr));
    let runtime: Arc<dyn Runtime> = Arc::new(Tokio::current());
    let (first, second) = tokio::time::timeout(PATIENCE, futures_util::future::join(link.connect(&runtime), link.connect(&runtime)))
        .await
        .unwrap_or_else(|_| panic!("two connects on one link did not both answer within {PATIENCE:?}"));
    let (first, second) = (first.expect("the first connect answers"), second.expect("the second connect answers"));
    assert_eq!(gate.accepted(), 3, "two connects on one link did not each open a connection of their own");
    drop((first, second));
    link.close().await.expect("the link closes");
}

/// Parks a client connect: the first call over a gate in front of the broker's relay gives up
/// while the gate holds its connection, the gate opens, and the connect finishes with no call
/// waiting on it, the broker listing its channel in confirm mode.
async fn parked(broker: &RabbitMqBroker) -> (Gate, RpcClient) {
    let gate = Gate::start(broker.relay.addr());
    let runtime: Arc<dyn Runtime> = Arc::new(Tokio::current());
    let client = RpcClient::new(RabbitMq::url(format!("amqp://guest:guest@{}/%2f", gate.addr)), runtime).expect("the link is usable");
    let gave_up = client.request::<_, u32>("link.parked", &()).timeout(GIVES_UP).await.expect_err("a call was answered through a closed gate");
    assert_eq!(gave_up.kind(), ErrorKind::Timeout, "the first call ended other than at its own timeout: {gave_up:?}");
    gate.open();
    let deadline = Instant::now() + PATIENCE;
    // The channel's confirm mode is the connect's last step but two, a declaration and the
    // consume, which finish well inside `rabbitmqctl`'s own second or so.
    while !rabbitmqctl(broker, &["list_channels", "confirm"]).await.lines().any(|line| line.trim() == "true") {
        assert!(Instant::now() < deadline, "the parked connect did not finish within {PATIENCE:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    (gate, client)
}

/// A connect that finishes after the call that started it gave up is taken by the next call,
/// which opens no connection of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_connect_finished_after_its_call_gave_up_is_taken_by_the_next_call() {
    let broker = RabbitMqBroker::start().await;
    let (gate, client) = parked(&broker).await;
    let answered = client.request::<_, u32>("link.parked", &()).timeout(PATIENCE).await.expect_err("a pattern no server declared was answered");
    assert_eq!((answered.kind(), answered.reason()), (ErrorKind::Unavailable, Some("no_destination")), "{answered:?}");
    assert_eq!(gate.accepted(), 1, "the next call connected again rather than taking the parked connection");
}

/// A client dropped while its link holds a connection no call took closes that connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_dropped_holding_an_untaken_connection_closes_it() {
    let broker = RabbitMqBroker::start().await;
    let (_gate, client) = parked(&broker).await;
    assert_eq!(broker.relay.open().await, 1, "the parked connect holds no connection at the broker");
    drop(client);
    released(&broker.relay, "a client dropped holding an untaken connection").await;
}

/// What a refused frame's `NameTooLong` names: what the name is, its length and the limit.
fn too_long(refused: &ulo::BoxError) -> (&'static str, usize, u64) {
    assert!(!ulo::is_panic(refused), "the refusal panicked the writer: {refused}");
    let named = refused.downcast_ref::<ulo_rpc::NameTooLong>().unwrap_or_else(|| panic!("refused other than as `NameTooLong`: {refused}"));
    (named.what, named.name.len(), named.limit)
}

/// An event on `pattern` from `outbound`.
async fn emitted(outbound: &ulo_rpc::Outbound, pattern: &str) -> Result<(), ulo::BoxError> {
    let event = Frame::evt(pattern, CallHeaders::new(), Data::new(b"1".as_slice()));
    (outbound.send)(Pattern::from(pattern), event, None).await
}

/// Q29-9: the broker takes a name of exactly AMQP's 255 bytes. A 241-byte pattern reaching one
/// instance has a 255-byte event exchange and a 208-byte one declared `every_instance` a 255-byte
/// queue of the instance's own: the server listens on both and receives an event on each.
#[tokio::test(flavor = "multi_thread")]
async fn the_broker_serves_patterns_whose_names_are_255_bytes() {
    let broker = RabbitMqBroker::start().await;
    let (shared, own) = ("s".repeat(241), "e".repeat(208));
    let server = prepared(broker.link()).await;
    let subscriptions = [ulo_rpc::Subscription::new(shared.as_str(), ulo_rpc::Instances::One), ulo_rpc::Subscription::new(own.as_str(), ulo_rpc::Instances::Every)];
    let mut inbound = server.listen(&subscriptions).await.expect("the server listens on patterns whose names are 255 bytes");
    let client = broker.link();
    let runtime: Arc<dyn Runtime> = Arc::new(Tokio::current());
    let outbound = client.connect(&runtime).await.expect("the client's link connects");
    for pattern in [&shared, &own] {
        emitted(&outbound, pattern).await.unwrap_or_else(|error| panic!("the event on the {}-byte pattern was not published: {error}", pattern.len()));
        let delivery = tokio::time::timeout(PATIENCE, inbound.next())
            .await
            .unwrap_or_else(|_| panic!("the event on the {}-byte pattern did not reach the server within {PATIENCE:?}", pattern.len()))
            .expect("the server's inbound stream ended");
        assert!(
            matches!(&delivery.frame, Frame::Evt { pattern: received, .. } if received == pattern),
            "the server received something other than the event on the {}-byte pattern: {:?}",
            pattern.len(),
            delivery.frame
        );
        delivery.ack.ack();
    }
    client.close().await.expect("the client's link closes");
    server.close().await.expect("the server's link closes");
}

/// A client frame on a pattern AMQP cannot name, an event on 242 bytes, whose exchange would be
/// 256, and a request and a stream's open on 256, fails that frame as `NameTooLong` naming the
/// pattern, its length and the limit, as does an event carrying a header name of 256 bytes, and
/// the connection carries the next frame: lapin's `ShortString` panics on such a name where it
/// converts with `From`, which would end the writer and fail every call on the connection.
/// Planted break: the names converted with `into()`.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_frame_on_a_pattern_amqp_cannot_name_fails_alone() {
    let broker = RabbitMqBroker::start().await;
    let served = "client.after.refusal";
    let server = prepared(broker.link()).await;
    let mut inbound = server.listen(&[Pattern::from(served).into()]).await.expect("the server's link listens");
    let client = broker.link();
    let runtime: Arc<dyn Runtime> = Arc::new(Tokio::current());
    let outbound = client.connect(&runtime).await.expect("the client's link connects");

    let event = emitted(&outbound, &"v".repeat(242)).await.expect_err("an event whose exchange name is 256 bytes was published");
    assert_eq!(too_long(&event), ("event pattern", 242, 241), "the refusal of an event on a 242-byte pattern");
    let pattern = "r".repeat(256);
    let request = Frame::req(1, pattern.clone(), CallHeaders::new(), Data::new(b"null".as_slice()));
    let request = (outbound.send)(Pattern::from(pattern.as_str()), request, Some(ReplyTo { id: 1 })).await.expect_err("a 256-byte routing key was published");
    assert_eq!(too_long(&request), ("request pattern", 256, 255), "the refusal of a request on a 256-byte pattern");
    let open = Frame::open(2, pattern.clone(), CallHeaders::new());
    let open = (outbound.send)(Pattern::from(pattern.as_str()), open, Some(ReplyTo { id: 2 })).await.expect_err("a stream's open on a 256-byte routing key was published");
    assert_eq!(too_long(&open), ("stream pattern", 256, 255), "the refusal of a stream's open on a 256-byte pattern");
    let mut headers = CallHeaders::new();
    headers.insert("h".repeat(256), "v");
    let named = Frame::evt(served, headers, Data::new(b"1".as_slice()));
    let named = (outbound.send)(Pattern::from(served), named, None).await.expect_err("an event carrying a 256-byte header name was published");
    assert_eq!(too_long(&named), ("header name", 256, 255), "the refusal of a 256-byte header name");

    emitted(&outbound, served).await.expect("the connection carries an event after the refusals");
    let delivery = tokio::time::timeout(PATIENCE, inbound.next())
        .await
        .unwrap_or_else(|_| panic!("the event after the refusals did not reach the server within {PATIENCE:?}"))
        .expect("the server's inbound stream ended");
    assert!(matches!(&delivery.frame, Frame::Evt { pattern, .. } if pattern == served), "the server received {:?}", delivery.frame);
    delivery.ack.ack();
    client.close().await.expect("the client's link closes");
    server.close().await.expect("the server's link closes");
}

mod tasks;

/// Q22-P10: a panic in each of the server's tasks, a request lane, the control lane and the
/// writer, ends the server as a transport failure naming the link and the task, the panic
/// redacted.
#[tokio::test]
async fn a_panicking_server_task_is_a_panicked_failure_the_core_recognises() {
    let broker = RabbitMqBroker::start().await;
    for task in ["request lane", "control lane", "writer"] {
        let plant = ulo_rpc::link::PlantedPanic::new(task, tasks::PANIC_TEXT);
        tasks::server_task_panics(broker.link().panic_in(plant.clone()), plant, &format!("the RabbitMQ link's {task} panicked: ")).await;
    }
}

/// Q22-P10: a panic in each of the client's tasks, its reply router and its writer, fails the
/// call waiting on it holding the panic.
#[tokio::test]
async fn a_panicking_client_task_fails_the_waiting_call_holding_the_redacted_panic() {
    let broker = RabbitMqBroker::start().await;
    for task in ["reply router", "writer"] {
        let plant = ulo_rpc::link::PlantedPanic::new(task, tasks::PANIC_TEXT);
        tasks::client_task_panics(broker.link(), broker.link().panic_in(plant.clone()), plant, &format!("the RabbitMQ link's {task} panicked: ")).await;
    }
}

/// F585: the link's lanes, writers and reply routers end with their owner, closed or dropped.
#[tokio::test]
async fn start_stop_cycles_leave_no_task_running() {
    let broker = RabbitMqBroker::start().await;
    tasks::cycles_leave_no_task_running(|handle| broker.link().with_handle(handle), RabbitMq::live_tasks, tasks::Counted::LinkOnly).await;
}


