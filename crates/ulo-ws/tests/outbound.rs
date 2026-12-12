//! What a connection writes while its peer is not taking bytes, through a table served on an
//! in-memory pipe whose server end the test holds shut ([`support::pipe::Gate`]) or keeps small.
//!
//! Under `overflow = drop_oldest` a full queue drops the oldest broadcast or `send` frame, never an
//! answer, so every message with an `id` is answered once the peer reads again. A peer that takes
//! nothing for `pong_timeout` ends its connection as `Lost`, where the read loop would otherwise
//! wait in its write for good; a peer that keeps taking bytes, however slowly, keeps it.

mod support;

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{SinkExt, Stream, StreamExt, stream};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use tokio::sync::Notify;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;
use ulo::app::Bound as Serving;
use ulo_transport::{CallError, ErrorKind};
use ulo::{App, AppHandle, Dep, Module, ModuleDef, ModuleIdentity, Signal, controller, handlers, injectable};
use ulo_ws::{ConnectCx, ConnectRefused, Connection, DisconnectReason, Frame, Handshake, OnConnect, OnDisconnect};

use support::pipe::{self, Gate, TableServer};
use support::within;

/// What the gateways report to the test.
#[derive(Default)]
struct Probe {
    conn: Mutex<Option<Connection>>,
    connected: Notify,
    entered: Notify,
    release: Notify,
    answered: Notify,
    ended: Mutex<Vec<DisconnectReason>>,
    disconnected: Notify,
}

#[derive(Clone, Default)]
struct Shared(Arc<Probe>);

impl Shared {
    fn conn(&self) -> Connection {
        self.0.conn.lock().unwrap_or_else(PoisonError::into_inner).clone().expect("`OnConnect` ran")
    }

    fn connected(&self, conn: &Connection) {
        *self.0.conn.lock().unwrap_or_else(PoisonError::into_inner) = Some(conn.clone());
        self.0.connected.notify_one();
    }

    fn ended(&self, why: DisconnectReason) {
        self.0.ended.lock().unwrap_or_else(PoisonError::into_inner).push(why);
        self.0.disconnected.notify_one();
    }
}

/// Dropped as its message's execution ends, after the message's answer is queued; it reports the
/// drop once `ask` has marked it, so the connect execution's own instance reports nothing.
#[injectable(execution)]
struct Witness {
    probe: Dep<Shared>,
    #[construct(default)]
    asked: AtomicBool,
}

impl Drop for Witness {
    fn drop(&mut self) {
        if *self.asked.get_mut() {
            self.probe.0.answered.notify_one();
        }
    }
}

#[controller]
struct Evict {
    witness: Dep<Witness>,
}

#[handlers]
#[ulo_ws::gateway(path = "/evict", port = own, max_outbound = 2, overflow = drop_oldest)]
impl Evict {
    /// Answers once the test releases it.
    #[ulo_ws::message("ask")]
    async fn ask(&self) -> &'static str {
        self.held().await;
        "answer"
    }

    /// Fails once the test releases it.
    #[ulo_ws::message("fail")]
    async fn fail(&self) -> Result<&'static str, CallError> {
        self.held().await;
        Err(CallError::new(ErrorKind::BadRequest, "refused"))
    }

    /// Streams one item once the test releases it.
    #[ulo_ws::message("stream")]
    async fn stream(&self) -> impl Stream<Item = Result<&'static str, CallError>> + use<> {
        self.held().await;
        stream::iter([Ok("item")])
    }
}

impl Evict {
    async fn held(&self) {
        self.witness.asked.store(true, Ordering::SeqCst);
        self.witness.probe.0.entered.notify_one();
        self.witness.probe.0.release.notified().await;
    }
}

impl OnConnect for Evict {
    async fn on_connect(&self, cx: &ConnectCx) -> Result<(), ConnectRefused> {
        self.witness.probe.connected(cx.conn());
        Ok(())
    }
}

/// The time a peer has to take a byte of a pending write.
const PONG: Duration = Duration::from_millis(200);

#[controller]
struct Stall {
    probe: Dep<Shared>,
}

#[handlers]
#[ulo_ws::gateway(path = "/stall", port = own, ping_interval = ulo::Bound::Unbounded, pong_timeout = ulo::Bound::After(PONG))]
impl Stall {
    /// An answer of `n` bytes.
    #[ulo_ws::message("large")]
    fn large(&self, n: ulo_ws::Payload<usize>) -> String {
        "x".repeat(n.0)
    }
}

impl OnDisconnect for Stall {
    async fn on_disconnect(&self, _conn: &Connection, why: DisconnectReason) {
        self.probe.ended(why);
    }
}

struct Root(Shared);

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.value(self.0.clone());
        m.provide::<Witness>();
        m.controller::<Evict>();
        m.controller::<Stall>();
    }
}

struct Running {
    server: TableServer,
    handle: AppHandle,
    serving: tokio::task::JoinHandle<()>,
}

async fn start(probe: &Shared) -> Running {
    let server = TableServer::default();
    let app: App<Serving> = App::builder(Root(probe.clone()))
        .runtime(ulo_runtime_tokio::Tokio::current())
        .drain_timeout(Duration::from_secs(2))
        .wire()
        .unwrap_or_else(|error| panic!("the app did not wire: {error}"))
        .connect()
        .await
        .unwrap_or_else(|error| panic!("the app did not connect: {error}"))
        .bind(server.clone())
        .listen()
        .await
        .unwrap_or_else(|error| panic!("the app did not listen: {error}"));
    let handle = app.handle();
    let serving = tokio::spawn(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    });
    Running { server, handle, serving }
}

impl Running {
    async fn stop(self) {
        within("the app's close", async {
            let _ = self.handle.close(Signal::new("test")).await;
            let _ = self.serving.await;
        })
        .await;
    }
}

async fn send<S>(client: &mut WebSocketStream<S>, message: Value)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    client.send(Message::text(message.to_string())).await.unwrap_or_else(|error| panic!("sending {message} failed: {error}"));
}

async fn next_text<S>(client: &mut WebSocketStream<S>) -> String
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match within("the next message", client.next()).await {
        Some(Ok(Message::Text(text))) => text.as_str().to_owned(),
        other => panic!("expected a text message, got {other:?}"),
    }
}

/// With the connection's write held at a shut gate, `event`'s answer queued behind it and the queue
/// then overflowed by two `send` frames: what the queue held ahead of them that is droppable goes
/// first, and the answer's last frame stays where it was queued, so the client reads it once the
/// gate opens, then the newest frame.
async fn answer_survives_overflow(event: &str, answered: Value) {
    let probe = Shared::default();
    let app = start(&probe).await;
    let gate = Gate::shut();
    let mut client = pipe::connect(&app.server.table(), "/evict", 64 * 1024, gate.clone()).await;
    within("`OnConnect`", probe.0.connected.notified()).await;
    let conn = probe.conn();

    send(&mut client, json!({ "event": event, "id": 1 })).await;
    within("the handler running", probe.0.entered.notified()).await;
    conn.send(Frame::text("\"first\"")).await.expect("the connection is open");
    within("the write of the first frame waiting at the gate", gate.blocked()).await;

    probe.0.release.notify_one();
    within("the answer queued", probe.0.answered.notified()).await;
    conn.send(Frame::text("\"second\"")).await.expect("the connection is open");
    conn.send(Frame::text("\"third\"")).await.expect("a send over the limit under `drop_oldest` succeeds");

    gate.release();
    assert_eq!(next_text(&mut client).await, "\"first\"");
    let answer: Value = serde_json::from_str(&next_text(&mut client).await).expect("a JSON frame");
    assert_eq!(answer, answered, "the answer was dropped from the full queue");
    assert_eq!(next_text(&mut client).await, "\"third\"", "the newest frame, the oldest droppable one having gone");

    let _ = client.close(None).await;
    app.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_oldest_drops_a_send_frame_and_keeps_the_answer_queued_ahead_of_it() {
    answer_survives_overflow("ask", json!({ "id": 1, "data": "answer" })).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_oldest_keeps_an_error_envelope_queued_ahead_of_a_send_frame() {
    answer_survives_overflow("fail", json!({ "id": 1, "error": { "kind": "bad_request", "message": "refused", "details": [] } })).await;
}

/// The stream's item is droppable and goes first; its `complete` is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_oldest_drops_a_streamed_item_and_keeps_the_stream_s_complete() {
    answer_survives_overflow("stream", json!({ "id": 1, "complete": true })).await;
}

/// A peer that stops reading leaves the server's write pending once the pipe is full; after
/// `pong_timeout` with no byte taken the connection ends as `Lost`, and the clock that ends it is
/// the paused runtime's, which moves only when every task waits.
#[tokio::test(start_paused = true)]
async fn a_peer_that_reads_nothing_for_pong_timeout_ends_its_connection_as_lost() {
    let probe = Shared::default();
    let app = start(&probe).await;
    let mut client = pipe::connect(&app.server.table(), "/stall", 1024, Gate::open()).await;

    send(&mut client, json!({ "event": "large", "id": 1, "data": 64 * 1024 })).await;
    within("the connection's end", probe.0.disconnected.notified()).await;
    assert_eq!(*probe.0.ended.lock().unwrap_or_else(PoisonError::into_inner), [DisconnectReason::Lost]);

    drop(client);
    app.stop().await;
}

/// A peer reading a large answer a little at a time, each pause shorter than `pong_timeout` and
/// the whole read longer, keeps its connection and reads the whole answer.
#[tokio::test(start_paused = true)]
async fn a_peer_reading_slowly_keeps_its_connection() {
    let probe = Shared::default();
    let app = start(&probe).await;
    let Handshake::Switch(switch) = app.server.table().handshake(pipe::head("/stall"), None).await else {
        panic!("the upgrade to /stall was refused");
    };
    let (server, client) = tokio::io::duplex(1024);
    switch.serve(async move { Ok::<_, ulo::BoxError>(tokio_util::compat::TokioAsyncReadCompatExt::compat(server)) });
    let paced = Paced { io: client, pause: None };
    let mut client = WebSocketStream::from_raw_socket(paced, Role::Client, None).await;

    let size = 8 * 1024;
    send(&mut client, json!({ "event": "large", "id": 1, "data": size })).await;
    let answer: Value = serde_json::from_str(&next_text(&mut client).await).expect("a JSON frame");
    assert_eq!(answer["data"].as_str().map(str::len), Some(size));
    assert!(probe.0.ended.lock().unwrap_or_else(PoisonError::into_inner).is_empty(), "the connection ended while the peer read");

    let _ = client.close(None).await;
    within("the connection's end", probe.0.disconnected.notified()).await;
    app.stop().await;
}

/// The client's end of a pipe, reading at most 512 bytes at a time and pausing for three quarters
/// of `pong_timeout` after each read.
struct Paced {
    io: DuplexStream,
    pause: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl AsyncRead for Paced {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if let Some(pause) = &mut self.pause {
            if pause.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            self.pause = None;
        }
        let mut chunk = [0u8; 512];
        let mut part = ReadBuf::new(&mut chunk[..buf.remaining().min(512)]);
        let read = Pin::new(&mut self.io).poll_read(cx, &mut part);
        if read.is_ready() && !part.filled().is_empty() {
            buf.put_slice(part.filled());
            self.pause = Some(Box::pin(tokio::time::sleep(PONG * 3 / 4)));
        }
        read
    }
}

impl AsyncWrite for Paced {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}
