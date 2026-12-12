//! The RPC conformance suite over the MQTT v5 link, each scenario against a Mosquitto broker in a
//! container of its own, the client reaching it through a relay that `disrupt` cuts. Mosquitto
//! 2.x supports MQTT v5 shared subscriptions; the image's `/mosquitto-no-auth.conf` listens on
//! every interface and allows anonymous clients, which the default configuration does not.
//!
//! Beside the suite, twelve tests drive the link through `Link` directly, for orderings inside it
//! that no scenario reaches on its own, for the flow-control window it announces, for how long
//! its connection outlives `close` and for what it writes around its DISCONNECT. Three more
//! drop the link without `close` and count, through a relay, the connections Mosquitto still
//! holds: each side's link, and a server's link holding a call nobody answers. One more has
//! `RpcClient` refuse a call and an event on a wildcard pattern before they are published.

#![cfg(feature = "integration")]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, ThreadId};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{FutureExt, StreamExt};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event as TraceEvent, Level, Metadata};
use ulo::{BoundAddr, Runtime};
use ulo_rpc::link::ClientProbe;
use ulo_rpc_conformance::{Broker, report, startup_failed};
use ulo_rpc_conformance::relay::{Relay, reachable, unshadowed};
use ulo_rpc::link::Inbound;
use ulo_rpc::{CallHeaders, Data, Frame, Link, Pattern};
use ulo_rpc_mqtt::Mqtt;
use ulo_transport::{CUT_GRACE, Detail, ErrorKind, SHUTDOWN_MESSAGE};

/// The runtime a client hands its link: the test's tokio runtime, which a tokio link ignores.
fn client_runtime() -> Arc<dyn Runtime> {
    Arc::new(ulo_runtime_tokio::Tokio::current())
}

const PORT: u16 = 1883;

struct Mosquitto {
    server: SocketAddr,
    relay: Relay,
    _container: ContainerAsync<GenericImage>,
}

impl Broker for Mosquitto {
    type Harness = ulo_rpc_conformance::OnTokio;
    type Link = Mqtt;

    fn probe(link: &Mqtt) -> Option<&ClientProbe> {
        Some(link.probe())
    }

    async fn start() -> Self {
        let (container, addrs) = unshadowed("the Mosquitto container", || async {
            let container = GenericImage::new("eclipse-mosquitto", "2.0.18")
                .with_exposed_port(PORT.tcp())
                .with_wait_for(WaitFor::message_on_stderr(" running"))
                .with_cmd(["mosquitto", "-c", "/mosquitto-no-auth.conf"])
                .start()
                .await
                .unwrap_or_else(|error| startup_failed!("the Mosquitto container did not start: {}", report(&error)));
            let port = container.get_host_port_ipv4(PORT).await
                .unwrap_or_else(|error| startup_failed!("the MQTT port is not mapped: {}", report(&error)));
            (container, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))])
        })
        .await;
        let server = addrs[0];
        reachable(server, Duration::from_secs(10)).await;
        Mosquitto { server, relay: Relay::start(server).await, _container: container }
    }

    fn link(&self) -> Mqtt {
        Mqtt::url(format!("mqtt://{}", self.server))
    }

    fn client_link(&self, _server: &[BoundAddr]) -> Mqtt {
        Mqtt::url(format!("mqtt://{}", self.relay.addr()))
    }

    async fn disrupt(&self) {
        self.relay.cut().await;
    }

    async fn client_connections(&self) -> Option<usize> {
        Some(self.relay.open().await)
    }
}

// Whether the worker-pool spent-cap stamp, `a_call_held_past_a_spent_cap_is_answered_unavailable`,
// runs on this link is decided by the relay grace test,
// `a_server_s_connection_ends_at_the_grace_when_the_broker_does_not_close_it`, not by the stamp's
// own pass counts, which do not tell a link that lingers past its DISCONNECT from one that does
// not.
ulo_rpc_conformance::conformance_suite!(Mosquitto; not_applicable {
    a_reply_to_a_caller_its_link_lost_cancels_disconnected: "the link learns of no caller leaving: a PUBACK 0x10 says one reply reached no subscriber, a broker may omit it, a broker replicating its routes asynchronously, as an EMQX cluster does, can answer it for a caller whose reply subscription has not yet reached the publishing node, and rumqttc keeps a published reply's packet id out of reach",
    a_parked_request_ends_too_large_when_its_server_s_link_refuses_an_item: "the frame bound is the broker's Maximum Packet Size, enforced on the publisher, so no item over it reaches the server's link",
});

/// How long a test waits for a frame the server's link should deliver.
const PATIENCE: Duration = Duration::from_secs(5);

async fn next_frame(inbound: &mut Inbound) -> Option<Frame> {
    tokio::time::timeout(PATIENCE, inbound.next()).await.ok().flatten().map(|delivery| delivery.frame)
}

/// A streamed reply longer than the server's 65,536-request channel arrives whole and in order
/// though its frames are sent back to back on one thread, as the core sends a stream that is
/// always ready: a frame finding the channel full waits for room rather than ending the call.
#[tokio::test]
async fn a_streamed_reply_longer_than_the_channel_arrives_whole() {
    const LONG: &str = "link.long";
    const ITEMS: u32 = 70_000;
    let broker = Mosquitto::start().await;
    let server = prepared(broker.link().group("long_stream")).await;
    let mut inbound = server.listen(&[Pattern::from(LONG).into()]).await.expect("the server's link listens");
    let client = broker.link();
    let outbound = client.connect(&client_runtime()).await.expect("the client's link connects");
    let mut replies = outbound.replies;

    let request = Frame::req(1, LONG, CallHeaders::new(), Data::new(Bytes::from_static(b"null")));
    (outbound.send)(Pattern::from(LONG), request, None).await.expect("the request is published");
    let delivery = tokio::time::timeout(PATIENCE, inbound.next()).await.ok().flatten().expect("the request reaches the server");
    let (Frame::Req { id, .. }, Some(path)) = (delivery.frame, delivery.reply) else { panic!("the server received something other than a request") };
    let sending = tokio::spawn(async move {
        for n in 0..ITEMS {
            path.send(Frame::item(id, Data::new(Bytes::from(n.to_string())))).await.unwrap_or_else(|error| panic!("item {n} was not sent: {error}"));
        }
        path.send(Frame::end(id)).await.expect("the end is sent");
    });

    let mut received = 0u32;
    loop {
        match tokio::time::timeout(PATIENCE, replies.next()).await.ok().flatten() {
            Some(Frame::Item { id: 1, data, .. }) => {
                assert_eq!(data.as_bytes(), received.to_string().as_bytes(), "item {received} arrived out of place");
                received += 1;
            }
            Some(Frame::End { id: 1, .. }) => break,
            other => panic!("after {received} of {ITEMS} items the caller read {other:?}"),
        }
    }
    assert_eq!(received, ITEMS, "the items the caller read before the end");
    sending.await.expect("the sends end");
    client.close().await.expect("the client's link closes");
    server.close().await.expect("the server's link closes");
}

/// A streamed reply whose next item waits on a full request channel when the server's `close`
/// runs. The item never reaches the channel; the caller reads every item queued before the close,
/// then exactly one terminal frame, the `unavailable` with the shutdown phrase, which waited for
/// room itself; and the broker, reached through a relay that parses what the server writes, reads
/// a DISCONNECT and no PUBLISH after it. The relay stops reading what the server writes until
/// `close` has run for longer than `CUT_GRACE`, so the broker acknowledges nothing and the channel
/// fills, and the connection is still there when it reads again, the grace running from `close`'s
/// end.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_waiting_on_a_full_channel_when_close_runs_ends_with_close_s_one_answer() {
    const BLOCKED: &str = "link.blocked";
    let broker = Mosquitto::start().await;
    let relay = Parsing::start(broker.server).await;
    let server = Arc::new(prepared(Mqtt::url(format!("mqtt://{}", relay.addr)).group("blocked_stream")).await);
    let mut inbound = server.listen(&[Pattern::from(BLOCKED).into()]).await.expect("the server's link listens");
    let client = broker.link();
    let outbound = client.connect(&client_runtime()).await.expect("the client's link connects");
    let mut replies = outbound.replies;
    let request = Frame::req(1, BLOCKED, CallHeaders::new(), Data::new(Bytes::from_static(b"null")));
    (outbound.send)(Pattern::from(BLOCKED), request, None).await.expect("the request is published");
    let delivery = tokio::time::timeout(PATIENCE, inbound.next()).await.ok().flatten().expect("the request reaches the server");
    let (Frame::Req { id, .. }, Some(path)) = (delivery.frame, delivery.reply) else { panic!("the server received something other than a request") };

    relay.pause();
    let sent = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&sent);
    let sending = tokio::spawn(async move {
        loop {
            let n = counted.load(Ordering::SeqCst);
            if let Err(error) = path.send(Frame::item(id, Data::new(Bytes::from(n.to_string())))).await {
                return error.to_string();
            }
            counted.fetch_add(1, Ordering::SeqCst);
        }
    });
    let mut last = u64::MAX;
    let blocked = std::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = sent.load(Ordering::SeqCst);
        if now == last {
            break;
        }
        last = now;
        assert!(blocked.elapsed() < Duration::from_secs(60), "the stream did not block within 60 s, {now} items sent");
    }
    assert!(last >= 65_536, "the stream blocked after {last} items, short of the channel's capacity");

    let closing = tokio::spawn({
        let server = Arc::clone(&server);
        async move { server.close().await.map_err(|error| error.to_string()) }
    });
    tokio::time::sleep(CUT_GRACE + Duration::from_millis(500)).await;
    assert!(!closing.is_finished(), "the close ended though its answer had no room");
    relay.resume();

    let mut received = 0u64;
    let terminal = loop {
        match tokio::time::timeout(PATIENCE, replies.next()).await.ok().flatten() {
            Some(Frame::Item { id: 1, data, .. }) => {
                assert_eq!(data.as_bytes(), received.to_string().as_bytes(), "item {received} arrived out of place");
                received += 1;
            }
            other => break other,
        }
    };
    let unavailable = |frame: &Frame| matches!(frame, Frame::Err { id: 1, error, .. } if error.kind == ErrorKind::Unavailable && error.message == SHUTDOWN_MESSAGE && error.details.is_empty());
    assert!(terminal.as_ref().is_some_and(unavailable), "after {received} items the caller read {terminal:?}, not the close's `unavailable`");
    assert_eq!(received, last, "the items the caller read, against those queued before the close");
    let after = tokio::time::timeout(Duration::from_secs(1), replies.next()).await.ok().flatten();
    assert_eq!(after, None, "the caller read a frame after the terminal one");
    tokio::time::timeout(Duration::from_secs(10), closing).await.expect("the close did not end once the broker read again").expect("the close's task").expect("the close");
    let refused = tokio::time::timeout(PATIENCE, sending).await.expect("the waiting send did not end").expect("the sending task");
    assert_eq!(refused, "the MQTT link has closed; the reply was not sent", "how the item waiting at the close ended");

    let written = relay.written();
    let disconnect = written.iter().position(|&kind| kind == DISCONNECT).unwrap_or_else(|| panic!("the broker read no DISCONNECT: {:?}", tally(&written)));
    assert!(!written[disconnect..].contains(&PUBLISH), "the broker read a PUBLISH after the DISCONNECT: {:?}", tally(&written[disconnect..]));
    assert_eq!(written.iter().filter(|&&kind| kind == PUBLISH).count() as u64, last + 1, "the PUBLISHes the broker read: every item and the one answer");
    client.close().await.expect("the client's link closes");
}

/// A server's link polled past its DISCONNECT reads what the broker sends until it closes the
/// connection, and acknowledges none of it: MQTT allows no packet after the DISCONNECT. The relay
/// holds the DISCONNECT from the broker while requests are published to the server's filter, so
/// the broker delivers them; the broker then reads the DISCONNECT and nothing after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_acknowledges_nothing_after_its_disconnect() {
    const LATE: &str = "link.late";
    let broker = Mosquitto::start().await;
    let relay = Parsing::start(broker.server).await;
    let server = prepared(Mqtt::url(format!("mqtt://{}", relay.addr)).group("after_disconnect")).await;
    let _inbound = server.listen(&[Pattern::from(LATE).into()]).await.expect("the server's link listens");
    let client = broker.link();
    let outbound = client.connect(&client_runtime()).await.expect("the client's link connects");
    relay.pause();
    server.close().await.expect("the server's link closes");
    for id in 1..=3 {
        let request = Frame::req(id, LATE, CallHeaders::new(), Data::new(Bytes::from_static(b"null")));
        (outbound.send)(Pattern::from(LATE), request, None).await.expect("the request is published");
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    relay.resume();
    let resumed = std::time::Instant::now();
    let written = loop {
        let written = relay.written();
        if let Some(disconnect) = written.iter().position(|&kind| kind == DISCONNECT) {
            tokio::time::sleep(Duration::from_millis(500)).await;
            break relay.written().split_off(disconnect + 1);
        }
        assert!(resumed.elapsed() < PATIENCE, "the broker read no DISCONNECT: {:?}", tally(&written));
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(tally(&written), Vec::new(), "the packets the server wrote after its DISCONNECT");
    client.close().await.expect("the client's link closes");
}

/// The MQTT control packet types the parsing relay names.
const PUBLISH: u8 = 3;
const DISCONNECT: u8 = 14;

/// Each packet type and how many times it occurs, in order of first occurrence.
fn tally(kinds: &[u8]) -> Vec<(u8, usize)> {
    let mut counts: Vec<(u8, usize)> = Vec::new();
    for &kind in kinds {
        match counts.iter_mut().find(|(seen, _)| *seen == kind) {
            Some((_, count)) => *count += 1,
            None => counts.push((kind, 1)),
        }
    }
    counts
}

/// How the inner side's connection to a [`Parsing`] relay ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    Fin,
    Reset,
}

/// A TCP relay to `target` for one connection that records the type of every MQTT packet the
/// inner side writes, as the broker reads them, and that can stop forwarding what the inner side
/// writes until resumed, reading nothing more meanwhile, and hold what the target sends until
/// released. Like Mosquitto, it discards what the inner side wrote and it had not forwarded once
/// it finds the connection reset.
struct Parsing {
    addr: SocketAddr,
    paused: tokio::sync::watch::Sender<bool>,
    held: tokio::sync::watch::Sender<bool>,
    kinds: Arc<Mutex<Vec<u8>>>,
    ended: Arc<Mutex<Option<Ended>>>,
}

impl Parsing {
    async fn start(target: SocketAddr) -> Parsing {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.expect("a loopback port");
        let addr = listener.local_addr().expect("the relay's address");
        let (paused, mut gate) = tokio::sync::watch::channel(false);
        let (held, mut replies) = tokio::sync::watch::channel(false);
        let kinds: Arc<Mutex<Vec<u8>>> = Arc::default();
        let recorded = Arc::clone(&kinds);
        let ended: Arc<Mutex<Option<Ended>>> = Arc::default();
        let ending = Arc::clone(&ended);
        tokio::spawn(async move {
            let Ok((inner, _)) = listener.accept().await else { return };
            let Ok(outer) = tokio::net::TcpStream::connect(target).await else { return };
            let (mut inner_read, mut inner_write) = inner.into_split();
            let (mut outer_read, mut outer_write) = outer.into_split();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 16 * 1024];
                loop {
                    if replies.wait_for(|held| !*held).await.is_err() {
                        return;
                    }
                    let read = match outer_read.read(&mut buffer).await {
                        Ok(0) | Err(_) => {
                            let _ = inner_write.shutdown().await;
                            return;
                        }
                        Ok(read) => read,
                    };
                    if replies.wait_for(|held| !*held).await.is_err() || inner_write.write_all(&buffer[..read]).await.is_err() {
                        return;
                    }
                }
            });
            let end = |how| *ending.lock().unwrap_or_else(PoisonError::into_inner) = Some(how);
            let mut buffer = vec![0u8; 16 * 1024];
            let mut pending: Vec<u8> = Vec::new();
            loop {
                if gate.wait_for(|paused| !*paused).await.is_err() {
                    return;
                }
                let read = match inner_read.read(&mut buffer).await {
                    Ok(0) => {
                        end(Ended::Fin);
                        let _ = outer_write.shutdown().await;
                        return;
                    }
                    Err(_) => {
                        end(Ended::Reset);
                        let _ = outer_write.shutdown().await;
                        return;
                    }
                    Ok(read) => read,
                };
                // A read under way when the relay was paused is held until it resumes.
                if gate.wait_for(|paused| !*paused).await.is_err() {
                    return;
                }
                // macOS hands over what arrived before a reset ahead of the reset itself, which
                // Mosquitto, handling the socket's error first, never reads.
                if let Ok(Some(_)) = inner_read.as_ref().take_error() {
                    end(Ended::Reset);
                    let _ = outer_write.shutdown().await;
                    return;
                }
                pending.extend_from_slice(&buffer[..read]);
                while let Some(length) = packet_length(&pending) {
                    recorded.lock().unwrap_or_else(PoisonError::into_inner).push(pending[0] >> 4);
                    pending.drain(..length);
                }
                if outer_write.write_all(&buffer[..read]).await.is_err() {
                    return;
                }
            }
        });
        Parsing { addr, paused, held, kinds, ended }
    }

    fn pause(&self) {
        self.paused.send_replace(true);
    }

    fn resume(&self) {
        self.paused.send_replace(false);
    }

    fn hold_replies(&self) {
        self.held.send_replace(true);
    }

    fn release_replies(&self) {
        self.held.send_replace(false);
    }

    /// How the inner side's connection ended, once the relay has read its end.
    fn ended(&self) -> Option<Ended> {
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The type of every packet the inner side wrote that the relay has read, in order.
    fn written(&self) -> Vec<u8> {
        self.kinds.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// The length of the whole MQTT packet at the front of `bytes`, once `bytes` holds all of it: the
/// fixed header's type byte, its variable-length Remaining Length, then that many bytes.
fn packet_length(bytes: &[u8]) -> Option<usize> {
    let mut remaining = 0usize;
    for (index, &byte) in bytes.iter().enumerate().skip(1).take(4) {
        remaining |= usize::from(byte & 0x7f) << (7 * (index - 1));
        if byte & 0x80 == 0 {
            let length = index + 1 + remaining;
            return (bytes.len() >= length).then_some(length);
        }
    }
    None
}

/// The client side's `close` writes what was queued before it. rumqttc's `publish` only queues a
/// request for the event loop, and on a current-thread runtime nothing between the queueing and
/// `close` lets the loop run, so a `close` that ended the loop without awaiting it would lose the
/// event every time.
#[tokio::test]
async fn client_close_writes_what_was_queued_before_it() {
    const EVENT: &str = "link.event";
    let broker = Mosquitto::start().await;
    let server = prepared(broker.link().group("client_close")).await;
    let mut inbound = server.listen(&[Pattern::from(EVENT).into()]).await.expect("the server's link listens");
    let client = broker.link();
    let outbound = client.connect(&client_runtime()).await.expect("the client's link connects");

    let event = Frame::evt(EVENT, CallHeaders::new(), Data::new(Bytes::from_static(b"7")));
    let mut send = (outbound.send)(Pattern::from(EVENT), event, None);
    // One poll queues the publish; the rest of the send waits for the event loop to write it.
    assert!((&mut send).now_or_never().is_none(), "the event loop wrote the publish before it could run");
    client.close().await.expect("the client's link closes");
    drop(send);

    match next_frame(&mut inbound).await {
        Some(Frame::Evt { pattern, data, .. }) => {
            assert_eq!(pattern, EVENT);
            assert_eq!(data.as_bytes(), b"7");
        }
        other => panic!("the event queued before the client's close did not reach the server, got: {other:?}"),
    }
    server.close().await.expect("the server's link closes");
}

/// A client side's `close` cut after its first poll still writes its DISCONNECT: it is queued
/// before the event loop's turn on the calling thread, so the turn writes it. The client's link
/// runs on a current-thread runtime driven only while it connects, so the loop gets no poll but
/// the turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_close_cut_in_its_first_poll_writes_its_disconnect() {
    let broker = Mosquitto::start().await;
    let relay = Parsing::start(broker.server).await;
    let addr = relay.addr;
    let kept = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("the client's runtime");
        let client = Mqtt::url(format!("mqtt://{addr}")).with_handle(runtime.handle().clone());
        let handed: Arc<dyn Runtime> = Arc::new(ulo_runtime_tokio::Tokio::from_handle(runtime.handle().clone()));
        let outbound = runtime.block_on(client.connect(&handed)).expect("the client's link connects");
        let _ = client.close().now_or_never();
        (runtime, client, outbound)
    })
    .await
    .expect("the client's thread");
    let wrote = std::time::Instant::now();
    while !relay.written().contains(&DISCONNECT) {
        assert!(wrote.elapsed() < PATIENCE, "the broker read no DISCONNECT from a close cut in its first poll: {:?}", tally(&relay.written()));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // A runtime cannot be dropped on an async worker.
    tokio::task::spawn_blocking(move || drop(kept)).await.expect("the client's runtime drops");
}

/// A client's link polled past its DISCONNECT reads what the broker sends until the broker
/// closes the connection, so the broker reads every PUBLISH the client wrote, then the DISCONNECT,
/// and the connection ends with a FIN. The relay holds the PUBACKs for the first events, so they
/// are unread when `close` runs and reach the client after it, and holds what the client writes
/// after those events until the PUBACKs have arrived. A socket dropped at the DISCONNECT answers
/// the PUBACKs with a reset, and the relay, as Mosquitto does, then discards what it had not read.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_reads_until_the_broker_closes_so_the_broker_reads_its_disconnect() {
    const UNREAD: &str = "link.unread";
    const BEFORE: usize = 5;
    const AFTER: usize = 5;
    let broker = Mosquitto::start().await;
    let relay = Parsing::start(broker.server).await;
    let client = Mqtt::url(format!("mqtt://{}", relay.addr));
    let outbound = client.connect(&client_runtime()).await.expect("the client's link connects");
    let publishes = || relay.written().iter().filter(|&&kind| kind == PUBLISH).count();
    let event = |n: usize| Frame::evt(UNREAD, CallHeaders::new(), Data::new(Bytes::from(n.to_string())));

    relay.hold_replies();
    for n in 0..BEFORE {
        (outbound.send)(Pattern::from(UNREAD), event(n), None).await.expect("an event is published");
    }
    let sent = std::time::Instant::now();
    while publishes() < BEFORE {
        assert!(sent.elapsed() < PATIENCE, "the broker read {} of the first {BEFORE} events", publishes());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    relay.pause();
    for n in BEFORE..BEFORE + AFTER {
        (outbound.send)(Pattern::from(UNREAD), event(n), None).await.expect("an event is published");
    }
    client.close().await.expect("the client's link closes");
    // Past the moment a socket dropped at the DISCONNECT has gone, and well inside `CUT_GRACE`.
    tokio::time::sleep(Duration::from_millis(300)).await;
    relay.release_replies();
    tokio::time::sleep(Duration::from_millis(200)).await;
    relay.resume();

    let resumed = std::time::Instant::now();
    let ended = loop {
        if let Some(ended) = relay.ended() {
            break ended;
        }
        assert!(resumed.elapsed() < PATIENCE, "the client's connection had not ended {PATIENCE:?} after the relay resumed: {:?}", tally(&relay.written()));
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let written = relay.written();
    assert_eq!(ended, Ended::Fin, "how the client's connection ended, the broker having read {:?}", tally(&written));
    assert_eq!(written.iter().filter(|&&kind| kind == PUBLISH).count(), BEFORE + AFTER, "the PUBLISHes the broker read: {:?}", tally(&written));
    assert_eq!(written.last(), Some(&DISCONNECT), "the broker's last packet from the client: {:?}", tally(&written));
}

/// A draining server delivers the `cancel` that releases the last call it holds before its
/// inbound stream ends. The link releases a call on its `cancel` before delivering the frame, and
/// the drain ends the inbound stream once no call is held, so the two have to be ordered.
#[tokio::test(flavor = "multi_thread")]
async fn drain_delivers_the_cancel_that_releases_the_last_call() {
    const HELD: &str = "link.held";
    let broker = Mosquitto::start().await;
    let server = prepared(broker.link().group("drain_cancel")).await;
    let mut inbound = server.listen(&[Pattern::from(HELD).into()]).await.expect("the server's link listens");
    let client = broker.link();
    let outbound = client.connect(&client_runtime()).await.expect("the client's link connects");

    let request = Frame::req(1, HELD, CallHeaders::new(), Data::new(Bytes::from_static(b"null")));
    (outbound.send)(Pattern::from(HELD), request, None).await.expect("the request is published");
    let held = match next_frame(&mut inbound).await {
        Some(Frame::Req { id, .. }) => id,
        other => panic!("the request did not reach the server, got: {other:?}"),
    };

    server.drain().await;
    (outbound.send)(Pattern::from(HELD), Frame::cancel(1), None).await.expect("the cancel is published");
    assert_eq!(
        next_frame(&mut inbound).await,
        Some(Frame::cancel(held)),
        "the cancel of the call the draining server held was not delivered",
    );
    client.close().await.expect("the client's link closes");
    server.close().await.expect("the server's link closes");
}

/// A server's drain returns only once the broker has stopped routing to it: a request published
/// after it returns finds no subscriber, and the broker's PUBACK 0x10 reaches the caller as
/// `unavailable` with `reason: "no_destination"`. A drain returning while its UNSUBSCRIBE waited
/// to be written or processed would leave the request routed to the draining server.
#[tokio::test(flavor = "multi_thread")]
async fn drain_returns_once_the_broker_stops_routing_to_the_server() {
    const DRAINED: &str = "link.drained";
    let broker = Mosquitto::start().await;
    let server = prepared(broker.link().group("drain_confirmed")).await;
    let mut inbound = server.listen(&[Pattern::from(DRAINED).into()]).await.expect("the server's link listens");
    let client = broker.link();
    let outbound = client.connect(&client_runtime()).await.expect("the client's link connects");
    let mut replies = outbound.replies;

    tokio::time::timeout(PATIENCE, server.drain()).await.expect("the drain returns once the broker has confirmed it");
    let request = Frame::req(1, DRAINED, CallHeaders::new(), Data::new(Bytes::from_static(b"null")));
    (outbound.send)(Pattern::from(DRAINED), request, None).await.expect("the request is published");

    let reply = tokio::time::timeout(PATIENCE, replies.next()).await.ok().flatten();
    let no_destination = |error: &ulo_rpc::ErrorBody| {
        error.kind == ErrorKind::Unavailable
            && error.details.iter().any(|detail| matches!(detail, Detail::ErrorInfo { reason, .. } if reason == "no_destination"))
    };
    assert!(
        matches!(&reply, Some(Frame::Err { id: 1, error, .. }) if no_destination(error)),
        "a request published once the drain returned was not answered `no_destination`, got: {reply:?}",
    );
    assert!(inbound.next().now_or_never().is_none_or(|delivery| delivery.is_none()), "the drained server received the request");
    client.close().await.expect("the client's link closes");
    server.close().await.expect("the server's link closes");
}

/// A drain dropped before the broker confirmed its UNSUBSCRIBEs, as the core drops it at the
/// drain's deadline, logs the filters the broker had not confirmed. On a current-thread runtime
/// the event loop cannot run between the drain's first poll and its drop, so nothing is confirmed.
#[tokio::test]
async fn a_drain_dropped_before_the_broker_confirms_logs_the_filters() {
    const UNCONFIRMED: &str = "link.unconfirmed";
    capture();
    let broker = Mosquitto::start().await;
    let server = prepared(broker.link().group("drain_unconfirmed")).await;
    let _inbound = server.listen(&[Pattern::from(UNCONFIRMED).into()]).await.expect("the server's link listens");

    assert!(server.drain().now_or_never().is_none(), "the drain returned before the event loop could write its UNSUBSCRIBE");

    let warnings = capture().warnings(thread::current().id());
    let filter = format!("$share/drain_unconfirmed/{UNCONFIRMED}");
    assert!(
        warnings.iter().any(|line| {
            line.starts_with("the drain's deadline passed before the MQTT broker confirmed the unsubscribe") && line.contains(&filter)
        }),
        "no `warn` naming the unconfirmed filter `{filter}`: {warnings:?}",
    );
    server.close().await.expect("the server's link closes");
}

/// The broker puts every request routed to a server instance in flight at once, holding none back
/// for flow control: the link announces a Receive Maximum of 65,535 in its CONNECT, and Mosquitto
/// otherwise applies its own `max_inflight_messages`, 20 unset. The server reaches the broker
/// through a relay that, once armed, forwards nothing the server writes, so no PUBACK reaches the
/// broker and every request it sends stays unacknowledged.
#[tokio::test(flavor = "multi_thread")]
async fn the_broker_holds_back_no_request_for_flow_control() {
    const FLOODED: &str = "link.flooded";
    const SENT: usize = 50;
    let broker = Mosquitto::start().await;
    let relay = Muting::start(broker.server).await;
    let server = prepared(Mqtt::url(format!("mqtt://{}", relay.addr)).group("flow_control")).await;
    let mut inbound = server.listen(&[Pattern::from(FLOODED).into()]).await.expect("the server's link listens");
    relay.mute();
    let client = broker.link();
    let outbound = client.connect(&client_runtime()).await.expect("the client's link connects");

    for id in 1..=SENT as u64 {
        let request = Frame::req(id, FLOODED, CallHeaders::new(), Data::new(Bytes::from_static(b"null")));
        (outbound.send)(Pattern::from(FLOODED), request, None).await.expect("the request is published");
    }
    let mut received = 0;
    while received < SENT {
        match next_frame(&mut inbound).await {
            Some(Frame::Req { .. }) => received += 1,
            other => panic!("{received} of {SENT} requests reached the server unacknowledged; then: {other:?}"),
        }
    }
    client.close().await.expect("the client's link closes");
    server.close().await.expect("the server's link closes");
}

/// A server's link keeps its connection past `close` only until the broker closes it or for
/// `CUT_GRACE`: through a relay that forwards nothing the server writes once muted, the broker
/// never reads the DISCONNECT and never closes the connection, and the link drops it at the grace,
/// not at its keep-alive's missed PINGRESP ten seconds on.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_s_connection_ends_at_the_grace_when_the_broker_does_not_close_it() {
    let broker = Mosquitto::start().await;
    let relay = Muting::start(broker.server).await;
    let server = prepared(Mqtt::url(format!("mqtt://{}", relay.addr)).group("grace")).await;
    let _inbound = server.listen(&[Pattern::from("link.grace").into()]).await.expect("the server's link listens");
    relay.mute();
    server.close().await.expect("the server's link closes");
    let closed = std::time::Instant::now();
    let ended = loop {
        if let Some(ended) = relay.ended() {
            break ended;
        }
        assert!(closed.elapsed() < Duration::from_secs(10), "the server's link still held its connection 10 s after `close`");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let kept = ended.saturating_duration_since(closed);
    assert!(
        kept >= CUT_GRACE - Duration::from_millis(100) && kept < CUT_GRACE + Duration::from_secs(1),
        "the server's link dropped its connection {kept:?} after `close`, where the grace is {CUT_GRACE:?}"
    );
}

/// Each side's grace runs on the clock it was given: a server's on the app's `Timer`, which
/// `prepare` reads, and a client's on the runtime `connect` is handed. Through relays that forward
/// nothing either link writes once muted, the broker never reads a DISCONNECT and never closes a
/// connection, so each link holds its connection until its clock says the grace has passed,
/// however far the wall clock runs past it.
#[tokio::test(flavor = "multi_thread")]
async fn each_side_s_grace_runs_on_the_clock_it_was_given() {
    let broker = Mosquitto::start().await;
    let clock = Held::default();
    let app = ulo::App::builder(Root)
        .runtime(ulo_runtime_tokio::Tokio::current())
        .timer(clock.clone())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects");
    let handed = Arc::clone(app.handle().runtime().expect("the app's runtime"));

    let server_relay = Muting::start(broker.server).await;
    let mut server = Mqtt::url(format!("mqtt://{}", server_relay.addr)).group("clocked");
    server.prepare(&app.handle()).await.expect("the server's link prepares");
    let _inbound = server.listen(&[Pattern::from("link.clocked").into()]).await.expect("the server's link listens");
    let client_relay = Muting::start(broker.server).await;
    let client = Mqtt::url(format!("mqtt://{}", client_relay.addr));
    let _outbound = client.connect(&handed).await.expect("the client's link connects");

    server_relay.mute();
    client_relay.mute();
    server.close().await.expect("the server's link closes");
    client.close().await.expect("the client's link closes");
    let closed = std::time::Instant::now();
    while clock.asked(CUT_GRACE) < 2 {
        assert!(closed.elapsed() < PATIENCE, "the links asked their clocks for {} of their two graces", clock.asked(CUT_GRACE));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(CUT_GRACE + Duration::from_secs(1)).await;
    assert_eq!(server_relay.ended(), None, "the server's link dropped its connection on a clock other than the app's");
    assert_eq!(client_relay.ended(), None, "the client's link dropped its connection on a clock other than the runtime it was handed");

    clock.fire();
    let fired = std::time::Instant::now();
    while server_relay.ended().is_none() || client_relay.ended().is_none() {
        assert!(fired.elapsed() < PATIENCE, "a link still held its connection {PATIENCE:?} after its clock passed the grace");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A server's link after `prepare` on an app that hands it the tokio runtime's clock, which
/// `listen` refuses to go without.
async fn prepared(mut link: Mqtt) -> Mqtt {
    let app = ulo::App::builder(Root)
        .runtime(ulo_runtime_tokio::Tokio::current())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects");
    link.prepare(&app.handle()).await.expect("the server's link prepares");
    link
}

struct Root;

impl ulo::Module for Root {
    fn identity(&self) -> ulo::ModuleIdentity {
        ulo::ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ulo::ModuleDef<'_>) {
        let _ = m;
    }
}

/// A clock whose sleeps end only once the test fires it, counting each length asked of it.
#[derive(Clone, Default)]
struct Held {
    asked: Arc<Mutex<Vec<Duration>>>,
    fired: Arc<std::sync::atomic::AtomicBool>,
    wake: Arc<tokio::sync::Notify>,
}

impl Held {
    fn asked(&self, length: Duration) -> usize {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner).iter().filter(|&&asked| asked == length).count()
    }

    fn fire(&self) {
        self.fired.store(true, Ordering::Release);
        self.wake.notify_waiters();
    }
}

impl ulo::Timer for Held {
    fn sleep(&self, d: Duration) -> ulo::BoxFuture<'static, ()> {
        self.asked.lock().unwrap_or_else(PoisonError::into_inner).push(d);
        let (fired, wake) = (Arc::clone(&self.fired), Arc::clone(&self.wake));
        Box::pin(async move {
            loop {
                // Made before the check: `notify_waiters` wakes a `Notified` from its creation.
                let woken = wake.notified();
                if fired.load(Ordering::Acquire) {
                    return;
                }
                woken.await;
            }
        })
    }

    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }

    fn try_sleep(&self, d: Duration) -> ulo::BoxFuture<'static, Result<(), ulo::Refused>> {
        let sleep = ulo::Timer::sleep(self, d);
        Box::pin(async move {
            sleep.await;
            Ok(())
        })
    }
}

/// A TCP relay to `target` for one connection that, once muted, forwards what the target sends
/// and nothing the other side writes.
struct Muting {
    addr: SocketAddr,
    muted: Arc<std::sync::atomic::AtomicBool>,
    /// When the other side's writing half ended.
    ended: Arc<Mutex<Option<std::time::Instant>>>,
}

impl Muting {
    async fn start(target: SocketAddr) -> Muting {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.expect("a loopback port");
        let addr = listener.local_addr().expect("the relay's address");
        let muted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let outward = Arc::clone(&muted);
        let ended: Arc<Mutex<Option<std::time::Instant>>> = Arc::default();
        let recorded = Arc::clone(&ended);
        tokio::spawn(async move {
            let Ok((inner, _)) = listener.accept().await else { return };
            let Ok(outer) = tokio::net::TcpStream::connect(target).await else { return };
            let (mut inner_read, mut inner_write) = inner.into_split();
            let (mut outer_read, mut outer_write) = outer.into_split();
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut outer_read, &mut inner_write).await;
            });
            let mut buffer = vec![0u8; 16 * 1024];
            loop {
                let read = inner_read.read(&mut buffer).await.unwrap_or(0);
                if read == 0 {
                    *recorded.lock().unwrap_or_else(PoisonError::into_inner) = Some(std::time::Instant::now());
                    return;
                }
                if !outward.load(Ordering::Acquire) && outer_write.write_all(&buffer[..read]).await.is_err() {
                    return;
                }
            }
        });
        Muting { addr, muted, ended }
    }

    fn ended(&self) -> Option<std::time::Instant> {
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn mute(&self) {
        self.muted.store(true, Ordering::Release);
    }
}

/// The process's subscriber, installed by the first test that reads it. A thread-local one would
/// not do: tracing caches whether a callsite is enabled from the first thread to reach it, and a
/// test without the subscriber reaching the `warn` first would disable it for the one with it.
fn capture() -> &'static Capture {
    static CAPTURE: OnceLock<Capture> = OnceLock::new();
    CAPTURE.get_or_init(|| {
        let capture = Capture::default();
        tracing::subscriber::set_global_default(capture.clone()).expect("no other subscriber is installed");
        capture
    })
}

/// Every `warn` and `error` event, as its message followed by `name=value` for each other field,
/// with the thread it was emitted on.
#[derive(Clone, Default)]
struct Capture {
    lines: Arc<Mutex<Vec<(ThreadId, String)>>>,
    next_span: Arc<AtomicU64>,
}

impl Capture {
    fn warnings(&self, on: ThreadId) -> Vec<String> {
        let lines = self.lines.lock().unwrap_or_else(PoisonError::into_inner);
        lines.iter().filter(|(thread, _)| *thread == on).map(|(_, line)| line.clone()).collect()
    }
}

impl tracing::Subscriber for Capture {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_span() || *metadata.level() <= Level::WARN
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(self.next_span.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &TraceEvent<'_>) {
        let mut line = Line::default();
        event.record(&mut line);
        let line = format!("{}{}", line.message, line.fields);
        self.lines.lock().unwrap_or_else(PoisonError::into_inner).push((thread::current().id(), line));
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

#[derive(Default)]
struct Line {
    message: String,
    fields: String,
}

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields.push_str(&format!(" {}={value:?}", field.name()));
        }
    }
}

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

/// A server's link dropped without `close`, as it is when its app drops before the close
/// step, closes its connection: the event loop owns it, and a dropped `JoinHandle` leaves the loop
/// running, subscribed and reconnecting. The link reaches Mosquitto through a relay of its own,
/// which counts the connections the broker still holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_link_dropped_without_close_closes_its_connection() {
    let broker = Mosquitto::start().await;
    let relay = Relay::start(broker.server).await;
    let server = prepared(Mqtt::url(format!("mqtt://{}", relay.addr())).group("dropped")).await;
    let inbound = server.listen(&[Pattern::from("link/dropped").into()]).await.expect("the server's link listens");
    assert!(relay.open().await > 0, "the listening server's link holds no connection through its relay");
    drop(inbound);
    drop(server);
    released(&relay, "the server's link dropped without `close`").await;
}

/// A client's link dropped without `close`, with the outbound it answered, as a dropped
/// `RpcClient` whose spawned close never ran drops them, closes its connection: its event loop
/// ends only at `close` or when the connection fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_link_dropped_without_close_closes_its_connection() {
    let broker = Mosquitto::start().await;
    let client = broker.client_link(&[]);
    let outbound = client.connect(&client_runtime()).await.expect("the client's link connects");
    assert!(broker.relay.open().await > 0, "the connected client's link holds no connection through its relay");
    drop(outbound);
    drop(client);
    released(&broker.relay, "the client's link dropped without `close`").await;
}

/// A server's link dropped holding a call whose delivery nobody answers closes its
/// connection, undrained and drained. A held call's reply path holds the event loop's request
/// channel and the table the call is held in, and the table holds the path; the event loop owns
/// the connection and the link's drop aborts it, so the connection closes whatever the table
/// holds, and the link's unit tests check that the table goes too. The request comes from a
/// client reaching the broker through the suite's relay, so the server's relay counts the
/// server's connection alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_link_dropped_holding_a_call_closes_its_connection() {
    let broker = Mosquitto::start().await;
    let client = broker.client_link(&[]);
    let outbound = client.connect(&client_runtime()).await.expect("the client's link connects");
    for (id, drained) in [(1, false), (2, true)] {
        let pattern = if drained { "link/held/drained" } else { "link/held" };
        let relay = Relay::start(broker.server).await;
        let server = prepared(Mqtt::url(format!("mqtt://{}", relay.addr())).group(if drained { "held_drained" } else { "held" })).await;
        let mut inbound = server.listen(&[Pattern::from(pattern).into()]).await.expect("the server's link listens");
        let request = Frame::req(id, pattern, CallHeaders::new(), Data::new(Bytes::from_static(b"null")));
        (outbound.send)(Pattern::from(pattern), request, None).await.expect("the request is published");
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

mod tasks;

/// A panic in the server's event loop ends the server as a transport failure naming the
/// link and the task, the panic redacted.
#[tokio::test]
async fn a_panicking_server_task_is_a_panicked_failure_the_core_recognises() {
    let broker = Mosquitto::start().await;
    let plant = ulo_rpc::link::PlantedPanic::new("event loop", tasks::PANIC_TEXT);
    tasks::server_task_panics(broker.link().panic_in(plant.clone()), plant, "the MQTT link's event loop panicked: ").await;
}

/// A panic in the client's event loop fails the call waiting on it holding the panic.
#[tokio::test]
async fn a_panicking_client_task_fails_the_waiting_call_holding_the_redacted_panic() {
    let broker = Mosquitto::start().await;
    let plant = ulo_rpc::link::PlantedPanic::new("event loop", tasks::PANIC_TEXT);
    tasks::client_task_panics(broker.link(), broker.link().panic_in(plant.clone()), plant, "the MQTT link's event loop panicked: ").await;
}

/// The link's event loops end with their owner, closed or dropped.
#[tokio::test]
async fn start_stop_cycles_leave_no_task_running() {
    let broker = Mosquitto::start().await;
    tasks::cycles_leave_no_task_running(|handle| broker.link().with_handle(handle), Mqtt::live_tasks, tasks::Counted::LinkAndRuntime).await;
}

/// A client call or event on a pattern holding an MQTT wildcard is refused before it is
/// published, and `RpcClient` answers it `BadRequest` with `reason: "name_invalid"`, each frame
/// alone, the connection carrying the next. Planted break: `topic_name` accepting every pattern,
/// which leaves rumqttc's refusal answered `Unavailable`.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_frame_on_a_wildcard_pattern_is_refused_bad_request() {
    let broker = Mosquitto::start().await;
    let client = ulo_rpc::RpcClient::new(broker.client_link(&[]), client_runtime()).expect("the link is usable");
    for pattern in ["orders/+", "orders/#", "orders/+/created"] {
        let refused = client.request::<_, ()>(pattern, &()).timeout(Duration::from_secs(10)).await.expect_err(pattern);
        assert_eq!((refused.kind(), refused.reason()), (ErrorKind::BadRequest, Some("name_invalid")), "{pattern}: {refused:?}");
    }
    let refused = client.emit("orders/#", &()).await.expect_err("an event on `orders/#`");
    assert_eq!((refused.kind(), refused.reason()), (ErrorKind::BadRequest, Some("name_invalid")), "{refused:?}");
    client.emit("orders/created", &()).await.expect("an event on a topic name is published on the same connection");
}
