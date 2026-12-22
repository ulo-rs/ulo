//! The graphql-transport-ws gateway.

use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::{self, Either};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use ulo::{
    Bound, CancelReason, Construct, ConstructError, Controller, Cut, Dep, Dependencies, Execution, ExecutionRef, Expiry,
    FromContainer, Handlers, Mount, Resolver, scope::Auto,
};
use ulo_graphql::{BoxStream, Engine, GqlError, GqlRequest, GqlResponse, Outcome};
use ulo_transport::{ErrorKind, Tracked};
use ulo_ws::{
    CloseCode, ConnectRefused, Connection, DisconnectReason, Frame, Gateway, GatewayConfig, GatewaySettings, SessionFactory,
};

/// The subprotocol the handshake must have echoed.
const PROTOCOL: &str = "graphql-transport-ws";

/// `connection_init_timeout` at `Bound::Default`: the reference server's
/// `connectionInitWaitTimeout`.
const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(3);

/// A close reason is at most 123 bytes of UTF-8 (RFC 6455 §5.5.1).
const MAX_REASON: usize = 123;

/// The close codes graphql-ws's PROTOCOL.md assigns, in the range RFC 6455 leaves to
/// applications.
const SUBPROTOCOL_NOT_ACCEPTABLE: CloseCode = protocol_code(4406);
const INIT_TIMEOUT: CloseCode = protocol_code(4408);
const INVALID_MESSAGE: CloseCode = protocol_code(4400);
const TOO_MANY_INITS: CloseCode = protocol_code(4429);
const UNAUTHORIZED: CloseCode = protocol_code(4401);
const SUBSCRIBER_EXISTS: CloseCode = protocol_code(4409);

/// `code` as a `CloseCode`, checked when the constant is evaluated.
const fn protocol_code(code: u16) -> CloseCode {
    match CloseCode::new(code) {
        Ok(code) => code,
        Err(_) => panic!("graphql-transport-ws's close codes are in 4000 to 4999"),
    }
}

/// The close reasons graphql-ws's PROTOCOL.md and its reference server write beside each code.
const REASON_SUBPROTOCOL: &str = "Subprotocol not acceptable";
const REASON_INIT_TIMEOUT: &str = "Connection initialisation timeout";
const REASON_INVALID_MESSAGE: &str = "Invalid message received";
const REASON_TOO_MANY_INITS: &str = "Too many initialisation requests";
const REASON_UNAUTHORIZED: &str = "Unauthorized";

/// The message of the `Internal` close of a connection whose session holds no `ConnectionInit`,
/// refused in `on_connect` and closed in `on_message` with one reason.
const NO_SESSION: &str = "the connection has no graphql-transport-ws session";

/// The gateway, serving the engine bound as `dyn Engine` (or `dyn Engine @ Q`): a controller listed
/// in a module's `controllers` beside an import of `WsModule`, mounted at the subscription path
/// with `ModuleDef::controller::<GraphqlWs>().at(path)`. Its settings: `event = "type"`,
/// `subprotocols = ["graphql-transport-ws"]`.
///
/// `GraphqlModule` mounts it at `GraphqlConfig::subscriptions(path)`, which is the usual way to
/// serve it. The engine binding has to be visible from the module that mounts it: under
/// `GraphqlModule`, the module `GraphqlConfig::engine_from` names, which `GraphqlModule` imports.
///
/// A connection whose handshake echoed no `graphql-transport-ws` is refused with 4406, and one
/// whose `connection_init` does not arrive within `connection_init_timeout` (3 seconds unset)
/// closes with 4408, or with 1001 and the shutdown phrase when the app's timer refuses that wait,
/// having shut down. Each `subscribe` runs in its own execution, opened on the connection with its
/// inputs seeded, in which the engine builds the schema's context; a query or mutation sent as a
/// `subscribe` answers one `next`, and one the engine answers before executing, a request error
/// or a context that cannot be built, answers `error`. A binary frame,
/// like any message that does not parse, closes the connection with 4400.
///
/// Once the app drains, the connection reads no further message: each running operation ends with
/// `complete`, and the connection closes with 1001 and the shutdown phrase. A `subscribe` read
/// before the drain and handled after it began answers `error` with that phrase and opens no
/// execution.
///
/// The connect guards are graphql-transport-ws's only authorization point: they run once per
/// connection, and no `Ws` guard, interceptor or error handler runs per `subscribe`, the gateway
/// being hand-written with no message handler for them to wrap. The operations of a subscription
/// run past a connect guard, so a resolver that needs authorization decides it for itself.
pub struct GraphqlWs<Q = ()> {
    pub(crate) _engine: PhantomData<fn() -> Q>,
    engine: Dep<dyn Engine, Q>,
    /// `None` under `Bound::Unbounded`.
    init_timeout: Option<Duration>,
}

/// The `connection_init` payload, kept in the connection's session for the context an engine
/// builds per execution: `Session<ConnectionInit>`.
///
/// It also holds the connection's protocol state, which the gateway reads; a clone shares it.
/// `Debug` prints the payload's keys and no value, since a client sends its token in it.
#[derive(Clone, Default)]
pub struct ConnectionInit {
    pub(crate) payload: OnceLock<Map<String, Value>>,
    pub(crate) state: Arc<ConnState>,
}

/// The payload's keys only: a client sends its token in `connection_init`, and `{:?}` of the
/// session lands in logs.
impl fmt::Debug for ConnectionInit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys: Option<Vec<&str>> = self.payload.get().map(|payload| payload.keys().map(String::as_str).collect());
        f.debug_struct("ConnectionInit").field("payload_keys", &keys).finish_non_exhaustive()
    }
}

impl ConnectionInit {
    /// The payload the client sent, `None` before `connection_init` arrives or when it sent none.
    /// Set once, from the first `connection_init`; a second closes the connection with 4429.
    pub fn payload(&self) -> Option<&Map<String, Value>> {
        self.payload.get()
    }
}

/// How long a connection has to send `connection_init`, which a [`GraphqlWs`] reads from its
/// module when it is built. `ulo-graphql-http`'s `GraphqlModule` binds it from
/// `GraphqlConfig::connection_init_timeout`; a module that mounts the gateway itself binds it with
/// `m.try_value(InitTimeout::new(..))` to set the timeout, a refused bound reported when the
/// application wires. Read optionally: a gateway mounted without it takes the 3-second default,
/// and `Bound::Unbounded` waits for ever.
///
/// ```
/// use std::time::Duration;
/// use ulo::Bound;
/// use ulo_graphql_ws::InitTimeout;
///
/// assert_eq!(InitTimeout::new(Bound::After(Duration::from_secs(5))).map(InitTimeout::bound), Ok(Bound::After(Duration::from_secs(5))));
/// assert!(InitTimeout::new(Bound::After(Duration::ZERO)).is_err());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitTimeout(Bound);

impl InitTimeout {
    /// The timeout `timeout`. Refused: `Bound::After(Duration::ZERO)`, which would close every
    /// connection before its `connection_init` could arrive.
    pub const fn new(timeout: Bound) -> Result<InitTimeout, InitTimeoutError> {
        match timeout {
            Bound::After(after) if after.is_zero() => Err(InitTimeoutError { _private: () }),
            _ => Ok(InitTimeout(timeout)),
        }
    }

    /// The bound given to [`new`](Self::new).
    pub const fn bound(self) -> Bound {
        self.0
    }
}

/// Why [`InitTimeout::new`] refused its bound: it was `Bound::After(Duration::ZERO)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitTimeoutError {
    _private: (),
}

const _: () = assert!(size_of::<InitTimeoutError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for InitTimeoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "`InitTimeout::new(Bound::After(Duration::ZERO))` would close every connection before its `connection_init` could arrive; \
             write `Bound::Unbounded` to turn the timeout off",
        )
    }
}

impl std::error::Error for InitTimeoutError {}

/// One connection's protocol state. The lock is never held across an await.
#[derive(Default)]
pub(crate) struct ConnState {
    inner: Mutex<Operations>,
}

#[derive(Default)]
struct Operations {
    acknowledged: bool,
    running: HashMap<String, Running>,
    /// Tells a finished operation from a later one the client started under the same `id`.
    next: u64,
}

struct Running {
    seq: u64,
    exec: ExecutionRef,
}

impl ConnState {
    fn lock(&self) -> MutexGuard<'_, Operations> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_acknowledged(&self) -> bool {
        self.lock().acknowledged
    }

    /// Forgets the operation `id` once its stream has ended, unless a `complete`, a disconnect or a
    /// new `subscribe` under the same `id` replaced it first.
    fn finish(&self, id: &str, seq: u64) {
        let mut ops = self.lock();
        if ops.running.get(id).is_some_and(|running| running.seq == seq) {
            ops.running.remove(id);
        }
    }
}

impl fmt::Debug for ConnState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnState").finish_non_exhaustive()
    }
}

/// What a client sends (graphql-ws PROTOCOL.md). Anything else, an unknown `type` included, does
/// not deserialize and closes the connection with 4400.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMessage {
    ConnectionInit {
        #[serde(default)]
        payload: Option<Map<String, Value>>,
    },
    Ping {
        #[serde(default)]
        payload: Option<Map<String, Value>>,
    },
    /// Accepted and ignored, its payload unread.
    Pong {},
    Subscribe {
        id: String,
        payload: GqlRequest,
    },
    Complete {
        id: String,
    },
}

/// What the gateway sends.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerMessage<'a> {
    ConnectionAck,
    Pong {
        #[serde(skip_serializing_if = "Option::is_none")]
        payload: Option<&'a Map<String, Value>>,
    },
    Next {
        id: &'a str,
        payload: &'a GqlResponse,
    },
    Error {
        id: &'a str,
        payload: &'a [GqlError],
    },
    Complete {
        id: &'a str,
    },
}

impl<Q: Send + Sync + 'static> Construct for GraphqlWs<Q> {
    type Scope = Auto;

    fn dependencies(d: &mut Dependencies) {
        d.mark::<Self>();
        d.field::<Dep<dyn Engine, Q>>("engine").field::<Option<Dep<InitTimeout>>>("init_timeout");
    }

    async fn construct(r: &Resolver<'_>) -> Result<Self, ConstructError> {
        let engine = r.dep_qualified::<dyn Engine, Q>().await?;
        let configured = <Option<Dep<InitTimeout>> as FromContainer>::from_container(r).await?;
        let init_timeout = match configured.map_or(Bound::Default, |timeout| timeout.bound()) {
            Bound::Default => Some(DEFAULT_INIT_TIMEOUT),
            Bound::After(after) => Some(after),
            Bound::Unbounded => None,
        };
        Ok(GraphqlWs { _engine: PhantomData, engine, init_timeout })
    }
}

impl<Q: Send + Sync + 'static> GatewayConfig for GraphqlWs<Q> {
    /// At `/`, which the controller's `.at(path)` prefix puts at the subscription path.
    fn settings() -> GatewaySettings {
        GatewaySettings::at("/").event("type").subprotocols([PROTOCOL])
    }

    fn session() -> SessionFactory {
        SessionFactory::default_of::<ConnectionInit>()
    }

    fn mount_gateway(m: &mut Mount<'_>) {
        <Self as Gateway>::mount(m);
    }
}

impl<Q: Send + Sync + 'static> Gateway for GraphqlWs<Q> {
    async fn on_connect(&self, conn: &Connection) -> Result<(), ConnectRefused> {
        if conn.head().subprotocol() != Some(PROTOCOL) {
            return Err(refusal(SUBPROTOCOL_NOT_ACCEPTABLE, REASON_SUBPROTOCOL));
        }
        if let Some(after) = self.init_timeout {
            let Some(session) = conn.session().get::<ConnectionInit>() else {
                return Err(ConnectRefused::kind(ErrorKind::Internal, NO_SESSION));
            };
            let state = Arc::clone(&session.state);
            let timer = Arc::clone(conn.timer());
            let watched = conn.clone();
            // Detached, on the app's runtime: it ends with the timeout, closing the connection
            // unless it was acknowledged first. A timer that refuses the wait, having shut down,
            // before the timeout passed, closes with the shutdown's 1001 rather than 4408.
            drop(conn.runtime().spawn(Box::pin(async move {
                let waited = Expiry::after(&*timer, after).await;
                if state.is_acknowledged() {
                    return;
                }
                match waited {
                    Cut::Expired => close(&watched, &state, INIT_TIMEOUT, REASON_INIT_TIMEOUT).await,
                    Cut::Refused(refused) => {
                        tracing::debug!(%refused, "the timer bounding a graphql-transport-ws `connection_init` refused the wait, having shut down");
                        close(&watched, &state, CloseCode::GOING_AWAY, ulo_transport::SHUTDOWN_MESSAGE).await;
                    }
                }
            })));
        }
        Ok(())
    }

    async fn on_message(&self, conn: &Connection, frame: Frame) {
        let Some(session) = conn.session().get::<ConnectionInit>() else {
            let internal = ConnectRefused::kind(ErrorKind::Internal, NO_SESSION);
            close_frame(conn, internal.close_code(), internal.reason()).await;
            return;
        };
        let message = match &frame {
            Frame::Text(text) => serde_json::from_str::<ClientMessage>(text).ok(),
            Frame::Binary(_) => None,
        };
        let Some(message) = message else {
            close(conn, &session.state, INVALID_MESSAGE, REASON_INVALID_MESSAGE).await;
            return;
        };
        match message {
            ClientMessage::ConnectionInit { payload } => {
                let first = {
                    let mut ops = session.state.lock();
                    let first = !ops.acknowledged;
                    if first {
                        // Set under the lock, so a `subscribe` admitted after the ack always finds
                        // the payload its context may read.
                        if let Some(payload) = payload {
                            let _ = session.payload.set(payload);
                        }
                        ops.acknowledged = true;
                    }
                    first
                };
                if first {
                    send(conn, &ServerMessage::ConnectionAck).await;
                } else {
                    close(conn, &session.state, TOO_MANY_INITS, REASON_TOO_MANY_INITS).await;
                }
            }
            ClientMessage::Ping { payload } => {
                send(conn, &ServerMessage::Pong { payload: payload.as_ref() }).await;
            }
            ClientMessage::Pong {} => {}
            ClientMessage::Subscribe { id, payload } => self.subscribe(conn, &session, id, payload).await,
            ClientMessage::Complete { id } => {
                let running = session.state.lock().running.remove(&id);
                if let Some(running) = running {
                    running.exec.cancel_with(CancelReason::ClientCancelled);
                }
            }
        }
    }

    async fn on_disconnect(&self, conn: &Connection, why: DisconnectReason) {
        let _ = why;
        let Some(session) = conn.session().get::<ConnectionInit>() else { return };
        let running: Vec<Running> = session.state.lock().running.drain().map(|(_, running)| running).collect();
        for operation in running {
            operation.exec.cancel_with(CancelReason::Disconnected);
        }
    }
}

impl<Q: Send + Sync + 'static> Controller for GraphqlWs<Q> {}

impl<Q: Send + Sync + 'static> Handlers for GraphqlWs<Q> {
    fn mount(m: &mut Mount<'_>) {
        <Self as Gateway>::mount(m);
    }
}

/// Whether a `subscribe` may start.
enum Admission {
    Unauthorized,
    Duplicate,
    Draining,
    Open(Execution, u64),
}

impl<Q: Send + Sync + 'static> GraphqlWs<Q> {
    async fn subscribe(&self, conn: &Connection, session: &ConnectionInit, id: String, request: GqlRequest) {
        let admission = {
            let mut ops = session.state.lock();
            if !ops.acknowledged {
                Admission::Unauthorized
            } else if ops.running.contains_key(&id) {
                Admission::Duplicate
            } else {
                match conn.open_execution() {
                    Ok(exec) => {
                        let seq = ops.next;
                        ops.next += 1;
                        ops.running.insert(id.clone(), Running { seq, exec: exec.handle() });
                        Admission::Open(exec, seq)
                    }
                    Err(_) => Admission::Draining,
                }
            }
        };
        match admission {
            Admission::Unauthorized => close(conn, &session.state, UNAUTHORIZED, REASON_UNAUTHORIZED).await,
            Admission::Duplicate => {
                let reason = format!("Subscriber for {id} already exists");
                let reason = if reason.len() <= MAX_REASON { reason } else { "Subscriber already exists".to_owned() };
                close(conn, &session.state, SUBSCRIBER_EXISTS, &reason).await;
            }
            Admission::Draining => {
                let errors = [GqlError::new(ulo_transport::SHUTDOWN_MESSAGE)];
                send(conn, &ServerMessage::Error { id: &id, payload: &errors }).await;
            }
            Admission::Open(exec, seq) => {
                let stream = Tracked::new(self.engine.subscribe(request, exec.handle()), exec.handle());
                // Detached, on the app's runtime: the operation ends with its stream, its
                // cancellation or the drain.
                drop(conn.runtime().spawn(Box::pin(run(conn.clone(), Arc::clone(&session.state), id, seq, exec, stream))));
            }
        }
    }
}

/// One operation: each response written as `next` until the stream ends with `complete`; a
/// response from before execution, `RequestError` or `Failed`, written as `error`, which ends the
/// operation without `complete`. A `complete` from the client or a disconnect cancels the execution
/// and nothing more is written for it; the drain ends it with `complete`, so the client learns the
/// server stopped it.
async fn run(
    conn: Connection,
    state: Arc<ConnState>,
    id: String,
    seq: u64,
    exec: Execution,
    mut stream: Tracked<BoxStream<'static, GqlResponse>>,
) {
    let mut stop = future::select(exec.cancelled(), exec.draining());
    let complete = loop {
        match future::select(stream.next(), &mut stop).await {
            Either::Left((Some(response), _)) => {
                let written = match response.outcome() {
                    Outcome::Executed => send(&conn, &ServerMessage::Next { id: &id, payload: &response }).await,
                    Outcome::RequestError | Outcome::Failed => {
                        send(&conn, &ServerMessage::Error { id: &id, payload: response.errors() }).await;
                        break false;
                    }
                };
                if !written {
                    break false;
                }
            }
            Either::Left((None, _)) => break true,
            Either::Right(_) => break !exec.is_cancelled(),
        }
    };
    if complete {
        send(&conn, &ServerMessage::Complete { id: &id }).await;
    }
    // Dropped after the end reached the wire, so `on_stream_end` callbacks read how it ended.
    drop(stream);
    state.finish(&id, seq);
}

/// Closes the connection with a protocol code and cancels every operation it is running. The
/// connection ends only when the client answers the close frame, or when its close timeout runs
/// out, and an operation left running until then keeps producing results nobody can receive.
/// `CancelReason::Explicit`: the gateway, not the client or the drain, ended them.
async fn close(conn: &Connection, state: &ConnState, code: CloseCode, reason: &str) {
    close_frame(conn, code, reason).await;
    let running: Vec<Running> = state.lock().running.drain().map(|(_, running)| running).collect();
    for operation in running {
        operation.exec.cancel_with(CancelReason::Explicit);
    }
}

/// Queues the Close frame. Every reason the gateway writes is within the 123 bytes a frame
/// carries, the one refusal `Connection::close` has, so a refusal is logged as the gateway's bug.
async fn close_frame(conn: &Connection, code: CloseCode, reason: &str) {
    if let Err(error) = conn.close(code, reason).await {
        tracing::error!(%error, code = code.get(), "a graphql-transport-ws close was refused");
    }
}

/// Writes `message` as one text frame; `false` once the connection has closed.
async fn send(conn: &Connection, message: &ServerMessage<'_>) -> bool {
    match serde_json::to_string(message) {
        Ok(text) => conn.send(Frame::text(text)).await.is_ok(),
        Err(error) => {
            tracing::error!(%error, "a graphql-transport-ws message could not be serialized");
            false
        }
    }
}

/// A refusal with a protocol close code. `reason` is a constant within the 123 bytes
/// `ConnectRefused::code` accepts; the fallback keeps the refusal should that ever change.
fn refusal(code: CloseCode, reason: &'static str) -> ConnectRefused {
    ConnectRefused::code(code, reason).unwrap_or_else(|_| ConnectRefused::kind(ErrorKind::Internal, reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_init_payload_s_debug_output_carries_its_keys_and_no_value() {
        let init = ConnectionInit::default();
        let mut payload = Map::new();
        payload.insert("authorization".into(), Value::String("Bearer s3cr3t".into()));
        init.payload.set(payload).expect("the payload is unset");
        for text in [format!("{init:?}"), format!("{init:#?}")] {
            assert!(!text.contains("s3cr3t"), "the token appears in {text}");
            assert!(text.contains("authorization"), "the key is kept: {text}");
        }
    }
}
