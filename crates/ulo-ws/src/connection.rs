//! One connection: the read loop, the outbound queue, the limits and close codes, keep-alive on the
//! app's `Timer`, the per-message execution, and `on_disconnect` as a terminal execution. The
//! handshake and the connection phase are here too, shared by the hand-off on the HTTP server's
//! port and the standalone server.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use async_tungstenite::WebSocketStream;
use async_tungstenite::tungstenite::error::ProtocolError;
use async_tungstenite::tungstenite::handshake::derive_accept_key;
use async_tungstenite::tungstenite::protocol::frame::coding::CloseCode as WireCode;
use async_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use async_tungstenite::tungstenite::{Error as WsError, Message};
use bytes::Bytes;
use event_listener::{Event, EventListener};
use futures_channel::{mpsc, oneshot};
use futures_core::stream::BoxStream;
use futures_io::{AsyncRead, AsyncWrite};
use futures_util::future::{self, Either};
use futures_util::{FutureExt, SinkExt, StreamExt};
use http::header::{
    CONNECTION, CONTENT_TYPE, RETRY_AFTER, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL, SEC_WEBSOCKET_VERSION, UPGRADE,
    WWW_AUTHENTICATE,
};
use http::request::Parts;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version};
use serde::{Deserialize, Serialize};
use tracing::{Instrument, Span};
use ulo::{
    AppHandle, BoxError, BoxFuture, CancelReason, Closed, Cut, DrainToken, ExecOptions, Execution, ExecutionRef, Expiry,
    LateOutcome, ModuleRef, MountedHandler, Refused, Runtime, Shape, Spawn, TaskHandle, Timer, TraceContext, TraceMode, Transport,
};
use ulo_http::__private::HandshakeAnswers;
use ulo_transport::{CallError, ErrorKind, ShedLog, TaskSet, Tracked, Turns, span};
use ulo_transport::sync::{Changed, Watch};

use crate::handler::HandlerFn;
use crate::broadcast::NodeId;
use crate::codec::Codec;
use crate::envelope::{self, Frame, Head, MessageId};
use crate::close::{CloseCode, CloseCodeError, by_kind, check_reason, truncated};
use crate::gateway::{ConnectRefused, DisconnectReason, GatewayRuntime, GatewaySettings, Instance, Messages, Overflow, Refuse};
use crate::rooms::{BroadcastError, Hub};
use crate::session::SessionHandle;
use crate::table::{AnswerHold, CLOSE_GRACE, MessagesRead};
use crate::trace;
use crate::transport::{ConnectCx, ConnectInner, ConnectReply, ConnectionInfo, CxInner, NoHandler, Reply, UpgradeHead, Ws, WsConnect, WsCx};

/// A connection's id, unique across every process sharing a broadcast adapter: the process's
/// [`NodeId`] and a counter. [`Rooms::to_client`](crate::Rooms::to_client) addresses it, and
/// [`Broadcast::except`](crate::Broadcast::except) leaves it out. Displayed as the node's 32 hex
/// digits, `-`, and the counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConnId {
    pub(crate) node: NodeId,
    pub(crate) seq: u64,
}

impl ConnId {
    /// The process the connection lives on.
    pub fn node(&self) -> NodeId {
        self.node
    }
}

impl fmt::Display for ConnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.node, self.seq)
    }
}

/// A handle to one open connection: `Clone + Send + Sync`, every clone the same connection.
///
/// A handler reaches it through [`WsCx::conn`](crate::WsCx::conn), [`OnConnect`](crate::OnConnect)
/// through [`ConnectCx::conn`](crate::ConnectCx::conn), and [`OnDisconnect`](crate::OnDisconnect)
/// receives it. A hand-written [`Gateway`](crate::Gateway) sends frames and opens executions
/// through it. A clone kept after the connection ends refuses sends.
#[derive(Clone)]
pub struct Connection {
    pub(crate) inner: Arc<ConnInner>,
}

pub(crate) struct ConnInner {
    pub(crate) id: ConnId,
    pub(crate) info: ConnectionInfo,
    pub(crate) head: UpgradeHead,
    pub(crate) session: SessionHandle,
    pub(crate) outbound: Arc<Outbound>,
    pub(crate) hub: Arc<Hub>,
    pub(crate) gateway: Arc<GatewayRuntime>,
    pub(crate) app: AppHandle,
    pub(crate) timer: Arc<dyn Timer>,
    pub(crate) runtime: Arc<dyn Runtime>,
    /// The connect execution's trace context, its own once a `TraceSource` answered, the one the
    /// handshake carried otherwise: the parent of every execution the connection opens after it.
    /// Set once, as the connect phase's span is created.
    pub(crate) trace: OnceLock<TraceContext>,
}

impl Connection {
    /// The connection's id.
    pub fn id(&self) -> ConnId {
        self.inner.id
    }

    /// Joins `room`. A broadcast to the room reaches this connection from any process sharing
    /// the broadcast adapter; the membership itself is kept in this process alone. Joining a room
    /// twice is joining it once, and a connection that has ended joins nothing.
    pub async fn join(&self, room: impl Into<String>) {
        self.inner.hub.join(self.inner.id, room.into());
    }

    /// Leaves `room`; leaving a room the connection is not in does nothing.
    pub async fn leave(&self, room: &str) {
        self.inner.hub.leave(self.inner.id, room);
    }

    /// The rooms this connection is in, in no particular order; none once it has ended.
    pub fn rooms(&self) -> Vec<String> {
        self.inner.hub.rooms(self.inner.id)
    }

    /// Queues `frame` as one data message, as it stands: no envelope is added. Returns once it is
    /// queued, not once it is written.
    ///
    /// # Errors
    ///
    /// [`BroadcastError`] once the connection has closed or its close is under way, and for the
    /// send that finds `max_outbound` messages queued under `overflow = close`, which closes the
    /// connection with 1008 `slow consumer`. Under `overflow = drop_oldest` that send succeeds,
    /// dropping the oldest queued broadcast, `send` frame or streamed item, or, with only answers
    /// queued, this frame ([`Overflow::DropOldest`]). A `send` frame is a push nobody waits on, so
    /// under that policy it is lossy: `Ok` does not mean the client will read it, the frame being
    /// droppable as it arrives or while it waits in the queue.
    pub async fn send(&self, frame: Frame) -> Result<(), BroadcastError> {
        self.inner
            .outbound
            .push(frame.into_message(), Sent::Droppable)
            .map_err(|Gone| BroadcastError::new("the connection has closed"))
    }

    /// Closes the connection with `code` and `reason`, which `on_disconnect` receives as
    /// [`DisconnectReason::ServerClose`] ([`DisconnectReason::Drain`] for 1001 once the drain has
    /// begun). The reason is written as given, never prefixed with a kind, whatever the code.
    ///
    /// The Close frame is written after the messages already queued; the call returns once it is
    /// queued. A close requested after another, or after the client's Close, is not sent: the
    /// first stands, and the call still answers `Ok`.
    ///
    /// # Errors
    ///
    /// [`CloseCodeError::ReasonTooLong`] for a reason over 123 bytes of UTF-8 (RFC 6455 §5.5.1),
    /// with nothing queued, as [`ConnectRefused::code`](crate::ConnectRefused::code) refuses it.
    pub async fn close(&self, code: CloseCode, reason: &str) -> Result<(), CloseCodeError> {
        check_reason(reason)?;
        self.inner.outbound.request_close(code.get(), reason.to_owned());
        Ok(())
    }

    /// An execution in the gateway's module with this connection's inputs seeded:
    /// [`ConnectionInfo`], [`UpgradeHead`] and [`SessionHandle`], its trace parented on the
    /// connection's. A hand-written gateway runs one unit of work in it, a graphql-transport-ws
    /// `subscribe` for example, and cancels it with `cancel_with(CancelReason::ClientCancelled)`.
    /// The execution is the caller's: the connection does not cancel it when it ends.
    ///
    /// # Errors
    ///
    /// `Closed` once the app's drain has begun.
    pub fn open_execution(&self) -> Result<Execution, Closed> {
        let exec = Execution::open(self.inner.gateway.connect.module(), self.exec_options())?;
        self.seed(&exec);
        Ok(exec)
    }

    /// The connection's peer, path and id.
    pub fn info(&self) -> &ConnectionInfo {
        &self.inner.info
    }

    /// The upgrade request's head as the client sent it.
    pub fn head(&self) -> &UpgradeHead {
        &self.inner.head
    }

    /// The connection's session, untyped: [`SessionHandle::get`] reads it as `T`.
    pub fn session(&self) -> &SessionHandle {
        &self.inner.session
    }

    /// The app's `Timer`, which a hand-written gateway's own clocks read.
    pub fn timer(&self) -> &Arc<dyn Timer> {
        &self.inner.timer
    }

    /// The app's `Runtime`, which a hand-written gateway spawns its own tasks on.
    pub fn runtime(&self) -> &Arc<dyn Runtime> {
        &self.inner.runtime
    }

    pub(crate) fn app(&self) -> &AppHandle {
        &self.inner.app
    }

    /// The options of an execution the connection opens after its connect phase: the connect
    /// execution's trace context as its inbound context, so each message's span is a child of
    /// the connection's.
    pub(crate) fn exec_options(&self) -> ExecOptions {
        match self.inner.trace.get() {
            Some(ctx) => ExecOptions::new().trace(ctx.clone()),
            None => ExecOptions::new(),
        }
    }

    /// The connection's three inputs, seeded into `exec`.
    pub(crate) fn seed(&self, exec: &Execution) {
        exec.seed(self.inner.info.clone());
        exec.seed(self.inner.head.clone());
        exec.seed(self.inner.session.clone());
    }
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection").field("id", &self.inner.id).finish()
    }
}

/// The connection has closed, or its close is under way.
pub(crate) struct Gone;

/// A connection's outbound queue, written by its message tasks, its broadcasts and
/// `Connection::send`, and drained by its read loop, which owns the socket.
///
/// An `Event` keeps no permit for a waiter that has not registered yet, so each waiter registers
/// its listener before it reads the state it waits on.
pub(crate) struct Outbound {
    state: Mutex<OutState>,
    /// Wakes the read loop to write.
    wake: Event,
    /// Wakes the stream pumps waiting for room.
    space: Event,
    limit: Option<usize>,
    overflow: Overflow,
}

struct OutState {
    queue: VecDeque<(Message, Sent)>,
    /// The close the loop writes after the queue, the first requested.
    close: Option<(u16, String)>,
    closed: bool,
}

/// What a queued message is to the client, which decides whether `overflow = drop_oldest` may drop
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sent {
    /// A broadcast, a `Connection::send` frame or a streamed answer's item: droppable.
    Droppable,
    /// What ends a message the client sent: a single answer, a `complete`, or an error envelope.
    /// Never dropped, since a client waiting on the message's `id` would wait for good.
    Answer,
}

impl Outbound {
    pub(crate) fn new(limit: Option<usize>, overflow: Overflow) -> Self {
        Outbound {
            state: Mutex::new(OutState { queue: VecDeque::new(), close: None, closed: false }),
            wake: Event::new(),
            space: Event::new(),
            limit,
            overflow,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, OutState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `message` under the overflow policy. Over the limit under `Overflow::Close` the
    /// connection closes with 1008 "slow consumer" and what is queued is discarded. Under
    /// `Overflow::DropOldest` the oldest `Sent::Droppable` message queued is dropped; with none
    /// queued, a droppable `message` is dropped itself and an answer is queued past the limit.
    /// What goes past it is at most `max_inflight` answers: the loop takes the whole queue each
    /// turn and reads at most one message between two takes, a message counts under
    /// `max_inflight` until its answer is queued, and a stream's last frame waits for room.
    pub(crate) fn push(&self, message: Message, sent: Sent) -> Result<(), Gone> {
        let mut state = self.lock();
        if state.closed || state.close.is_some() {
            return Err(Gone);
        }
        let full = self.limit.is_some_and(|limit| state.queue.len() >= limit);
        if full {
            match self.overflow {
                Overflow::DropOldest => match state.queue.iter().position(|(_, queued)| *queued == Sent::Droppable) {
                    Some(oldest) => drop(state.queue.remove(oldest)),
                    None if sent == Sent::Droppable => return Ok(()),
                    None => {}
                },
                Overflow::Close => {
                    state.queue.clear();
                    state.close = Some((1008, "slow consumer".to_owned()));
                    drop(state);
                    self.wake.notify(1);
                    return Err(Gone);
                }
            }
        }
        state.queue.push_back((message, sent));
        drop(state);
        self.wake.notify(1);
        Ok(())
    }

    /// Queues `message` once the queue has room. A streamed answer is written at the pace the
    /// client reads it rather than tripping the overflow policy, which governs what is queued
    /// without waiting: broadcasts, `Connection::send`, and single answers and error envelopes.
    /// Its items are `Sent::Droppable` and its last frame `Sent::Answer`.
    pub(crate) async fn push_wait(&self, message: Message, sent: Sent) -> Result<(), Gone> {
        let mut message = Some((message, sent));
        loop {
            let room = self.space.listen();
            {
                let mut state = self.lock();
                if state.closed || state.close.is_some() {
                    return Err(Gone);
                }
                if self.limit.is_none_or(|limit| state.queue.len() < limit) {
                    if let Some(message) = message.take() {
                        state.queue.push_back(message);
                    }
                    drop(state);
                    self.wake.notify(1);
                    return Ok(());
                }
            }
            room.await;
        }
    }

    pub(crate) fn request_close(&self, code: u16, reason: String) {
        let mut state = self.lock();
        if !state.closed && state.close.is_none() {
            state.close = Some((code, truncated(reason)));
        }
        drop(state);
        self.wake.notify(1);
    }

    /// Everything queued, and the close requested after it, if any.
    fn take(&self) -> (VecDeque<Message>, Option<(u16, String)>) {
        let mut state = self.lock();
        let queue = std::mem::take(&mut state.queue).into_iter().map(|(message, _)| message).collect();
        let close = state.close.take();
        if close.is_some() {
            state.closed = true;
        }
        drop(state);
        self.space.notify(usize::MAX);
        (queue, close)
    }

    fn shut(&self) {
        let mut state = self.lock();
        state.closed = true;
        state.queue.clear();
        drop(state);
        self.space.notify(usize::MAX);
    }

    /// Refuses everything pushed from now on and returns what was queued before: the messages a
    /// task pushed after the loop last took the queue, which the close frame follows. `shut`
    /// would discard them.
    fn shut_taking(&self) -> VecDeque<Message> {
        let mut state = self.lock();
        state.closed = true;
        let queued = std::mem::take(&mut state.queue).into_iter().map(|(message, _)| message).collect();
        drop(state);
        self.space.notify(usize::MAX);
        queued
    }
}

/// Where a server or the hand-off is in its life, as its connections read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Serving,
    Draining,
}

/// The connections one server or the hand-off runs: their tasks, the drain signal they watch,
/// and the drain token their cleanups open terminal executions with.
pub(crate) struct Tracker {
    pub(crate) places: Arc<Places>,
    messages_read: MessagesRead,
    answer_hold: AnswerHold,
    phase: Watch<Phase>,
    token: Watch<Option<DrainToken>>,
    tasks: Mutex<HashMap<u64, TaskHandle>>,
    next: AtomicU64,
    live: Watch<usize>,
    /// Every connection's task and every message task one starts, which `close` polls once
    /// before it waits.
    pub(crate) turns: Turns,
}

impl Tracker {
    /// `max_inflight` is the server's bound on the messages all its connections have in flight
    /// together, `None` for no bound; `messages_read` counts every data message they read, and
    /// `answer_hold` is awaited before each answer is queued.
    pub(crate) fn new(max_inflight: Option<usize>, messages_read: MessagesRead, answer_hold: AnswerHold) -> Arc<Tracker> {
        Arc::new(Tracker {
            places: Arc::new(Places::new(max_inflight)),
            messages_read,
            answer_hold,
            phase: Watch::new(Phase::Serving),
            token: Watch::new(None),
            tasks: Mutex::new(HashMap::new()),
            next: AtomicU64::new(0),
            live: Watch::new(0),
            turns: Turns::default(),
        })
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.phase.read(|phase| *phase == Phase::Draining)
    }

    /// Runs `fut` as a task on `runtime` until it ends or [`close`](Self::close) aborts it.
    pub(crate) fn spawn(self: &Arc<Self>, runtime: &dyn Spawn, fut: impl Future<Output = ()> + Send + 'static) {
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        self.live.modify(|live| *live += 1);
        let guard = TaskGuard { tracker: Arc::clone(self), key };
        // Spawned under the lock, so a task that ends at once removes its entry only after the
        // entry is in; a runtime's `spawn` does not poll the task before it returns.
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        let task = runtime.spawn(Box::pin(self.turns.track(async move {
            let _guard = guard;
            fut.await;
        })));
        tasks.insert(key, task);
    }

    /// Raises the drain: idle connections close with 1001 at once, busy ones stop reading,
    /// finish their messages and then close. Returns once every connection has ended.
    pub(crate) async fn drain(&self, token: DrainToken) {
        self.token.modify(|slot| *slot = Some(token));
        self.phase.modify(|phase| *phase = Phase::Draining);
        self.live.wait_for(|live| *live == 0).await;
    }

    /// Aborts every connection left and returns once their tasks have ended. After the drain has
    /// begun the connections first get `grace` to end on their own: a message abandoned at the
    /// drain's end leaves its connection to send 1001 and finish the close handshake, which an
    /// abort now would cut.
    ///
    /// The core drops a `close` after its first poll when the shutdown cap has expired, so its
    /// first poll polls every connection and message task once, a message's task before its
    /// connection's: a message the drain's end abandoned leaves its connection with no message in
    /// flight, and the connection's poll writes the 1001 close. The abort also runs if this
    /// future is dropped during the grace.
    pub(crate) async fn close(&self, grace: BoxFuture<'static, ()>) {
        let _aborting = AbortOnDrop(self);
        self.turns.give();
        if self.is_draining() {
            let ended = pin!(self.live.wait_for(|live| *live == 0));
            let _ = future::select(ended, grace).await;
        }
        self.abort_all();
        self.live.wait_for(|live| *live == 0).await;
    }

    pub(crate) fn abort_all(&self) {
        // Taken out of the lock before aborting: an abort may drop a task's future on this
        // thread, and its guard takes the same lock.
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(PoisonError::into_inner));
        for task in tasks.values() {
            task.abort();
        }
    }

    /// The drain's token, once the drain has begun.
    async fn token(&self) -> Option<DrainToken> {
        self.token.wait_for(Option::is_some).await;
        self.token.read(Clone::clone)
    }
}

/// The places in flight one server's connections share, under its `server_max_inflight`. A
/// message takes one when its handler is to run and gives it back once its answer is known, as it
/// counts under its own connection's `max_inflight`. A connection reads nothing while every place
/// is taken, and a message it read as the last place went waits, unhandled, for one.
pub(crate) struct Places {
    held: AtomicUsize,
    limit: usize,
    /// Wakes the connections waiting for a place, when one frees with none left.
    freed: Event,
}

impl Places {
    fn new(limit: Option<usize>) -> Places {
        Places { held: AtomicUsize::new(0), limit: limit.unwrap_or(usize::MAX), freed: Event::new() }
    }

    fn is_full(&self) -> bool {
        self.held.load(Ordering::Acquire) >= self.limit
    }

    fn try_take(&self) -> bool {
        increment_below(&self.held, self.limit)
    }

    fn give_back(&self, places: usize) {
        if places == 0 {
            return;
        }
        let before = self.held.fetch_sub(places, Ordering::AcqRel);
        if before >= self.limit {
            self.freed.notify(usize::MAX);
        }
    }
}

/// Aborts a tracker's connections when dropped, so a `close` dropped in its grace still aborts.
struct AbortOnDrop<'a>(&'a Tracker);

impl Drop for AbortOnDrop<'_> {
    fn drop(&mut self) {
        self.0.abort_all();
    }
}

struct TaskGuard {
    tracker: Arc<Tracker>,
    key: u64,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.tracker.tasks.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.key);
        self.tracker.live.modify(|live| *live = live.saturating_sub(1));
    }
}

/// What a connection on one gateway needs from the server that accepted it.
#[derive(Clone)]
pub(crate) struct Accept {
    pub(crate) gateway: Arc<GatewayRuntime>,
    pub(crate) hub: Arc<Hub>,
    pub(crate) app: AppHandle,
    /// The app's runtime: every task a connection starts, the connection's own included, runs
    /// on it, and its `Timer` half keeps the connection's clocks.
    pub(crate) runtime: Arc<dyn Runtime>,
    pub(crate) tracker: Arc<Tracker>,
    /// The table's count of connections refused over `max_connections`.
    pub(crate) shed: ShedLog,
}

/// A server's answer to one upgrade request, from
/// [`GatewayTable::handshake`](crate::GatewayTable::handshake). Only a server of its own handles
/// it; an application never does.
pub enum Handshake {
    /// Write [`Switch::response`], the 101, then hand the upgraded stream to [`Switch::serve`].
    Switch(Switch),
    /// Write [`Refusal::into_response`]; the request is not upgraded.
    Refuse(Refusal),
}

/// An upgrade request the handshake refused: its status, a reason for the body, and the headers
/// the status calls for (`Allow` on a 405, `Sec-WebSocket-Version` on a 426, `WWW-Authenticate`
/// on a 401, `Retry-After` on a 429 or a 503 whose error carries a `RetryAfter` detail).
#[derive(Debug)]
pub struct Refusal {
    status: StatusCode,
    reason: String,
    headers: Vec<(HeaderName, HeaderValue)>,
    /// The request's version, on a refusal carrying `Connection: close`: hyper keeps the
    /// connection of an HTTP/1.0 request asking `keep-alive` that is answered as HTTP/1.1,
    /// writing `keep-alive` in place of the `close`.
    version: Option<Version>,
}

impl Refusal {
    pub(crate) fn new(status: StatusCode, reason: impl Into<String>) -> Refusal {
        Refusal { status, reason: reason.into(), headers: Vec::new(), version: None }
    }

    /// A 400 carrying `Connection: close`, after which the connection is not read again, so
    /// whatever of the request the server left unread is not taken for the next one.
    pub(crate) fn closing(reason: &'static str, version: Version) -> Refusal {
        let headers = vec![(CONNECTION, HeaderValue::from_static("close"))];
        Refusal { status: StatusCode::BAD_REQUEST, reason: reason.to_owned(), headers, version: Some(version) }
    }

    /// The refusal's status: 400, 403, 404, 405 or 426 for the handshake itself, 503 once the
    /// drain has begun, or the status a connect refusal under `refuse = handshake` answers with.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The reason, written as the response's `text/plain` body.
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// The response to write: the status, the reason as a `text/plain; charset=utf-8` body, and
    /// the refusal's headers. A refusal carrying `Connection: close` carries the request's
    /// version, and any other HTTP/1.1.
    pub fn into_response(self) -> http::Response<String> {
        let mut response = http::Response::new(self.reason);
        *response.status_mut() = self.status;
        if let Some(version) = self.version {
            *response.version_mut() = version;
        }
        response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
        for (name, value) in self.headers {
            response.headers_mut().insert(name, value);
        }
        response
    }
}

/// An upgrade request the handshake accepted, with what the connection needs once upgraded.
///
/// Under `refuse = handshake` the connection phase has run by the time a `Switch` exists: the
/// connect guards admitted the connection, it took a slot under `max_connections`, and
/// `OnConnect` ran. Dropped without [`serve`](Self::serve), as when writing the 101 fails, the
/// connection gets `on_disconnect` with `DisconnectReason::Lost` and then leaves the rooms, on a
/// task the table's drain and close reach. Under `refuse = close` nothing has run, and a dropped
/// `Switch` runs nothing.
pub struct Switch {
    accept: Accept,
    head: Arc<Parts>,
    peer: Option<SocketAddr>,
    protocol: Option<Arc<str>>,
    headers: Vec<(HeaderName, HeaderValue)>,
    /// What the connection phase decided, taken by `serve`.
    decided: Decided,
}

/// What the handshake's connection phase decided about a connection it switches.
enum Decided {
    /// `refuse = close`: the phase runs once the connection is upgraded.
    Later,
    /// Admitted with a slot, `OnConnect` having run.
    Admitted(Admitted),
}

impl Switch {
    /// The 101 to write: `Upgrade`, `Connection`, `Sec-WebSocket-Accept` and the subprotocol
    /// chosen, if any. No extension is negotiated.
    pub fn response(&self) -> http::Response<()> {
        let mut response = http::Response::new(());
        *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        response.headers_mut().extend(self.headers.iter().cloned());
        response
    }

    /// The connection driver: once `upgraded` yields the upgraded stream, runs the gateway on it
    /// until the connection ends, as a task on the app's runtime that the table's drain and close
    /// reach. The connection runs the connection phase unless the handshake ran it: the connect
    /// guards, then a slot under `max_connections` (closing with 1013, no hook having run, when
    /// none is free), then `OnConnect`. It then reads messages until it closes, or until a write the
    /// peer takes nothing of for `pong_timeout` ends it as `Lost`. Once the WebSocket
    /// has ended, served or refused after the 101, the driver closes the upgraded stream through
    /// its `poll_close`, which over TLS sends `close_notify`, and drops it when that close
    /// completes or at the shorter of what is left of the close handshake's `pong_timeout`, a whole
    /// `pong_timeout` for a connection that ended with no close handshake under way, and half a
    /// second. Then `on_disconnect` runs for a connection the connection phase admitted, and for
    /// no refused one, whether or not its `OnConnect` ran before the refusal.
    ///
    /// `upgraded` may resolve only once the 101 has been written, as hyper's upgrade does; a
    /// server holding the stream already passes `async move { Ok(io) }`. An `Err` ends the
    /// connection before it opens, logged at `debug`; a connection the handshake's connection
    /// phase admitted then gets `on_disconnect` with `DisconnectReason::Lost`.
    pub fn serve<Io, U>(mut self, upgraded: U)
    where
        U: Future<Output = Result<Io, BoxError>> + Send + 'static,
        Io: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let decided = std::mem::replace(&mut self.decided, Decided::Later);
        let accept = self.accept.clone();
        let tracker = Arc::clone(&accept.tracker);
        let runtime = Arc::clone(&accept.runtime);
        let (head, peer, protocol) = (Arc::clone(&self.head), self.peer, self.protocol.clone());
        tracker.spawn(&*runtime, run(accept, head, peer, protocol, upgraded, decided));
    }
}

impl Drop for Switch {
    fn drop(&mut self) {
        if let Decided::Admitted(admitted) = std::mem::replace(&mut self.decided, Decided::Later) {
            let accept = self.accept.clone();
            self.accept.tracker.spawn(&*self.accept.runtime, async move {
                admitted.end(&accept, DisconnectReason::Lost).await;
            });
        }
    }
}

/// Decides one upgrade request on `accept`'s gateway, its head already past the table's head
/// rules: the RFC 6455 handshake checks, the subprotocol negotiation, the `Origin` check, and the
/// connection phase before the 101 under `refuse = handshake`.
///
/// The connection phase runs as a task the table's drain and close reach, and the decision waits
/// for its answer. A server that drops the decision while `OnConnect` runs, as hyper drops a
/// request whose client has gone, leaves the phase to finish; the `Switch` nobody receives then
/// ends the connection it admitted through its `Drop`.
pub(crate) async fn handshake(accept: Accept, head: Parts, peer: Option<SocketAddr>, answers: HandshakeAnswers) -> Handshake {
    let checked = match check_handshake(&head, accept.gateway.settings()) {
        Ok(checked) => checked,
        Err(refusal) => return Handshake::Refuse(refusal),
    };
    let forwarded = answers.forwarded_host(&head.headers, peer);
    if let Err(refusal) = accept.gateway.origins.check(&head, forwarded.as_deref()) {
        return Handshake::Refuse(refusal);
    }
    if accept.tracker.is_draining() {
        return Handshake::Refuse(refusal(ConnectRefused::shutting_down(), &answers));
    }
    let head = Arc::new(head);
    let protocol: Option<Arc<str>> = checked.protocol.as_deref().map(Arc::from);
    match accept.gateway.settings().refuse {
        Refuse::Close => Handshake::Switch(Switch { accept, head, peer, protocol, headers: checked.headers, decided: Decided::Later }),
        Refuse::Handshake => {
            let (answer, answered) = oneshot::channel();
            let (tracker, runtime) = (Arc::clone(&accept.tracker), Arc::clone(&accept.runtime));
            let phase_answers = answers.clone();
            tracker.spawn(&*runtime, async move {
                let decided = connection_phase(accept, head, peer, protocol, checked.headers, &phase_answers).await;
                // An answer nobody receives is dropped here, or with the channel.
                let _ = answer.send(decided);
            });
            // Cancelled only when the table's close aborts the phase.
            answered.await.unwrap_or_else(|_| Handshake::Refuse(refusal(ConnectRefused::shutting_down(), &answers)))
        }
    }
}

/// The connection phase before the 101: a `Switch` carrying the admitted connection, or the
/// phase's refusal with the status and headers HTTP answers its error with, a connection the
/// guards admitted with no slot free among them as 503.
async fn connection_phase(
    accept: Accept,
    head: Arc<Parts>,
    peer: Option<SocketAddr>,
    protocol: Option<Arc<str>>,
    headers: Vec<(HeaderName, HeaderValue)>,
    answers: &HandshakeAnswers,
) -> Handshake {
    match connect(&accept, Arc::clone(&head), peer, protocol.clone()).await {
        Connected::Admitted(admitted) => {
            Handshake::Switch(Switch { accept, head, peer, protocol, headers, decided: Decided::Admitted(admitted) })
        }
        Connected::Full => Handshake::Refuse(refusal(ConnectRefused::over_capacity(), answers)),
        Connected::Refused(refused) => Handshake::Refuse(refusal(refused, answers)),
    }
}

/// `refused` as the handshake answers it: its status and headers, the server's challenge on a 401
/// whose error names none, and the server's `Retry-After` on a refusal for the server's own state.
fn refusal(refused: ConnectRefused, answers: &HandshakeAnswers) -> Refusal {
    let mut headers: Vec<(HeaderName, HeaderValue)> =
        refused.headers.iter().map(|(name, value)| (name.clone(), value.clone())).collect();
    if refused.status == StatusCode::UNAUTHORIZED && !refused.headers.contains_key(WWW_AUTHENTICATE) {
        headers.push((WWW_AUTHENTICATE, answers.challenge()));
    }
    if refused.shed && !refused.headers.contains_key(RETRY_AFTER) {
        headers.push((RETRY_AFTER, answers.retry_after()));
    }
    Refusal { status: refused.status, reason: refused.reason().to_owned(), headers, version: None }
}

/// The connection after its 101: the connection phase unless the handshake ran it, the read
/// loop, the transport's close, then `on_disconnect` for a connection the connection phase
/// admitted.
async fn run<Io, U>(
    accept: Accept,
    head: Arc<Parts>,
    peer: Option<SocketAddr>,
    protocol: Option<Arc<str>>,
    upgrade: U,
    decided: Decided,
) where
    U: Future<Output = Result<Io, BoxError>> + Send + 'static,
    Io: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = match upgrade.await {
        Ok(io) => io,
        Err(error) => {
            tracing::debug!(%error, peer = ?peer, "a WebSocket upgrade did not complete");
            if let Decided::Admitted(admitted) = decided {
                admitted.end(&accept, DisconnectReason::Lost).await;
            }
            return;
        }
    };
    let limits = &accept.gateway.limits;
    let config = WebSocketConfig::default()
        .max_message_size(Some(limits.max_message))
        .max_frame_size(Some(limits.frame_limit));
    let io = Stalling::new(io, limits.pong_timeout, Arc::clone(&accept.runtime));
    let mut ws = WebSocketStream::from_raw_socket(io, Role::Server, Some(config)).await;
    let admitted = match decided {
        Decided::Admitted(admitted) => admitted,
        Decided::Later => match connect(&accept, head, peer, protocol).await {
            Connected::Admitted(admitted) => admitted,
            Connected::Full => return refuse_refused(ws, &accept, &ConnectRefused::over_capacity()).await,
            Connected::Refused(refused) => return refuse_refused(ws, &accept, &refused).await,
        },
    };
    let (why, deadline) = serve(&mut ws, &admitted, &accept).await;
    shut(ws, deadline, &accept).await;
    admitted.end(&accept, why).await;
}

/// The upgraded I/O, failing with `TimedOut` a write or flush of which the transport takes no
/// byte for `pong_timeout`, the time a peer is given to answer a control frame.
///
/// Every frame the connection writes goes through here: the read loop's queued messages, its
/// Pings, Pongs and Close, and a refusal's Close. A peer that stops reading leaves the socket's
/// send buffer full and each write pending, and with no bound the read loop would wait in that
/// write for good, past `pong_timeout` and the drain, reading nothing. The wait restarts whenever
/// the transport takes a byte, so a slow reader whose reads free room within `pong_timeout` is not
/// cut off. The protocol layer reports the failure as an I/O error, which ends the connection as
/// `Lost`, or with its close's reason once a close handshake is under way. The transport's own
/// close is not bounded here: [`shut`] bounds it. Under `pong_timeout = Unbounded` writes are not
/// bounded either. The wait is a `sleep` on the app's clock, which ends at once on a runtime that
/// has shut down, so a write pending then fails at once.
struct Stalling<Io> {
    io: Io,
    after: Option<Duration>,
    runtime: Arc<dyn Runtime>,
    /// Armed at the first pending write since the peer last took a byte.
    stalled: Option<BoxFuture<'static, ()>>,
}

impl<Io> Stalling<Io> {
    fn new(io: Io, after: Option<Duration>, runtime: Arc<dyn Runtime>) -> Self {
        Stalling { io, after, runtime, stalled: None }
    }

    /// What a write answers once the inner I/O has: progress disarms the wait, and a pending
    /// write answers `TimedOut` once it has waited `after` with no progress.
    fn bound<T>(&mut self, inner: Poll<std::io::Result<T>>, cx: &mut Context<'_>) -> Poll<std::io::Result<T>> {
        if inner.is_ready() {
            self.stalled = None;
            return inner;
        }
        let Some(after) = self.after else { return Poll::Pending };
        let runtime = &self.runtime;
        let stalled = self.stalled.get_or_insert_with(|| runtime.sleep(after));
        if stalled.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        self.stalled = None;
        Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the WebSocket peer read nothing for `pong_timeout`")))
    }
}

impl<Io: AsyncRead + Unpin> AsyncRead for Stalling<Io> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<Io: AsyncWrite + Unpin> AsyncWrite for Stalling<Io> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let inner = Pin::new(&mut self.io).poll_write(cx, buf);
        self.bound(inner, cx)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let inner = Pin::new(&mut self.io).poll_flush(cx);
        self.bound(inner, cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_close(cx)
    }
}

async fn refuse_refused<Io>(mut ws: WebSocketStream<Io>, accept: &Accept, refused: &ConnectRefused)
where
    Io: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let deadline = refuse(&mut ws, accept, refused.close_code().get(), refused.reason()).await;
    shut(ws, deadline, accept).await;
}

/// The transport's close under the WebSocket, once the WebSocket has ended: `poll_close` on the
/// upgraded I/O, which a TLS stream answers by sending `close_notify` before it shuts the TCP
/// connection's write half, so the peer reads the end of the stream and not a truncation. Dropped
/// without it, the stream closes the socket with no `close_notify`.
///
/// It waits under `deadline`, what is left of the close handshake's wait for the peer's Close, and
/// for at most `pong_timeout` on a connection that ended without one, and in no case past
/// [`CLOSE_GRACE`], so a close that stays pending, the peer having stopped reading once the
/// WebSocket's own frames were written, never holds the socket under `pong_timeout = Unbounded`.
/// A peer that stops reading earlier stalls the read loop's write instead, which [`Stalling`] ends
/// once the transport has taken nothing for `pong_timeout`. A deadline already spent still gives
/// the close one poll, which writes `close_notify` wherever the socket has room.
async fn shut<Io>(mut ws: WebSocketStream<Io>, deadline: Option<BoxFuture<'static, ()>>, accept: &Accept)
where
    Io: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut deadline = deadline.or_else(|| accept.gateway.limits.pong_timeout.map(|after| accept.runtime.sleep(after)));
    let mut grace = Some(accept.runtime.sleep(CLOSE_GRACE));
    let io = ws.get_mut();
    let closed = poll_fn(|cx| {
        if let Poll::Ready(closed) = Pin::new(&mut *io).poll_close(cx) {
            return Poll::Ready(Some(closed));
        }
        if poll_sleep(&mut deadline, cx).is_ready() {
            return Poll::Ready(None);
        }
        poll_sleep(&mut grace, cx).map(|()| None)
    })
    .await;
    match closed {
        Some(Ok(())) => {}
        Some(Err(error)) => tracing::debug!(%error, "a WebSocket connection's transport failed to close"),
        None => tracing::debug!("a WebSocket connection's transport did not close before its deadline; it is dropped"),
    }
}

/// A connection's place under its gateway's `max_connections`.
struct Slot(Arc<GatewayRuntime>);

impl Slot {
    fn acquire(gateway: &Arc<GatewayRuntime>) -> Option<Slot> {
        let limit = gateway.limits.max_connections.unwrap_or(usize::MAX);
        increment_below(&gateway.live, limit).then(|| Slot(Arc::clone(gateway)))
    }
}

/// Adds one to `counter` when it is below `limit`, in one atomic step. Written as a
/// `compare_exchange_weak` loop because `fetch_update` is deprecated from Rust 1.99 and its
/// replacement, `try_update`, is not in the 1.88 floor.
fn increment_below(counter: &AtomicUsize, limit: usize) -> bool {
    let mut current = counter.load(Ordering::Acquire);
    while current < limit {
        match counter.compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
    false
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Checked {
    headers: Vec<(HeaderName, HeaderValue)>,
    protocol: Option<String>,
}

/// RFC 6455 §4.2.1's checks on the client's handshake, and the 101's headers: the accept key and
/// the first of the gateway's subprotocols the client offered. No extension is negotiated, so a
/// client offering `permessage-deflate` is answered without `Sec-WebSocket-Extensions`
/// (§9.1).
fn check_handshake(head: &Parts, settings: &GatewaySettings) -> Result<Checked, Refusal> {
    if head.method != Method::GET {
        return Err(Refusal {
            status: StatusCode::METHOD_NOT_ALLOWED,
            reason: "a WebSocket handshake is a GET".to_owned(),
            headers: vec![(http::header::ALLOW, HeaderValue::from_static("GET"))],
            version: None,
        });
    }
    if head.version < Version::HTTP_11 {
        return Err(Refusal::new(StatusCode::BAD_REQUEST, "a WebSocket handshake is HTTP/1.1"));
    }
    if !has_token(&head.headers, &CONNECTION, "upgrade") || !has_token(&head.headers, &UPGRADE, "websocket") {
        return Err(Refusal::new(StatusCode::BAD_REQUEST, "a WebSocket handshake carries `Connection: Upgrade` and `Upgrade: websocket`"));
    }
    if head.headers.get(SEC_WEBSOCKET_VERSION).map(HeaderValue::as_bytes) != Some(b"13".as_slice()) {
        return Err(Refusal {
            status: StatusCode::UPGRADE_REQUIRED,
            reason: "the WebSocket version is 13".to_owned(),
            headers: vec![(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"))],
            version: None,
        });
    }
    let Some(key) = head.headers.get(SEC_WEBSOCKET_KEY).filter(|key| !key.is_empty()) else {
        return Err(Refusal::new(StatusCode::BAD_REQUEST, "a WebSocket handshake carries `Sec-WebSocket-Key`"));
    };
    let offered: Vec<&str> = head
        .headers
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .collect();
    let protocol = settings.subprotocols.iter().find(|name| offered.iter().any(|offer| *offer == &***name)).map(|name| name.to_string());
    let mut headers = vec![
        (UPGRADE, HeaderValue::from_static("websocket")),
        (CONNECTION, HeaderValue::from_static("Upgrade")),
    ];
    match HeaderValue::from_str(&derive_accept_key(key.as_bytes())) {
        Ok(accept) => headers.push((SEC_WEBSOCKET_ACCEPT, accept)),
        Err(_) => return Err(Refusal::new(StatusCode::BAD_REQUEST, "`Sec-WebSocket-Key` is malformed")),
    }
    if let Some(value) = protocol.as_deref().and_then(|name| HeaderValue::from_str(name).ok()) {
        headers.push((SEC_WEBSOCKET_PROTOCOL, value));
    }
    Ok(Checked { headers, protocol })
}

/// Whether a comma-separated header `name` lists `token`, ignoring case.
fn has_token(headers: &HeaderMap, name: &HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|item| item.trim().eq_ignore_ascii_case(token))
}

/// A connection the connection phase admitted, with its slot under `max_connections` and a
/// hand-written gateway's instance.
struct Admitted {
    conn: Connection,
    instance: Option<Instance>,
    /// Freed as it drops, after the rooms are left.
    _slot: Slot,
}

impl Admitted {
    /// `on_disconnect` with `why`, then out of the rooms, then the slot freed: how an admitted
    /// connection ends, served or not, unless the table's close or its drop aborts its task first.
    async fn end(self, accept: &Accept, why: DisconnectReason) {
        disconnect(&self.conn, why, accept).await;
        drop(self);
    }
}

/// Out of the rooms, then the slot freed as the fields drop: after `end`, and for a connection
/// whose task was aborted before `end` ran, by the table's close or its drop.
impl Drop for Admitted {
    fn drop(&mut self) {
        self.conn.inner.hub.unregister(self.conn.id());
    }
}

enum Connected {
    Admitted(Admitted),
    /// The connect guards admitted the connection and no slot was free; no hook ran.
    Full,
    Refused(ConnectRefused),
}

/// The connection phase: one execution in the gateway's module with the connection's inputs
/// seeded, the session built in it before anything else runs, then `dispatch` of the connect
/// handler: its connect guards, then a slot under `max_connections`, then its `OnConnect`. The
/// slot is taken where the guards have admitted and no hook has run, as the handler's call
/// begins, so a guard's refusal holds no slot and a connection refused for capacity runs no
/// `OnConnect` and needs no `on_disconnect`. An error no error handler claims refuses the
/// connection by its kind.
async fn connect(accept: &Accept, head: Arc<Parts>, peer: Option<SocketAddr>, protocol: Option<Arc<str>>) -> Connected {
    let gateway = &accept.gateway;
    let connect = &gateway.connect;
    let mut opts = ExecOptions::new();
    // A `tracestate` with no `traceparent` is discarded (W3C Trace Context §4.2).
    if accept.app.trace_mode() == TraceMode::On
        && head.headers.contains_key(trace::TRACEPARENT)
        && let Some(ctx) = trace::extract(&head.headers)
    {
        opts = opts.trace(ctx);
    }
    let Ok(exec) = Execution::open(connect.module(), opts) else {
        return Connected::Refused(ConnectRefused::shutting_down());
    };
    let id = accept.hub.next_id();
    let info = ConnectionInfo { peer, path: Arc::clone(&gateway.path), id };
    let head = UpgradeHead { parts: head, subprotocol: protocol, app: accept.app.clone() };
    exec.seed(info.clone());
    exec.seed(head.clone());
    let built = {
        let resolver = exec.resolver();
        gateway.handler.session.build(&resolver).await
    };
    let value = match built {
        Ok(value) => value,
        Err(error) => {
            tracing::error!(%error, gateway = %gateway.path, "a connection's session could not be built; the connection is refused");
            return Connected::Refused(ConnectRefused::kind(ErrorKind::Internal, "internal error"));
        }
    };
    let session = SessionHandle { conn: id, value };
    exec.seed(session.clone());
    let outbound = Arc::new(Outbound::new(gateway.limits.max_outbound, gateway.settings().overflow));
    let conn = Connection {
        inner: Arc::new(ConnInner {
            id,
            info,
            head,
            session,
            outbound: Arc::clone(&outbound),
            hub: Arc::clone(&accept.hub),
            gateway: Arc::clone(gateway),
            app: accept.app.clone(),
            timer: Arc::clone(&accept.runtime) as Arc<dyn Timer>,
            runtime: Arc::clone(&accept.runtime),
            trace: OnceLock::new(),
        }),
    };
    accept.hub.register(id, Arc::clone(gateway), outbound);
    let handle = exec.handle();
    let cx = ConnectCx { inner: Arc::new(ConnectInner { exec: handle.clone(), conn: conn.clone() }) };
    let handler_name = format!("{}::connect", gateway.controller);
    let call_span = span::call(&accept.app, &exec, span::Kind::Server, <WsConnect as Transport>::KEY, "ws.connect", Some(&handler_name));
    if let Some(ctx) = exec.trace() {
        let _ = conn.inner.trace.set(ctx.clone());
    }
    call_span.record(span::URL_PATH, &*gateway.path);
    let admit = Arc::clone(&gateway.handler.admit);
    let held: Arc<Mutex<Option<Slot>>> = Arc::default();
    let full = Arc::new(AtomicBool::new(false));
    let call = {
        let (gateway, held, full) = (Arc::clone(gateway), Arc::clone(&held), Arc::clone(&full));
        move |cx: ConnectCx| -> BoxFuture<'static, Result<ConnectReply, BoxError>> {
            match Slot::acquire(&gateway) {
                Some(slot) => {
                    *held.lock().unwrap_or_else(PoisonError::into_inner) = Some(slot);
                    admit(cx)
                }
                None => {
                    full.store(true, Ordering::Release);
                    Box::pin(future::ready(Ok(ConnectReply::Refused(ConnectRefused::over_capacity()))))
                }
            }
        }
    };
    let outcome = ulo::dispatch(connect, &handle, &cx, call).instrument(call_span.clone()).await;
    let slot = held.lock().unwrap_or_else(PoisonError::into_inner).take();
    if full.load(Ordering::Acquire) {
        accept.hub.unregister(id);
        trace::record_failure(&call_span, ErrorKind::Unavailable);
        accept.shed.shed();
        return Connected::Full;
    }
    let reply = outcome.unwrap_or_else(|err| ConnectReply::Refused(ConnectRefused::of_error(err)));
    let refused = match reply {
        // An interceptor answering for the handler admits without the call that takes the slot,
        // so the slot is taken here, no hook having run.
        ConnectReply::Admitted => match slot.or_else(|| Slot::acquire(gateway)) {
            None => {
                accept.hub.unregister(id);
                trace::record_failure(&call_span, ErrorKind::Unavailable);
                accept.shed.shed();
                return Connected::Full;
            }
            Some(slot) => match &gateway.handler.messages {
                Messages::Envelope => return Connected::Admitted(Admitted { conn, instance: None, _slot: slot }),
                Messages::Raw { instance, .. } => match instance(handle).await {
                    Ok(instance) => return Connected::Admitted(Admitted { conn, instance: Some(instance), _slot: slot }),
                    Err(error) => {
                        tracing::error!(%error, gateway = %gateway.path, "a hand-written gateway could not be resolved for a connection");
                        ConnectRefused::kind(ErrorKind::Internal, "internal error")
                    }
                },
            },
        },
        ConnectReply::Refused(refused) => refused,
    };
    accept.hub.unregister(id);
    trace::record_refusal(&call_span, &refused);
    Connected::Refused(refused.redacted(&accept.app))
}

/// A Close frame with `code` and `reason`, then a wait for the client's, bounded by
/// `pong_timeout`, the time a peer is given to answer a control frame. Answers what is left of
/// that deadline for the transport's close: spent when it ended the wait, `None` when the Close
/// could not be written.
async fn refuse<Io>(ws: &mut WebSocketStream<Io>, accept: &Accept, code: u16, reason: &str) -> Option<BoxFuture<'static, ()>>
where
    Io: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if send_close(ws, code, reason).await.is_err() {
        return None;
    }
    let mut deadline = accept.gateway.limits.pong_timeout.map(|after| accept.runtime.sleep(after));
    let mut turn = 0usize;
    loop {
        if turn % TURNS_PER_YIELD == TURNS_PER_YIELD - 1 {
            yield_now().await;
        }
        // Each turn polls the other branch first, so neither is favoured: a client that keeps
        // sending cannot hold the wait past its deadline.
        let first = turn;
        turn = turn.wrapping_add(1);
        let next = poll_fn(|cx| {
            for branch in [first, first.wrapping_add(1)] {
                if branch % 2 == 0 {
                    if let Poll::Ready(next) = ws.poll_next_unpin(cx) {
                        return Poll::Ready(Some(next));
                    }
                } else if poll_sleep(&mut deadline, cx).is_ready() {
                    return Poll::Ready(None);
                }
            }
            Poll::Pending
        })
        .await;
        match next {
            None => return Some(spent()),
            Some(None | Some(Err(_))) => return deadline,
            Some(Some(Ok(Message::Close(_)))) => {
                let _ = ws.flush().await;
            }
            Some(Some(Ok(_))) => {}
        }
    }
}

async fn send_close<Io>(ws: &mut WebSocketStream<Io>, code: u16, reason: &str) -> Result<(), WsError>
where
    Io: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let frame = CloseFrame { code: WireCode::from(code), reason: truncated(reason.to_owned()).into() };
    ws.close(Some(frame)).await
}

/// `poll_sleep` for a `try_sleep`: ready with its answer, a refusal included.
fn poll_tick(tick: &mut Option<BoxFuture<'static, Result<(), Refused>>>, cx: &mut Context<'_>) -> Poll<Result<(), Refused>> {
    match tick {
        Some(tick) => tick.as_mut().poll(cx),
        None => Poll::Pending,
    }
}

/// Ready with the `Cut` that ended `expiry`; pending forever when there is none.
fn poll_expiry(expiry: &mut Option<Expiry<'_>>, cx: &mut Context<'_>) -> Poll<Cut> {
    match expiry {
        Some(expiry) => Pin::new(expiry).poll(cx),
        None => Poll::Pending,
    }
}

/// Ready when `sleep` has ended; pending forever when there is none.
fn poll_sleep(sleep: &mut Option<BoxFuture<'static, ()>>, cx: &mut Context<'_>) -> Poll<()> {
    match sleep {
        Some(sleep) => sleep.as_mut().poll(cx),
        None => Poll::Pending,
    }
}

/// Ready, and spent, once `listener` has been notified.
fn poll_listener<L: Future<Output = ()> + Unpin>(listener: &mut Option<L>, cx: &mut Context<'_>) -> Poll<()> {
    let Some(heard) = listener else { return Poll::Pending };
    if Pin::new(heard).poll(cx).is_pending() {
        return Poll::Pending;
    }
    *listener = None;
    Poll::Ready(())
}

/// One message in flight. It is entered by the read loop, ahead of its task, so a `cancel` or a
/// disconnect that arrives before the task has opened the execution is kept for it.
struct Call {
    id: Option<MessageId>,
    exec: Option<ExecutionRef>,
    /// Why the execution is cancelled as soon as it is attached.
    cancelled: Option<CancelReason>,
}

impl Call {
    fn cancel(&mut self, reason: CancelReason) {
        match &self.exec {
            Some(exec) => {
                exec.cancel_with(reason);
            }
            None => {
                self.cancelled.get_or_insert(reason);
            }
        }
    }
}

/// A connection's messages in flight, shared with their tasks.
struct Flight {
    /// The server's places, one held for each message counted in `handling`.
    places: Arc<Places>,
    /// Messages a handler is still answering, or a hand-written gateway's messages queued or in
    /// `on_message`: over `max_inflight`, the loop stops reading.
    handling: AtomicUsize,
    /// Messages not yet finished, a streamed answer still writing included: the drain waits for
    /// them.
    busy: AtomicUsize,
    /// Wakes the read loop, which registers before it reads the counts.
    progress: Event,
    calls: Mutex<HashMap<u64, Call>>,
    next: AtomicU64,
    /// The server's [`AnswerHold`].
    answer_hold: AnswerHold,
}

impl Flight {
    fn new(places: Arc<Places>, answer_hold: AnswerHold) -> Flight {
        Flight {
            places,
            answer_hold,
            handling: AtomicUsize::new(0),
            busy: AtomicUsize::new(0),
            progress: Event::new(),
            calls: Mutex::new(HashMap::new()),
            next: AtomicU64::new(0),
        }
    }

    /// Counts one message in, with a place of the server's; `false`, counting nothing, when every
    /// place is taken.
    #[must_use]
    fn begin(&self) -> bool {
        if !self.places.try_take() {
            return false;
        }
        self.handling.fetch_add(1, Ordering::AcqRel);
        self.busy.fetch_add(1, Ordering::AcqRel);
        true
    }

    fn handled(&self) {
        self.handling.fetch_sub(1, Ordering::AcqRel);
        self.places.give_back(1);
        self.progress.notify(1);
    }

    fn finished(&self) {
        self.busy.fetch_sub(1, Ordering::AcqRel);
        self.progress.notify(1);
    }

    fn handling(&self) -> usize {
        self.handling.load(Ordering::Acquire)
    }

    fn idle(&self) -> bool {
        self.busy.load(Ordering::Acquire) == 0
    }

    fn calls(&self) -> MutexGuard<'_, HashMap<u64, Call>> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn register(&self, id: Option<MessageId>) -> u64 {
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        self.calls().insert(key, Call { id, exec: None, cancelled: None });
        key
    }

    /// Hands `key`'s message its execution, cancelling it at once if a `cancel` or a disconnect
    /// came first.
    fn attach(&self, key: u64, exec: ExecutionRef) {
        if let Some(call) = self.calls().get_mut(&key) {
            if let Some(reason) = call.cancelled {
                exec.cancel_with(reason);
            }
            call.exec = Some(exec);
        }
    }

    /// The call is handed back so it drops outside the lock: its execution reference may be the
    /// last, and an extension's `Drop` then runs with it.
    fn unregister(&self, key: u64) -> Option<Call> {
        self.calls().remove(&key)
    }

    /// `ClientCancelled` on every message in flight with `id`.
    fn cancel(&self, id: &MessageId) {
        for call in self.calls().values_mut() {
            if call.id.as_ref() == Some(id) {
                call.cancel(CancelReason::ClientCancelled);
            }
        }
    }

    fn disconnected(&self) {
        for call in self.calls().values_mut() {
            call.cancel(CancelReason::Disconnected);
        }
    }
}

/// A hand-written gateway's messages still queued when its connection ends are never counted out
/// of `handling`; their places go back with the connection.
impl Drop for Flight {
    fn drop(&mut self) {
        self.places.give_back(*self.handling.get_mut());
    }
}

/// Takes one message out of the calls in flight and counts it down when its task ends, an
/// aborted task included.
struct Finished {
    flight: Arc<Flight>,
    key: u64,
}

impl Drop for Finished {
    fn drop(&mut self) {
        let call = self.flight.unregister(self.key);
        // Counted before the call drops: an extension whose `Drop` panics would skip the count,
        // and the drain waits for it.
        self.flight.finished();
        drop(call);
    }
}

/// Counts one message out of `handling` once: when its answer is queued, a streamed answer once its
/// stream is known, or when its task ends. Under `max_inflight = 1` a unary answer is queued
/// before the next message is read; a stream's items are not held to that order, since a
/// message holding its place until its stream ended would let a client with `max_inflight` open
/// streams stop being read, its `cancel` frames among what goes unread.
struct Handling(Option<Arc<Flight>>);

impl Handling {
    fn done(&mut self) {
        if let Some(flight) = self.0.take() {
            flight.handled();
        }
    }
}

impl Drop for Handling {
    fn drop(&mut self) {
        self.done();
    }
}

/// The read loop: data messages to their handlers or to `on_message`, control frames answered,
/// the outbound queue written, keep-alive, the drain, and the close handshake. Returns why the
/// connection ended, and what is left of the close handshake's deadline for the transport's close:
/// `None` when the connection ended with no close handshake under way.
///
/// tungstenite queues the Pong for a Ping and the reply to a Close, and writes them only when the
/// connection is next polled; the loop stops reading under `max_inflight` and in the drain, so it
/// flushes right after reading either rather than waiting for a later read to carry them out.
async fn serve<Io>(ws: &mut WebSocketStream<Io>, admitted: &Admitted, accept: &Accept) -> (DisconnectReason, Option<BoxFuture<'static, ()>>)
where
    Io: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let conn = &admitted.conn;
    let gateway = &accept.gateway;
    let limits = &gateway.limits;
    let outbound = Arc::clone(&conn.inner.outbound);
    let flight = Arc::new(Flight::new(Arc::clone(&accept.tracker.places), accept.tracker.answer_hold.clone()));
    let places = &accept.tracker.places;
    let mut tasks = TaskSet::new(Arc::clone(&accept.runtime) as Arc<dyn Spawn>);
    let inbox = match (&gateway.handler.messages, &admitted.instance) {
        (Messages::Raw { on_message, .. }, Some(instance)) => {
            Some(raw_inbox(&mut tasks, &accept.tracker.turns, conn.clone(), Arc::clone(instance), Arc::clone(on_message), Arc::clone(&flight)))
        }
        _ => None,
    };
    let mut draining = false;
    let mut closing: Option<DisconnectReason> = None;
    let mut close_deadline: Option<BoxFuture<'static, ()>> = None;
    // The ping ticker is timed with `try_sleep` and the wait for a Pong is an `Expiry`: on a
    // runtime that has shut down a sleep ends at once, and the loop would ping without pause, or
    // end the connection as `Lost` for a Pong it never waited for. A refusal of either closes the
    // connection with 1001 and the shutdown phrase, as `RuntimeShutDown`, except a refusal of
    // either once the Pong was due on the clock, which is a Pong missed.
    let clock: &dyn Timer = &*accept.runtime;
    let mut ping = limits.ping_interval.map(|every| accept.runtime.try_sleep(every));
    let mut pong: Option<Expiry<'_>> = None;
    let mut shut_down = false;
    // Each listener is registered before the state it watches is read, kept until it is heard,
    // and registered again on the next turn.
    let mut woken: Option<EventListener> = None;
    let mut progressed: Option<EventListener> = None;
    let mut phase_changed: Option<Changed> = None;
    let mut freed: Option<EventListener> = None;
    // A message read as the server's last place went, waiting for one.
    let mut waiting: Option<Frame> = None;
    let mut turn = 0usize;

    let why = loop {
        if turn % TURNS_PER_YIELD == TURNS_PER_YIELD - 1 {
            yield_now().await;
        }
        woken.get_or_insert_with(|| outbound.wake.listen());
        progressed.get_or_insert_with(|| flight.progress.listen());
        if !draining {
            phase_changed.get_or_insert_with(|| accept.tracker.phase.changed());
            draining = accept.tracker.is_draining();
        }
        let (queued, close) = outbound.take();
        if write(ws, queued).await.is_err() {
            break closing.unwrap_or(DisconnectReason::Lost);
        }
        let close = match close {
            Some((code, reason)) if closing.is_none() => {
                let why = if code == 1001 && draining { DisconnectReason::Drain } else { DisconnectReason::ServerClose { code } };
                Some((code, reason, why))
            }
            _ if shut_down && closing.is_none() => {
                Some((1001, ulo_transport::SHUTDOWN_MESSAGE.to_owned(), DisconnectReason::RuntimeShutDown))
            }
            _ if draining && closing.is_none() && flight.idle() => {
                Some((1001, ulo_transport::SHUTDOWN_MESSAGE.to_owned(), DisconnectReason::Drain))
            }
            _ => None,
        };
        if let Some((code, reason, why)) = close {
            // A message pushed between this turn's `take` and the decision to close, an answer
            // that ended the last message in flight for one, is written before the close.
            let late = outbound.shut_taking();
            if write(ws, late).await.is_err() || send_close(ws, code, &reason).await.is_err() {
                break why;
            }
            closing = Some(why);
            close_deadline = limits.pong_timeout.map(|after| accept.runtime.sleep(after));
        }
        if waiting.is_some() || places.is_full() {
            freed.get_or_insert_with(|| places.freed.listen());
        }
        if closing.is_none()
            && !places.is_full()
            && let Some(frame) = waiting.take()
        {
            waiting = received(frame, conn, &flight, &mut tasks, &accept.tracker.turns, inbox.as_ref());
        }
        let reading = closing.is_some()
            || (!draining && waiting.is_none() && !places.is_full() && flight.handling() < limits.max_inflight);
        let joining = !tasks.is_empty();
        // Each turn starts at the next branch, so a branch that is always ready cannot starve the
        // others. Every branch's future is dropped before its event is handled.
        let first = turn;
        turn = turn.wrapping_add(1);
        let event = {
            let mut joined = pin!(tasks.join_next());
            poll_fn(|cx| {
                for step in 0..BRANCHES {
                    let ready = match (first.wrapping_add(step)) % BRANCHES {
                        0 if reading => ws.poll_next_unpin(cx).map(Turn::Read),
                        1 => poll_listener(&mut woken, cx).map(|()| Turn::Woken),
                        2 => poll_listener(&mut progressed, cx).map(|()| Turn::Woken),
                        3 if !draining => poll_listener(&mut phase_changed, cx).map(|()| Turn::Woken),
                        4 if closing.is_none() => poll_tick(&mut ping, cx).map(|ticked| match ticked {
                            Ok(()) => Turn::Ping,
                            Err(refused) => Turn::Refused(refused),
                        }),
                        5 => poll_expiry(&mut pong, cx).map(|cut| match cut {
                            Cut::Expired => Turn::PongMissed,
                            Cut::Refused(refused) => Turn::Refused(refused),
                        }),
                        6 => poll_sleep(&mut close_deadline, cx).map(|()| Turn::CloseDeadline),
                        7 if joining => joined.as_mut().poll(cx).map(|_| Turn::Woken),
                        8 => poll_listener(&mut freed, cx).map(|()| Turn::Woken),
                        _ => Poll::Pending,
                    };
                    if ready.is_ready() {
                        return ready;
                    }
                }
                Poll::Pending
            })
            .await
        };
        if let Turn::Read(Some(Ok(Message::Text(_) | Message::Binary(_)))) = &event {
            accept.tracker.messages_read.add();
        }
        match event {
            Turn::Read(next) => match next {
                None => break closing.unwrap_or(DisconnectReason::Lost),
                Some(Ok(Message::Text(text))) if closing.is_none() => {
                    let frame = Frame::Text(text.as_str().to_owned());
                    waiting = received(frame, conn, &flight, &mut tasks, &accept.tracker.turns, inbox.as_ref());
                }
                Some(Ok(Message::Binary(bytes))) if closing.is_none() => {
                    waiting = received(Frame::Binary(bytes), conn, &flight, &mut tasks, &accept.tracker.turns, inbox.as_ref());
                }
                Some(Ok(Message::Ping(_))) => {
                    if ws.flush().await.is_err() {
                        break closing.unwrap_or(DisconnectReason::Lost);
                    }
                }
                Some(Ok(Message::Pong(_))) => pong = None,
                Some(Ok(Message::Close(frame))) => {
                    let _ = ws.flush().await;
                    if closing.is_none() {
                        outbound.shut();
                        let (code, reason) = match frame {
                            Some(frame) => (u16::from(frame.code), frame.reason.as_str().to_owned()),
                            None => (1005, String::new()),
                        };
                        closing = Some(DisconnectReason::ClientClose { code, reason });
                        close_deadline = limits.pong_timeout.map(|after| accept.runtime.sleep(after));
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    let (code, why) = read_failure(&error);
                    if let Some(code) = code {
                        outbound.shut();
                        let _ = send_close(ws, code, "").await;
                    }
                    break match closing {
                        Some(closing) if why == DisconnectReason::Lost => closing,
                        _ => why,
                    };
                }
            },
            Turn::Woken => {}
            Turn::Ping => {
                if ws.send(Message::Ping(Bytes::new())).await.is_err() {
                    break DisconnectReason::Lost;
                }
                ping = limits.ping_interval.map(|every| accept.runtime.try_sleep(every));
                if pong.is_none() {
                    pong = limits.pong_timeout.map(|after| Expiry::after(clock, after));
                }
            }
            Turn::Refused(_) if pong.as_ref().is_some_and(Expiry::passed) => break DisconnectReason::Lost,
            Turn::Refused(refused) => {
                ping = None;
                pong = None;
                shut_down = closing.is_none();
                tracing::debug!(%refused, "the runtime timing a WebSocket connection's keep-alive refused its next wait, having shut down");
            }
            Turn::PongMissed => break DisconnectReason::Lost,
            Turn::CloseDeadline => {
                close_deadline = Some(spent());
                break closing.clone().unwrap_or(DisconnectReason::Lost);
            }
        }
    };
    outbound.shut();
    flight.disconnected();
    drop(inbox);
    tasks.abort_all();
    tasks.join_all().await;
    (why, close_deadline)
}

/// A deadline that has passed.
fn spent() -> BoxFuture<'static, ()> {
    Box::pin(future::ready(()))
}

/// How many branches the read loop's wait polls.
const BRANCHES: usize = 9;

/// Turns of the read loop, and of the wait after a refusal, between the turns they give the
/// runtime's other tasks. tungstenite answers the next frame from what it has buffered, and
/// `async-io`'s sockets answer a read at once while the peer's bytes keep arriving, so a peer
/// flooding frames that need no answer, Pongs among them, would otherwise keep the loop's thread
/// from every other task, and the server's abort of the connection, which lands only when the
/// task yields, would never take effect.
const TURNS_PER_YIELD: usize = 32;

async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// What ended one turn of the read loop's wait.
enum Turn {
    Read(Option<Result<Message, WsError>>),
    /// A queued message or close, a message's progress, the drain, or a message task's end:
    /// the next turn reads the state again.
    Woken,
    Ping,
    /// The runtime refused the ping tick or the wait for a Pong, having shut down.
    Refused(Refused),
    PongMissed,
    CloseDeadline,
}

/// The close code to send, if any, and the reason, for a read error. A connection reset without
/// a Close frame is `Lost`, as an I/O error is; a protocol, UTF-8 or capacity error is
/// `ProtocolError` and closes with 1002, 1007 or 1009.
fn read_failure(error: &WsError) -> (Option<u16>, DisconnectReason) {
    match error {
        WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => (None, DisconnectReason::Lost),
        WsError::Protocol(_) => (Some(1002), DisconnectReason::ProtocolError),
        WsError::Utf8(_) => (Some(1007), DisconnectReason::ProtocolError),
        WsError::Capacity(_) => (Some(1009), DisconnectReason::ProtocolError),
        _ => (None, DisconnectReason::Lost),
    }
}

async fn write<Io>(ws: &mut WebSocketStream<Io>, queued: VecDeque<Message>) -> Result<(), WsError>
where
    Io: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if queued.is_empty() {
        return Ok(());
    }
    for message in queued {
        ws.feed(message).await?;
    }
    ws.flush().await
}

/// One data message: to a hand-written gateway's inbox, or through the envelope to its handler.
/// A frame of the kind the gateway's codec does not read closes the connection with 1003. A
/// message to be handled with every place of the server's taken is answered back, to wait for one;
/// a `cancel` and a frame refused before dispatch take no place.
fn received(
    frame: Frame,
    conn: &Connection,
    flight: &Arc<Flight>,
    tasks: &mut TaskSet,
    turns: &Turns,
    inbox: Option<&mpsc::UnboundedSender<Frame>>,
) -> Option<Frame> {
    if let Some(inbox) = inbox {
        if !flight.begin() {
            return Some(frame);
        }
        if inbox.unbounded_send(frame).is_err() {
            flight.handled();
            flight.finished();
        }
        return None;
    }
    let gateway = &conn.inner.gateway;
    let codec = gateway.settings().codec;
    let outbound = &conn.inner.outbound;
    if !codec.reads(&frame) {
        let reason = match codec {
            Codec::Json => "this gateway reads text frames",
            Codec::MsgPack => "this gateway reads binary frames",
        };
        outbound.request_close(1003, reason.to_owned());
        return None;
    }
    let head = match envelope::parse(codec, &gateway.event_field, &frame) {
        Ok(head) => head,
        Err(bad) => {
            let error = CallError::new(ErrorKind::BadRequest, bad.reason);
            let _ = outbound.push(envelope::error(codec, bad.id.as_ref(), &error), Sent::Answer);
            return None;
        }
    };
    if head.event == "cancel" {
        match &head.id {
            Some(id) => flight.cancel(id),
            None => {
                let error = CallError::new(ErrorKind::BadRequest, "a `cancel` names the message it cancels by its `id`");
                let _ = outbound.push(envelope::error(codec, None, &error), Sent::Answer);
            }
        }
        return None;
    }
    let event = gateway.events.get(&head.event).map(|event| (event.mounted.clone(), Arc::clone(&event.call)));
    if head.id.is_none() && event.as_ref().is_some_and(|(mounted, _)| streams(mounted)) {
        tracing::debug!(gateway = %gateway.path, event = %head.event, "a message without an `id` to a streaming handler was refused before its handler ran");
        let error = CallError::new(ErrorKind::BadRequest, stream_needs_id(&head.event));
        let _ = outbound.push(envelope::error(codec, None, &error), Sent::Answer);
        return None;
    }
    if !flight.begin() {
        return Some(frame);
    }
    // Entered here, in arrival order, so the frame read after this one finds it.
    let key = flight.register(head.id.clone());
    tasks.spawn(turns.track(message(conn.clone(), Arc::clone(flight), key, event, head)));
    None
}

/// Whether `handler` declares a streamed answer: `#[message]` sets the shape from the type the
/// handler returns, and a hand-written `HandlerSpec` sets it with `.shape(..)`.
fn streams(handler: &MountedHandler<Ws>) -> bool {
    matches!(handler.info().shape(), Shape::ServerStreaming | Shape::Bidi)
}

/// The refusal's message for a message without an `id` to `event`'s streaming handler.
fn stream_needs_id(event: &str) -> String {
    format!("`{event}` answers with a stream, and a streamed answer needs a message `id`")
}

/// A hand-written gateway's messages, handed to `on_message` one at a time in order. A panic in
/// `on_message` is logged and closes the connection with 1011 and `internal: internal error`.
fn raw_inbox(
    tasks: &mut TaskSet,
    turns: &Turns,
    conn: Connection,
    instance: Instance,
    on_message: crate::gateway::MessageFn,
    flight: Arc<Flight>,
) -> mpsc::UnboundedSender<Frame> {
    let (sender, mut receiver) = mpsc::unbounded::<Frame>();
    tasks.spawn(turns.track(async move {
        while let Some(frame) = receiver.next().await {
            let handled = AssertUnwindSafe(on_message(Arc::clone(&instance), conn.clone(), frame)).catch_unwind().await;
            if handled.is_err() {
                tracing::error!(gateway = %conn.inner.gateway.path, "a hand-written gateway's on_message panicked; the connection closes with 1011");
                let (code, reason) = by_kind(ErrorKind::Internal, "internal error");
                conn.inner.outbound.request_close(code.get(), reason);
            }
            flight.handled();
            flight.finished();
        }
    }));
    sender
}

/// One message's execution: opened in its handler's module with the connection's inputs seeded,
/// `dispatch` with the handler's call, or `recover(None, ..)` with `Unimplemented` for an event
/// nothing handles, then the answer written.
///
/// A message without an `id` is fire-and-forget: success writes no ack and a failure writes the
/// `error` envelope without an id. A handler that returns nothing answers a message with an id
/// `{"id","complete":true}`.
async fn message(conn: Connection, flight: Arc<Flight>, key: u64, event: Option<(MountedHandler<Ws>, HandlerFn)>, head: Head) {
    let _finished = Finished { flight: Arc::clone(&flight), key };
    let mut handling = Handling(Some(Arc::clone(&flight)));
    let gateway = Arc::clone(&conn.inner.gateway);
    let codec = gateway.settings().codec;
    let outbound = Arc::clone(&conn.inner.outbound);
    let Head { event: name, id, data } = head;
    let module: ModuleRef = match &event {
        Some((mounted, _)) => mounted.module().clone(),
        None => gateway.connect.module().clone(),
    };
    let Ok(exec) = Execution::open(&module, conn.exec_options()) else {
        let error = CallError::new(ErrorKind::Unavailable, ulo_transport::SHUTDOWN_MESSAGE);
        let _ = outbound.push(envelope::error(codec, id.as_ref(), &error), Sent::Answer);
        return;
    };
    conn.seed(&exec);
    let handle = exec.handle();
    flight.attach(key, handle.clone());
    let cx = WsCx { inner: Arc::new(CxInner { exec: handle.clone(), conn: conn.clone(), event: name.clone(), id: id.clone(), data }) };
    let handler_name = event.as_ref().map(|(mounted, _)| format!("{}::{}", gateway.controller, mounted.name()));
    let call_span = span::call(conn.app(), &exec, span::Kind::Server, <Ws as Transport>::KEY, &name, handler_name.as_deref());
    call_span.record(span::WS_EVENT, name.as_str());
    let outcome = match &event {
        Some((mounted, call)) => {
            let call = Arc::clone(call);
            let dispatching = ulo::dispatch(mounted, &handle, &cx, move |cx| call(cx)).instrument(call_span.clone());
            match until_drained(&handle, dispatching).await {
                Some(outcome) => outcome,
                // Abandoned at the drain's end: the connection closes 1001 once no message is
                // in flight, which is now.
                None => return,
            }
        }
        None => {
            let error = CallError::new(ErrorKind::Unimplemented, format!("no handler for event `{name}`"))
                .with_source(NoHandler { event: name.clone() });
            ulo::recover::<Ws>(None, &handle, &cx, Box::new(error)).instrument(call_span.clone()).await
        }
    };
    // `received` refuses a message without an `id` to a handler that declares a stream; a stream
    // from a handler declaring none, a hand-written one or an interceptor's, is refused here
    // unwritten.
    let outcome = match outcome {
        Ok(Reply::Many(_)) if id.is_none() => {
            tracing::warn!(
                gateway = %gateway.path,
                event = %name,
                "a message without an `id` was answered with a stream its handler's shape does not declare; the stream is \
                 dropped unwritten and the message refused"
            );
            Err(BoxError::from(CallError::new(ErrorKind::BadRequest, stream_needs_id(&name))))
        }
        outcome => outcome,
    };
    // Counted out once its answer is queued, so under a bound of one the read loop, which takes
    // the next message as this one leaves the count, cannot queue that message's answer first. A
    // streamed answer is counted out as its stream arrives: its items are written as the client
    // takes them, which the bound does not wait for.
    // A unary answer, or no answer for a message without an id, commits as it is queued: queueing
    // is its final write (core DESIGN §9.5 step 4). A streamed answer commits at its last frame,
    // in `pump`.
    if !matches!(outcome, Ok(Reply::Many(_))) {
        handle.commit();
    }
    flight.answer_hold.before_queueing(&name).await;
    match outcome {
        Err(err) => {
            let error = crate::gateway::call_error(err);
            trace::record_failure(&call_span, error.kind());
            let _ = outbound.push(envelope::error(codec, id.as_ref(), &error.__into_sent(&conn.inner.app)), Sent::Answer);
        }
        Ok(Reply::None) => {
            if id.is_some() {
                let _ = outbound.push(envelope::complete(codec, id.as_ref()), Sent::Answer);
            }
        }
        Ok(Reply::One(frame)) => {
            if id.is_some() {
                let message = match envelope::data(codec, id.as_ref(), &frame) {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::error!(%error, event = %name, "a handler's reply frame does not match its gateway's codec");
                        trace::record_failure(&call_span, ErrorKind::Internal);
                        envelope::error(codec, id.as_ref(), &CallError::new(ErrorKind::Internal, "internal error"))
                    }
                };
                let _ = outbound.push(message, Sent::Answer);
            } else if let Err(error) = envelope::check_data(codec, &frame) {
                tracing::error!(
                    %error,
                    event = %name,
                    "a handler's reply frame does not match its gateway's codec; the message has no `id`, so it is dropped"
                );
                trace::record_failure(&call_span, ErrorKind::Internal);
            }
        }
        Ok(Reply::Many(stream)) => {
            handling.done();
            // Tracked here, where it is written as the reply: a stream an interceptor discarded
            // never reaches this arm and reports nothing.
            let stream = Tracked::new(stream, handle.clone());
            let handler = event.as_ref().map(|(mounted, _)| mounted);
            pump(stream, handler, &handle, &cx, id.as_ref(), &outbound, codec).instrument(call_span).await;
        }
    }
    handling.done();
}

/// `fut` until the drain's end cancels the execution with `CancelReason::Drain` while it runs:
/// then `None`, `fut` dropped at its current await so a handler's future reads `Drain` from its
/// execution. `fut` is polled first, so a handler that observes the cancellation and answers in
/// the poll it wakes in is answered as it chose. A cancellation for another reason is left to
/// `fut`.
async fn until_drained<F: Future>(exec: &ExecutionRef, fut: F) -> Option<F::Output> {
    let mut fut = pin!(fut);
    let mut cancelled = pin!(exec.cancelled());
    let mut watching = true;
    poll_fn(|cx| {
        if let Poll::Ready(out) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(out));
        }
        if watching && cancelled.as_mut().poll(cx).is_ready() {
            if exec.cancel_reason() == Some(CancelReason::Drain) {
                return Poll::Ready(None);
            }
            watching = false;
        }
        Poll::Pending
    })
    .await
}

/// A streamed answer, each item written `{"id","data"}` as the client takes them, ended with
/// `{"id","complete":true}`. An `Err` item runs `dispatch_late` and is written as the `error`
/// envelope, which ends the stream; an error handler's `EndStream` ends it with `complete`. A
/// `cancel` for the message, the connection ending, or any other cancellation of the message's
/// execution cuts it off. The stream is polled before the cancellation, so an item ready in the
/// poll the cancellation wakes is written; once the cancellation has been observed the pump takes
/// no further item, which ends a stream whose items are always ready at its next wait.
async fn pump(
    mut stream: Tracked<BoxStream<'static, Result<Frame, BoxError>>>,
    handler: Option<&MountedHandler<Ws>>,
    exec: &ExecutionRef,
    cx: &WsCx,
    id: Option<&MessageId>,
    outbound: &Outbound,
    codec: Codec,
) {
    loop {
        if exec.is_cancelled() {
            return;
        }
        let next = match future::select(stream.next(), pin!(exec.cancelled())).await {
            Either::Left((item, _)) => item,
            Either::Right(_) => return,
        };
        let last = match next {
            Some(Ok(frame)) => match envelope::data(codec, id, &frame) {
                Ok(message) => {
                    if outbound.push_wait(message, Sent::Droppable).await.is_err() {
                        return;
                    }
                    continue;
                }
                Err(error) => {
                    tracing::error!(%error, "a streamed reply frame does not match its gateway's codec");
                    trace::record_failure(&Span::current(), ErrorKind::Internal);
                    envelope::error(codec, id, &CallError::new(ErrorKind::Internal, "internal error"))
                }
            },
            Some(Err(err)) => late(err, handler, exec, cx, id, codec).await,
            None => envelope::complete(codec, id),
        };
        exec.commit();
        let _ = outbound.push_wait(last, Sent::Answer).await;
        return;
    }
}

async fn late(
    err: BoxError,
    handler: Option<&MountedHandler<Ws>>,
    exec: &ExecutionRef,
    cx: &WsCx,
    id: Option<&MessageId>,
    codec: Codec,
) -> Message {
    // `pump` runs instrumented with the message's span, so the current span is the message's.
    let call_span = Span::current();
    let original = crate::gateway::call_error(err);
    let Some(handler) = handler else {
        trace::record_failure(&call_span, original.kind());
        return envelope::error(codec, id, &original.__into_sent(cx.app()));
    };
    let summary = original.summary();
    match ulo::dispatch_late(handler, exec, cx, Box::new(original)).await {
        LateOutcome::Render(reshaped) => {
            let reshaped = crate::gateway::call_error(reshaped);
            trace::record_failure(&call_span, reshaped.kind());
            envelope::error(codec, id, &reshaped.__into_sent(cx.app()))
        }
        LateOutcome::End => envelope::complete(codec, id),
        _ => {
            tracing::warn!(
                "an error handler answered `Ok` to a streamed item's error; the stream ends with the original error, \
                 since a late answer cannot replace it"
            );
            trace::record_failure(&call_span, summary.kind());
            envelope::error(codec, id, &summary.__into_sent(cx.app()))
        }
    }
}

/// `on_disconnect` for a connection that connected, as a terminal execution without guards: a
/// plain execution while the app serves, one opened with the drain's token once it drains. Its
/// failures and panics are logged.
async fn disconnect(conn: &Connection, why: DisconnectReason, accept: &Accept) {
    let gateway = &accept.gateway;
    let Some(hook) = gateway.handler.disconnect.clone() else { return };
    let module = gateway.connect.module();
    let exec = match Execution::open(module, conn.exec_options()) {
        Ok(exec) => exec,
        Err(_) => {
            let Some(token) = accept.tracker.token().await else { return };
            match Execution::open_terminal(&token, module, conn.exec_options()) {
                Ok(exec) => exec,
                Err(_) => {
                    tracing::debug!(gateway = %gateway.path, "on_disconnect skipped: the drain had ended");
                    return;
                }
            }
        }
    };
    conn.seed(&exec);
    match AssertUnwindSafe(hook(exec.handle(), conn.clone(), why)).catch_unwind().await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, gateway = %gateway.path, "on_disconnect failed"),
        Err(_) => tracing::error!(gateway = %gateway.path, "on_disconnect panicked"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(queue: VecDeque<Message>) -> Vec<String> {
        queue
            .into_iter()
            .map(|message| match message {
                Message::Text(text) => text.as_str().to_owned(),
                other => panic!("expected a text message, got {other:?}"),
            })
            .collect()
    }

    /// The messages a task pushed after the read loop last took the queue are handed back when the
    /// loop decides to close, in order, and nothing pushed afterwards is accepted. `shut` would
    /// have discarded them: an answer to the last message in flight, lost to the 1001 that its own
    /// completion triggers.
    #[test]
    fn shutting_to_close_returns_what_was_queued_and_refuses_what_follows() {
        let outbound = Outbound::new(None, Overflow::Close);
        assert!(outbound.push(Message::text("first"), Sent::Answer).is_ok());
        assert!(outbound.push(Message::text("second"), Sent::Droppable).is_ok());

        assert_eq!(texts(outbound.shut_taking()), ["first", "second"]);
        assert!(outbound.push(Message::text("after"), Sent::Droppable).is_err(), "a push after the close decision was accepted");
        assert!(outbound.shut_taking().is_empty(), "nothing queued after the shut");
    }

    /// What `drop_oldest` left queued, in order.
    fn queued(outbound: &Outbound) -> Vec<String> {
        texts(outbound.take().0)
    }

    /// A full queue under `drop_oldest` drops the oldest droppable message, past any answer queued
    /// ahead of it, and the answer keeps its place.
    #[test]
    fn drop_oldest_drops_the_oldest_droppable_message_and_keeps_an_answer() {
        let outbound = Outbound::new(Some(3), Overflow::DropOldest);
        for (text, sent) in [("answer", Sent::Answer), ("item 1", Sent::Droppable), ("item 2", Sent::Droppable)] {
            assert!(outbound.push(Message::text(text), sent).is_ok());
        }
        assert!(outbound.push(Message::text("broadcast"), Sent::Droppable).is_ok());
        assert_eq!(queued(&outbound), ["answer", "item 2", "broadcast"]);
    }

    /// A stream's last frame is an answer: it waits for room, and once queued an overflow drops
    /// what is around it and never it.
    #[test]
    fn drop_oldest_never_drops_a_stream_s_last_frame() {
        let outbound = Outbound::new(Some(2), Overflow::DropOldest);
        assert!(outbound.push(Message::text("item"), Sent::Droppable).is_ok());
        let pushed = outbound.push_wait(Message::text("complete"), Sent::Answer).now_or_never();
        assert!(matches!(pushed, Some(Ok(()))), "the last frame waited with room in the queue");
        assert!(outbound.push(Message::text("broadcast 1"), Sent::Droppable).is_ok());
        assert!(outbound.push(Message::text("broadcast 2"), Sent::Droppable).is_ok());
        assert_eq!(queued(&outbound), ["complete", "broadcast 2"]);
    }

    /// With only answers queued, a droppable message finding the queue full is the one dropped,
    /// and an answer still queues, past the limit.
    #[test]
    fn drop_oldest_with_only_answers_queued_drops_the_newcomer_or_queues_an_answer_past_the_limit() {
        let outbound = Outbound::new(Some(2), Overflow::DropOldest);
        for text in ["answer 1", "error 2"] {
            assert!(outbound.push(Message::text(text), Sent::Answer).is_ok());
        }
        assert!(outbound.push(Message::text("broadcast"), Sent::Droppable).is_ok(), "a dropped broadcast closes nothing");
        assert!(outbound.push(Message::text("complete 3"), Sent::Answer).is_ok());
        assert_eq!(queued(&outbound), ["answer 1", "error 2", "complete 3"]);
    }
}
