//! Gateways and their connection hooks (transports DESIGN §4.1, §4.2).
//!
//! `#[ulo_ws::gateway(..)]` on a `#[handlers]` impl writes [`GatewayConfig`]; its `#[message]`
//! handlers are `Ws` handlers routed by the envelope's event. A gateway whose protocol does not fit
//! the envelope, graphql-transport-ws for one, implements [`Gateway`] by hand: it receives each
//! data message raw and answers through its [`Connection`].

use std::any::Any;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use http::{HeaderMap, StatusCode};
use ulo::{
    AppHandle, BoxError, BoxFuture, Bound, Construct, EnhancerSpec, ExecOptions, Execution, ExecutionRef, ModuleName, ModuleRef,
    Mount, MountedHandler, TypeName, Unreached,
};
use ulo_transport::prepare::{Failure, Failures, Names, zero_bound, zero_count};
use ulo_transport::{CallError, Count, Detail, Details, ErrorKind};

use crate::handler::{GatewayHooks, HandlerFn, WsHandler};
use crate::close::{CloseCode, CloseCodeError, by_kind_whole, check_reason, cut};
use crate::codec::Codec;
use crate::connection::Connection;
use crate::envelope::Frame;
use crate::module::ReadsHandoff;
use crate::origin::OriginCheck;
use crate::table::GatewayDefaults;
use crate::session::SessionFactory;
use crate::transport::{ConnectCx, ConnectReply, Ws, WsConnect};

/// A gateway's configuration, which `#[ulo_ws::gateway(..)]` writes on the impl it sits on and a
/// hand-written [`Gateway`] implements: where it listens, how its messages are framed, its
/// connect guards, its session, and the mount of its connect handler.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a WebSocket gateway",
    label = "a `#[ulo_ws::message]` handler needs its impl to be a gateway",
    note = "add `#[ulo_ws::gateway(path = \"/..\")]` to the `#[handlers]` impl, or implement `ulo_ws::Gateway` by hand"
)]
pub trait GatewayConfig: Construct {
    /// The gateway attribute's arguments.
    fn settings() -> GatewaySettings;

    /// The connect guards, `connect_guards(..)` on the attribute: `Guard<WsConnect>`
    /// implementations, run through `dispatch` in the connection phase.
    fn connect_guards(spec: &mut EnhancerSpec<WsConnect>) {
        let _ = spec;
    }

    /// The session every connection starts with, created before the connect guards run: none,
    /// `session = T` for `T::default()`, or `session_with = |head: Dep<UpgradeHead>| ..`.
    fn session() -> SessionFactory {
        SessionFactory::none()
    }

    /// Mounts the gateway's connect handler under `WsConnect`, once per controller type (X15).
    /// Every `#[message]` mount function calls it; the attribute writes it with the connection
    /// hooks the type implements, found by probing the concrete type. A gateway whose messages
    /// reach [`WsHandler`](crate::WsHandler)s, written without the attribute, writes
    /// `GatewayHooks::<Self>::new()` with a call per hook it implements, then `.mount(m)`
    /// ([`GatewayHooks`](crate::GatewayHooks)); one implementing [`Gateway`] by hand writes
    /// `<Self as Gateway>::mount(m)`.
    fn mount_gateway(m: &mut Mount<'_>);
}

/// A gateway written by hand, without `#[message]` handlers: each data message reaches
/// [`on_message`](Self::on_message) as it arrived, and the gateway answers through
/// `Connection::send`, opening an execution per unit of work with `Connection::open_execution`.
///
/// It is a controller: `impl Handlers for G { fn mount(m: &mut Mount<'_>) { <G as Gateway>::mount(m) } }`
/// beside the `Controller` mark, which `#[controller]` writes or a hand-written gateway writes as
/// `impl Controller for G {}`, listed in a module's `controllers`, beside an import of `WsModule`.
///
/// The gateway instance `on_message` runs on is resolved once per connection, in the connection
/// phase's execution, and kept while the connection lasts. That execution ends with the
/// connection phase: an `ExecutionRef` the gateway holds then answers `ExecutionEnded` to `get`. Messages reach `on_message` one at a
/// time and in order; work that outlives a message runs in an execution the gateway opens.
pub trait Gateway: GatewayConfig {
    /// After the connect guards admit; an `Err` refuses the connection with its close code, or
    /// under `refuse = handshake` with its HTTP status. A panic is an `Internal` refusal: close
    /// code 1011, or 500 under `refuse = handshake`.
    fn on_connect(&self, conn: &Connection) -> impl Future<Output = Result<(), ConnectRefused>> + Send {
        let _ = conn;
        async { Ok(()) }
    }

    /// One data message, text or binary, as it arrived. Control frames never reach it.
    fn on_message(&self, conn: &Connection, frame: Frame) -> impl Future<Output = ()> + Send;

    /// After the connection ended, as a terminal execution during the drain. A connection the
    /// connect phase refused never reaches it.
    fn on_disconnect(&self, conn: &Connection, why: DisconnectReason) -> impl Future<Output = ()> + Send {
        let _ = (conn, why);
        async {}
    }

    /// Once per gateway, after `listen()`.
    fn after_init(&self, gw: GatewayRef) -> impl Future<Output = ()> + Send {
        let _ = gw;
        async {}
    }

    /// Mounts the connect handler, which carries this gateway's message entry point, once per
    /// controller type.
    fn mount(m: &mut Mount<'_>) {
        m.once::<crate::__private::HandWritten<Self>>(crate::__private::mount_hand_written::<Self>);
    }
}

/// What a gateway attribute declares. A limit left at `Count::Default` or `Bound::Default`, and a
/// `max_message` left `None`, takes the standalone server's default for a gateway on its own
/// port (its [`GatewayDefaults`](crate::GatewayDefaults)) and `WsModule`'s for one on the HTTP
/// server's port.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct GatewaySettings {
    pub path: Cow<'static, str>,
    pub namespace: Option<Cow<'static, str>>,
    /// The envelope's event field: `"event"` unset, `"type"` for graphql-ws.
    pub event: Cow<'static, str>,
    pub codec: Codec,
    /// What the handshake may echo in `Sec-WebSocket-Protocol`, in preference order: the first a
    /// client offered. None listed echoes none.
    pub subprotocols: Vec<Cow<'static, str>>,
    pub refuse: Refuse,
    /// Bytes per message after reassembly.
    pub max_message: Option<u64>,
    pub max_connections: Count,
    /// Messages in flight per connection, over which the connection stops reading.
    /// Answers to different messages, a stream's items among them, may interleave, each carrying
    /// its message's `id`; only unary answers (one frame, a `complete` or an error) under a bound
    /// of one come back in the order their messages arrived.
    pub max_inflight: Count,
    pub max_outbound: Count,
    pub overflow: Overflow,
    pub ping_interval: Bound,
    pub pong_timeout: Bound,
    /// Which server serves the gateway: the HTTP server's port, the default, or a standalone
    /// server such as `ulo_ws_hyper::Server`, `port = own` on the attribute.
    pub port: Port,
}

impl GatewaySettings {
    /// A gateway at `path`, every other setting unset.
    pub fn at(path: impl Into<Cow<'static, str>>) -> Self {
        GatewaySettings {
            path: path.into(),
            namespace: None,
            event: Cow::Borrowed("event"),
            codec: Codec::Json,
            subprotocols: Vec::new(),
            refuse: Refuse::Close,
            max_message: None,
            max_connections: Count::Default,
            max_inflight: Count::Default,
            max_outbound: Count::Default,
            overflow: Overflow::Close,
            ping_interval: Bound::Default,
            pong_timeout: Bound::Default,
            port: Port::Http,
        }
    }

    pub fn namespace(mut self, namespace: impl Into<Cow<'static, str>>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    pub fn event(mut self, field: impl Into<Cow<'static, str>>) -> Self {
        self.event = field.into();
        self
    }

    pub fn codec(mut self, codec: Codec) -> Self {
        self.codec = codec;
        self
    }

    pub fn subprotocols(mut self, names: impl IntoIterator<Item = impl Into<Cow<'static, str>>>) -> Self {
        self.subprotocols = names.into_iter().map(Into::into).collect();
        self
    }

    pub fn refuse(mut self, refuse: Refuse) -> Self {
        self.refuse = refuse;
        self
    }

    pub fn max_message(mut self, bytes: u64) -> Self {
        self.max_message = Some(bytes);
        self
    }

    pub fn max_connections(mut self, connections: Count) -> Self {
        self.max_connections = connections;
        self
    }

    pub fn max_inflight(mut self, messages: Count) -> Self {
        self.max_inflight = messages;
        self
    }

    pub fn max_outbound(mut self, messages: Count) -> Self {
        self.max_outbound = messages;
        self
    }

    pub fn overflow(mut self, overflow: Overflow) -> Self {
        self.overflow = overflow;
        self
    }

    pub fn ping_interval(mut self, interval: Bound) -> Self {
        self.ping_interval = interval;
        self
    }

    pub fn pong_timeout(mut self, timeout: Bound) -> Self {
        self.pong_timeout = timeout;
        self
    }

    pub fn port(mut self, port: Port) -> Self {
        self.port = port;
        self
    }
}

/// Where a connect refusal happens: after the 101 with a close code, the one refusal a browser
/// can read (the default), or before it with an HTTP status, `refuse = handshake`, for non-browser
/// clients and proxy logs: the status HTTP answers the refusal's error with, as
/// [`ConnectRefused`] states.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Refuse {
    #[default]
    Close,
    Handshake,
}

/// What an overflowing outbound queue does: close with 1008 "slow consumer" (the default), or
/// drop the oldest queued message, `overflow = drop_oldest`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Overflow {
    #[default]
    Close,
    DropOldest,
}

/// Which server serves a gateway. `Http`, the default, is the upgrade hand-off `WsModule`
/// registers on the HTTP server's port and on an embedding host declaring `upgrades`; `Own`,
/// `port = own` on the attribute, is a standalone server on a port of its own, such as
/// `ulo_ws_hyper::Server`, serving through
/// [`GatewayTable::own_port`](crate::GatewayTable::own_port). Each serves only the gateways
/// naming it, so no gateway is reachable on a port its author did not choose, and `listen()`
/// refuses a gateway whose server the app does not bind, naming it as a `Ws` controller, unless
/// `AppBuilder::unserved::<Ws>()` declares the binary serves no WebSocket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Port {
    #[default]
    Http,
    Own,
}

/// Runs after the connect guards admit, and may refuse: implemented on the gateway type, which
/// the gateway attribute detects by probing the concrete type. Impl-level enhancers do not reach
/// it. A panic in the hook is caught by `dispatch` and refuses the connection as `Internal`: close
/// code 1011 with the reason starting `internal: `, or under `refuse = handshake` a 500 before the
/// upgrade.
pub trait OnConnect: Send + Sync + 'static {
    fn on_connect(&self, cx: &crate::transport::ConnectCx) -> impl Future<Output = Result<(), ConnectRefused>> + Send;
}

/// Runs once a connection that connected has ended, as a terminal execution without guards; its
/// failures and panics are logged.
pub trait OnDisconnect: Send + Sync + 'static {
    fn on_disconnect(&self, conn: &Connection, why: DisconnectReason) -> impl Future<Output = ()> + Send;
}

/// Runs once per gateway after `listen()`, on the HTTP server's port from the upgrade handler's
/// `bound` (X21). A lifecycle call, not an execution: the gateway instance is resolved in a
/// short-lived execution that ends before the hook runs.
pub trait AfterInit: Send + Sync + 'static {
    fn after_init(&self, gw: GatewayRef) -> impl Future<Output = ()> + Send;
}

/// One gateway as `AfterInit` sees it.
#[derive(Clone, Debug)]
pub struct GatewayRef {
    pub(crate) path: Cow<'static, str>,
    pub(crate) namespace: Option<Cow<'static, str>>,
}

impl GatewayRef {
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }
}

/// Why a connection ended, as `on_disconnect` receives it.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectReason {
    /// The client sent a Close frame. A frame without a status reads as code 1005.
    ClientClose { code: u16, reason: String },
    /// The gateway closed the connection: `Connection::close`, a slow consumer's 1008, a binary
    /// frame on a text-only gateway's 1003.
    ServerClose { code: u16 },
    /// A protocol, UTF-8 or capacity error the protocol layer reported.
    ProtocolError,
    /// The drain's 1001.
    Drain,
    /// An I/O error, a connection closed without a Close frame, or a Pong that missed
    /// `pong_timeout`, a ping tick or a wait for the Pong that the runtime refused once the Pong was
    /// due included.
    Lost,
    /// The runtime timing the keep-alive refused a ping tick or the wait for a Pong, having shut
    /// down, and the connection closed with 1001 and the shutdown phrase. Nothing is known of the
    /// peer: no Pong was due when the refusal came. A close the gateway had already queued is
    /// sent instead, and the connection ends `ServerClose`.
    RuntimeShutDown,
}

/// A connection refused in the connect phase, with the close code it ends with: by kind, as
/// [`CloseCode::of_kind`] maps it, or one set with [`code`](Self::code), as graphql-transport-ws
/// sets 4401.
///
/// Under `refuse = handshake` the refusal is answered before the upgrade with the status and
/// headers HTTP answers its error with, the status [`WithHttpStatus`](ulo_http::WithHttpStatus)
/// set or the kind's: `Unauthorized` 401 with `WWW-Authenticate`, the error's own challenge or
/// the `challenge` of the HTTP server or embedding whose port serves the gateway, or on a
/// standalone server's port or a host's its [`GatewayDefaults::challenge`](crate::GatewayDefaults::challenge),
/// `Bearer` unset; `Forbidden` 403; `TooManyRequests` 429 and `Unavailable` 503, each with
/// `Retry-After` from a `RetryAfter` detail; `Timeout` 504; and so on through HTTP's table. The
/// body is the reason as plain text. A refusal written as a close code alone,
/// [`code`](Self::code), has no kind and is answered 403.
///
/// The reason is sent through the app's redaction, as a `CallError`'s message is
/// (`CallError::new`), in the close frame and in a refused handshake's body alike, whichever
/// spelling wrote it: the whole reason is redacted, then cut to 123 bytes, so a secret the cut
/// would split is still replaced.
///
/// ```
/// use std::time::Duration;
/// use ulo_ws::{CallError, ConnectRefused, Detail, Details, ErrorKind};
///
/// let busy = CallError::new(ErrorKind::TooManyRequests, "slow down")
///     .with_details(Details::new().with(Detail::RetryAfter(Duration::from_secs(30))));
/// let refused = ConnectRefused::from(busy);
/// assert_eq!(refused.close_code().get(), 1013);
/// assert_eq!(refused.reason(), "too_many_requests: slow down");
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectRefused {
    pub(crate) close_code: CloseCode,
    /// Whole: [`reason`](Self::reason) and every send cut it to 123 bytes, after the app's
    /// redaction has read it whole.
    pub(crate) reason: String,
    pub(crate) kind: Option<ErrorKind>,
    /// The answer under `refuse = handshake`, a 401 without `WWW-Authenticate` taking the
    /// server's challenge when the handshake is answered.
    pub(crate) status: StatusCode,
    pub(crate) headers: Box<HeaderMap>,
    /// Refused for the server's own state, the drain or `max_connections`: under
    /// `refuse = handshake` its 503 carries the server's `Retry-After`.
    pub(crate) shed: bool,
}

const _: () = assert!(size_of::<ConnectRefused>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl ConnectRefused {
    /// A refusal with the close code `code` and `reason`. Refused: a reason over 123 bytes of
    /// UTF-8 (RFC 6455 §5.5.1).
    ///
    /// The spelling of a refusal's own code where the refusal is the answer, the `Err` of
    /// [`OnConnect::on_connect`] or [`Gateway::on_connect`], or a connect-phase interceptor's or
    /// error handler's [`ConnectReply::Refused`](crate::ConnectReply::Refused). Where the refusal
    /// is an error, a connect guard's or a connect-phase interceptor's or error handler's `Err`,
    /// the `CallError` names the code with
    /// [`WithCloseCode::with_close_code`](crate::WithCloseCode::with_close_code) and keeps its
    /// kind; this refusal has none, and is answered 403 under `refuse = handshake`. Boxed into such
    /// an `Err`, this refusal reaches the error handlers as the error, and one they leave unclaimed
    /// closes with its own code and reason, 403 under `refuse = handshake`.
    pub fn code(code: CloseCode, reason: impl Into<String>) -> Result<Self, CloseCodeError> {
        let reason = reason.into();
        check_reason(&reason)?;
        Ok(ConnectRefused { close_code: code, reason, kind: None, status: StatusCode::FORBIDDEN, headers: Box::default(), shed: false })
    }

    /// A refusal of kind `kind`, closing with the code [`CloseCode::of_kind`] gives;
    /// `ConnectRefused::from(CallError::new(kind, reason))`.
    ///
    /// The close's reason is the kind, spelled as the envelope spells it, then `: ` and `reason`:
    /// `not_found: no such room`, `forbidden: not on the list`, on every code, 3000, 3003 and
    /// 3008 included, so a client reads the kind back from any close by kind and tells it from a
    /// close [`code`](Self::code) sets. A `reason` already starting with the kind and `: `, or
    /// that is the kind alone, is not prefixed again, and an empty one leaves the kind alone. A
    /// reason over 123 bytes is cut at the last character boundary within them, from `reason`'s
    /// end: the kind is never cut.
    pub fn kind(kind: ErrorKind, reason: impl Into<String>) -> Self {
        ConnectRefused::from(CallError::new(kind, reason))
    }

    pub fn close_code(&self) -> CloseCode {
        self.close_code
    }

    pub fn reason(&self) -> &str {
        cut(&self.reason)
    }

    /// The drain's refusal of a connection whose phase began as the drain did: 1001 and the
    /// shutdown phrase, and 503 with `Retry-After` under `refuse = handshake`, as a handshake the
    /// drain refuses.
    pub(crate) fn shutting_down() -> Self {
        ConnectRefused {
            close_code: CloseCode::GOING_AWAY,
            reason: ulo_transport::SHUTDOWN_MESSAGE.to_owned(),
            kind: None,
            status: StatusCode::SERVICE_UNAVAILABLE,
            headers: Box::default(),
            shed: true,
        }
    }

    /// The refusal of a connection over `max_connections`: 1013 and
    /// `unavailable: too many connections`, and 503 with `Retry-After` under `refuse = handshake`.
    pub(crate) fn over_capacity() -> Self {
        ConnectRefused { shed: true, ..ConnectRefused::kind(ErrorKind::Unavailable, "too many connections") }
    }

    /// The refusal with its whole reason through the app's redaction, before any cut, so a
    /// secret the 123-byte cut would split is still matched: what a close frame and a refused
    /// handshake carry, cut, whoever wrote the reason, a `CallError`'s message among them
    /// (`CallError::new`).
    pub(crate) fn redacted(mut self, app: &AppHandle) -> Self {
        if let Cow::Owned(reason) = app.redact_text(&self.reason) {
            self.reason = reason;
        }
        self
    }

    /// An error the connect phase's error handlers left unclaimed: a `ConnectRefused` as itself,
    /// anything else refused as `From<CallError>` refuses it.
    pub(crate) fn of_error(err: BoxError) -> Self {
        match err.downcast::<ConnectRefused>() {
            Ok(refused) => *refused,
            Err(err) => ConnectRefused::from(CallError::from_boxed(err)),
        }
    }
}

/// The `CallError` for an error an error handler holds as a `BoxError`: a [`ConnectRefused`] as an
/// error of its kind (`Forbidden` for one [`ConnectRefused::code`] built, which names none), so a
/// rebuilt error closes as the refusal would have; anything else as `CallError::from_boxed`
/// recognises it. A refusal by kind, whose reason is the kind and `: ` before the message, gives
/// that message back, `not_found: no room` the message `no room`, as a message's error envelope
/// already names the kind; any other refusal's reason is the message and its close code is kept.
/// An error handler that rebuilds an error calls this rather than `from_boxed`, which names no
/// ulo-ws type and answers a boxed refusal `Internal`. The refusal stays the error's source.
///
/// What a refusal answers a handshake with under `refuse = handshake` is kept: its HTTP status
/// as [`WithHttpStatus`](ulo_http::WithHttpStatus), its `Retry-After` as a `RetryAfter` detail
/// and its `WWW-Authenticate` challenge as the error's challenge, so the rebuilt error refuses a
/// handshake as the original did. The `RetryAfter` detail is also sent in a message's error
/// envelope, as any error's details are. Any other header a refusal carries is lost, and so is
/// the mark of a refusal for the server's own state, a drain or `max_connections`, whose 503
/// takes the server's `Retry-After`; the error holds neither.
///
/// ```
/// use ulo_ws::{CloseCode, ConnectRefused, ErrorKind, WithCloseCode};
///
/// let code = CloseCode::new(4403).expect("an application's code");
/// let refused = ConnectRefused::code(code, "not a member").expect("a reason within 123 bytes");
/// let call = ulo_ws::call_error(Box::new(refused));
/// assert_eq!(call.kind(), ErrorKind::Forbidden);
/// assert_eq!(call.close_code(), Some(code));
/// ```
pub fn call_error(err: BoxError) -> CallError {
    match err.downcast::<ConnectRefused>() {
        Ok(refused) => {
            let by_kind = refused.kind.and_then(|kind| {
                let prefix = format!("{kind}: ");
                [refused.reason.strip_prefix(prefix.as_str()), Some("")]
                    .into_iter()
                    .flatten()
                    .find(|message| by_kind_whole(kind, message) == (refused.close_code, refused.reason.clone()))
                    .map(|message| CallError::new(kind, message.to_owned()))
            });
            let call = by_kind.unwrap_or_else(|| {
                CallError::new(refused.kind.unwrap_or(ErrorKind::Forbidden), refused.reason.clone())
                    .__with_close_code(refused.close_code.get())
            });
            with_head(call, &refused).with_source(*refused)
        }
        Err(err) => CallError::from_boxed(err),
    }
}

/// `call` answering a handshake as `refused` does: the status, a `Retry-After` of whole seconds and
/// the challenge, each as HTTP reads them off a `CallError` when it writes them again. A value is
/// read as UTF-8, not through `HeaderValue::to_str`, which refuses the non-ASCII bytes a
/// challenge's realm may carry.
fn with_head(call: CallError, refused: &ConnectRefused) -> CallError {
    let mut call = ulo_http::WithHttpStatus::with_http_status(call, refused.status);
    let header = |name| refused.headers.get(name).and_then(|value| std::str::from_utf8(value.as_bytes()).ok());
    if let Some(seconds) = header(http::header::RETRY_AFTER).and_then(|value| value.parse::<u64>().ok()) {
        call = call.with_details(Details::new().with(Detail::RetryAfter(Duration::from_secs(seconds))));
    }
    if let Some(challenge) = header(http::header::WWW_AUTHENTICATE) {
        call = call.__with_challenge(challenge);
    }
    call
}

/// A refusal by the error's kind, as [`ConnectRefused::kind`] refuses with its message, or with the
/// close code [`WithCloseCode`](crate::WithCloseCode) set on it and its message alone as the
/// reason. A stored code no [`CloseCode`] accepts, which only the doc-hidden store can write, is
/// read as unset. Under `refuse = handshake` the error's status and headers are HTTP's for it,
/// [`WithHttpStatus`](ulo_http::WithHttpStatus) and a `RetryAfter` detail read as HTTP reads them.
impl From<CallError> for ConnectRefused {
    fn from(error: CallError) -> Self {
        let (status, headers) = ulo_http::__private::error_head(&error);
        let kind = error.kind();
        let (close_code, reason) = match error.__close_code().map(CloseCode::new) {
            Some(Ok(close_code)) => (close_code, error.message().to_owned()),
            _ => by_kind_whole(kind, error.message()),
        };
        ConnectRefused { close_code, reason, kind: Some(kind), status, headers: Box::new(headers), shed: false }
    }
}

impl fmt::Display for ConnectRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "connection refused with close code {}: {}", self.close_code, self.reason())
    }
}

impl Error for ConnectRefused {}

/// The gateway instance a hand-written gateway's messages run on, erased.
pub(crate) type Instance = Arc<dyn Any + Send + Sync>;

/// The connect handler's call: `OnConnect` or `Gateway::on_connect`, inside `dispatch` after the
/// connect guards.
pub(crate) type AdmitFn = Arc<dyn Fn(ConnectCx) -> BoxFuture<'static, Result<ConnectReply, BoxError>> + Send + Sync>;

/// `on_disconnect`, given the terminal execution it resolves the gateway in.
pub(crate) type DisconnectFn =
    Arc<dyn Fn(ExecutionRef, Connection, DisconnectReason) -> BoxFuture<'static, Result<(), BoxError>> + Send + Sync>;

/// `after_init`, given the gateway's module.
pub(crate) type AfterInitFn = Arc<dyn Fn(ModuleRef, GatewayRef) -> BoxFuture<'static, Result<(), BoxError>> + Send + Sync>;

pub(crate) type InstanceFn = Arc<dyn Fn(ExecutionRef) -> BoxFuture<'static, Result<Instance, BoxError>> + Send + Sync>;

pub(crate) type MessageFn = Arc<dyn Fn(Instance, Connection, Frame) -> BoxFuture<'static, ()> + Send + Sync>;

/// How a gateway's data messages are read.
pub(crate) enum Messages {
    /// The envelope, routed by event to the `#[message]` handlers.
    Envelope,
    /// Raw, to a hand-written gateway's `on_message`.
    Raw { instance: InstanceFn, on_message: MessageFn },
}

/// The handler value of a gateway's connect handler, mounted under `WsConnect` as
/// `Arc<ConnectHandler>`: everything the hand-off and the standalone server read about a gateway
/// besides its message handlers.
pub(crate) struct ConnectHandler {
    pub(crate) settings: GatewaySettings,
    pub(crate) session: SessionFactory,
    pub(crate) admit: AdmitFn,
    pub(crate) messages: Messages,
    pub(crate) disconnect: Option<DisconnectFn>,
    pub(crate) after_init: Option<AfterInitFn>,
}

impl ConnectHandler {
    /// An attributed gateway's: the hooks its type implements, found by the attribute's probes.
    pub(crate) fn attributed<G: GatewayConfig>(hooks: GatewayHooks<G>) -> Self {
        let GatewayHooks { on_connect, on_disconnect, after_init, .. } = hooks;
        let admit: AdmitFn = Arc::new(move |cx: ConnectCx| -> BoxFuture<'static, Result<ConnectReply, BoxError>> {
            Box::pin(async move {
                let Some(hook) = on_connect else { return Ok(ConnectReply::Admitted) };
                let gateway = cx.exec().get::<G>().await?;
                Ok(match hook(&*gateway, &cx).await {
                    Ok(()) => ConnectReply::Admitted,
                    Err(refused) => ConnectReply::Refused(refused),
                })
            })
        });
        let disconnect = on_disconnect.map(|hook| -> DisconnectFn {
            Arc::new(move |exec: ExecutionRef, conn: Connection, why: DisconnectReason| -> BoxFuture<'static, Result<(), BoxError>> {
                Box::pin(async move {
                    let gateway = exec.get::<G>().await?;
                    hook(&*gateway, &conn, why).await;
                    Ok(())
                })
            })
        });
        let after_init = after_init.map(|hook| -> AfterInitFn {
            Arc::new(move |module: ModuleRef, gw: GatewayRef| -> BoxFuture<'static, Result<(), BoxError>> {
                Box::pin(async move {
                    let gateway = resolve::<G>(&module).await?;
                    hook(&*gateway, gw).await;
                    Ok(())
                })
            })
        });
        ConnectHandler {
            settings: G::settings(),
            session: G::session(),
            admit,
            messages: Messages::Envelope,
            disconnect,
            after_init,
        }
    }

    /// A hand-written gateway's: its `Gateway` methods.
    pub(crate) fn hand_written<G: Gateway>() -> Self {
        let admit: AdmitFn = Arc::new(|cx: ConnectCx| -> BoxFuture<'static, Result<ConnectReply, BoxError>> {
            Box::pin(async move {
                let gateway = cx.exec().get::<G>().await?;
                Ok(match <G as Gateway>::on_connect(&gateway, cx.conn()).await {
                    Ok(()) => ConnectReply::Admitted,
                    Err(refused) => ConnectReply::Refused(refused),
                })
            })
        });
        let instance: InstanceFn = Arc::new(|exec: ExecutionRef| -> BoxFuture<'static, Result<Instance, BoxError>> {
            Box::pin(async move {
                let gateway: Instance = exec.get::<G>().await?.into_arc();
                Ok(gateway)
            })
        });
        let on_message: MessageFn = Arc::new(|instance: Instance, conn: Connection, frame: Frame| -> BoxFuture<'static, ()> {
            Box::pin(async move {
                if let Ok(gateway) = instance.downcast::<G>() {
                    <G as Gateway>::on_message(&gateway, &conn, frame).await;
                }
            })
        });
        let disconnect: DisconnectFn =
            Arc::new(|exec: ExecutionRef, conn: Connection, why: DisconnectReason| -> BoxFuture<'static, Result<(), BoxError>> {
                Box::pin(async move {
                    let gateway = exec.get::<G>().await?;
                    <G as Gateway>::on_disconnect(&gateway, &conn, why).await;
                    Ok(())
                })
            });
        let after_init: AfterInitFn = Arc::new(|module: ModuleRef, gw: GatewayRef| -> BoxFuture<'static, Result<(), BoxError>> {
            Box::pin(async move {
                let gateway = resolve::<G>(&module).await?;
                <G as Gateway>::after_init(&gateway, gw).await;
                Ok(())
            })
        });
        ConnectHandler {
            settings: G::settings(),
            session: G::session(),
            admit,
            messages: Messages::Raw { instance, on_message },
            disconnect: Some(disconnect),
            after_init: Some(after_init),
        }
    }
}

/// The gateway `G` for a lifecycle call: resolved in an execution of its module that ends before
/// the call runs, so a hook that runs for a long time holds no execution open across the drain.
async fn resolve<G: Send + Sync + 'static>(module: &ModuleRef) -> Result<Arc<G>, BoxError> {
    let exec = Execution::open(module, ExecOptions::new())?;
    let gateway = exec.get::<G>().await?.into_arc();
    Ok(gateway)
}

/// What `listen()`'s refusal of a `port = own` gateway no server serves advises.
const PORT_OWN_HINT: &str = "serve it with a standalone WebSocket server, `ulo_ws_hyper::Server`, or drop `port = own` to serve it on the HTTP server's port";

/// Mounts `G`'s connect handler, carrying `handler`, with `G`'s connect guards and the session
/// factory's reads as the handler's dependencies, and declares the gateway a `Ws` controller served
/// by the server its `port` names: the HTTP server for `Port::Http`, a standalone server of `Ws`
/// for `Port::Own`, which `listen()` reads to refuse a gateway no bound server serves. A gateway on
/// the HTTP server's port also declares a read of the binding `WsModule` makes beside its
/// hand-off, which `wire()` reports naming the import when no module binds it.
pub(crate) fn mount<G: GatewayConfig>(m: &mut Mount<'_>, handler: ConnectHandler) {
    let mut dependencies = handler.session.dependencies();
    match handler.settings.port {
        Port::Http => {
            m.served_by::<Ws, Ws, ulo_http::Http>();
            m.served_by::<WsConnect, Ws, ulo_http::Http>();
            dependencies.param::<ReadsHandoff>("upgrade");
        }
        Port::Own => {
            m.served_by_with_hint::<Ws, Ws, Ws>(PORT_OWN_HINT);
            m.served_by_with_hint::<WsConnect, Ws, Ws>(PORT_OWN_HINT);
        }
    }
    let mut guards = EnhancerSpec::<WsConnect>::new();
    G::connect_guards(&mut guards);
    let route = handler.settings.path.clone();
    m.handler(
        ulo::HandlerSpec::<WsConnect, Arc<ConnectHandler>>::new("connect", Arc::new(handler))
            .controller(guards)
            .route(route)
            .dependencies(dependencies),
    );
}

/// 64 MiB, tungstenite's own message ceiling.
const DEFAULT_MAX_MESSAGE: u64 = 64 * 1024 * 1024;
/// tungstenite's frame ceiling, lowered to the message limit when that is smaller.
const FRAME_LIMIT: u64 = 16 * 1024 * 1024;
const DEFAULT_MAX_OUTBOUND: usize = 1024;
/// A connection's own bound on its messages in flight, against one chatty client; the server's
/// bound across its connections is `Count::DEFAULT_MAX_INFLIGHT`.
const DEFAULT_CONNECTION_INFLIGHT: usize = 64;
const DEFAULT_KEEPALIVE: Duration = Duration::from_secs(30);

/// A gateway's limits with the server's or the module's defaults applied.
#[derive(Clone, Debug)]
pub(crate) struct Limits {
    pub(crate) max_message: usize,
    pub(crate) frame_limit: usize,
    /// `None`: unbounded.
    pub(crate) max_connections: Option<usize>,
    pub(crate) max_inflight: usize,
    /// `None`: unbounded.
    pub(crate) max_outbound: Option<usize>,
    /// `None`: no keep-alive Ping.
    pub(crate) ping_interval: Option<Duration>,
    /// `None`: a Pong may take any time, and a server-initiated close waits for the client's
    /// Close until the server closes.
    pub(crate) pong_timeout: Option<Duration>,
}

impl Limits {
    fn resolve(settings: &GatewaySettings, defaults: &GatewayDefaults) -> Self {
        let max_message = settings.max_message.or(defaults.max_message).unwrap_or(DEFAULT_MAX_MESSAGE);
        Limits {
            max_message: usize::try_from(max_message).unwrap_or(usize::MAX),
            frame_limit: usize::try_from(max_message.min(FRAME_LIMIT)).unwrap_or(usize::MAX),
            max_connections: count(settings.max_connections, defaults.max_connections, None),
            max_inflight: count(settings.max_inflight, defaults.max_inflight, Some(DEFAULT_CONNECTION_INFLIGHT)).unwrap_or(usize::MAX),
            max_outbound: count(settings.max_outbound, defaults.max_outbound, Some(DEFAULT_MAX_OUTBOUND)),
            ping_interval: bound(settings.ping_interval, defaults.ping_interval),
            pong_timeout: bound(settings.pong_timeout, defaults.pong_timeout),
        }
    }
}

fn count(declared: Count, default: Count, builtin: Option<usize>) -> Option<usize> {
    let count = if declared == Count::Default { default } else { declared };
    match count {
        Count::Default => builtin,
        Count::Max(n) => Some(usize::try_from(n).unwrap_or(usize::MAX)),
        Count::Unlimited => None,
    }
}

fn bound(declared: Bound, default: Bound) -> Option<Duration> {
    let bound = if declared == Bound::Default { default } else { declared };
    match bound {
        Bound::Default => Some(DEFAULT_KEEPALIVE),
        Bound::After(after) => Some(after),
        Bound::Unbounded => None,
    }
}

/// One message handler of a gateway.
pub(crate) struct Event {
    pub(crate) mounted: MountedHandler<Ws>,
    pub(crate) call: HandlerFn,
}

/// A gateway as a server serves it: its path with the controller's prefix, its settings and
/// limits, its connect handler and its message handlers by event.
pub(crate) struct GatewayRuntime {
    pub(crate) path: Arc<str>,
    pub(crate) namespace: Option<Arc<str>>,
    pub(crate) event_field: Arc<str>,
    pub(crate) controller: TypeName,
    pub(crate) limits: Limits,
    /// The server's or the module's `origins`, which the handshake checks.
    pub(crate) origins: Arc<OriginCheck>,
    pub(crate) handler: Arc<ConnectHandler>,
    pub(crate) connect: MountedHandler<WsConnect>,
    pub(crate) events: HashMap<String, Event>,
    /// Connections holding a slot under `max_connections`.
    pub(crate) live: AtomicUsize,
}

impl GatewayRuntime {
    pub(crate) fn settings(&self) -> &GatewaySettings {
        &self.handler.settings
    }

    pub(crate) fn reference(&self) -> GatewayRef {
        GatewayRef {
            path: Cow::Owned(self.path.to_string()),
            namespace: self.namespace.as_deref().map(|namespace| Cow::Owned(namespace.to_owned())),
        }
    }
}

/// The gateways served on `port`: each connect handler mounted under `WsConnect` whose settings
/// name `port`, paired with the message handlers mounted under `Ws` by its controller
/// registration, the controller type and its module, since two modules can each register one
/// gateway type. Refused, each
/// as one failure: a path not starting with `/`, two gateways on one path, the event field `id`
/// or `data`, an event spelling the reserved `cancel`, two handlers for one event, message
/// handlers on a hand-written gateway, a message handler whose value is not a `WsHandler` or
/// whose controller mounted no gateway, and every zero limit.
pub(crate) fn build_table(
    connects: &[MountedHandler<WsConnect>],
    messages: &[MountedHandler<Ws>],
    port: Port,
    defaults: &GatewayDefaults,
    failures: &mut Failures,
) -> Vec<Arc<GatewayRuntime>> {
    let mut table: Vec<Arc<GatewayRuntime>> = Vec::new();
    // An entry that is not an origin is refused by `check_defaults`, which every caller runs.
    let origins = Arc::new(OriginCheck::of(&defaults.origins, &mut Vec::new()));
    for connect in connects {
        let Some(handler) = connect.handler::<Arc<ConnectHandler>>() else { continue };
        let handler = Arc::clone(handler);
        let settings = &handler.settings;
        if settings.port != port {
            continue;
        }
        let controller = connect.controller().key().type_name();
        let module = connect.info().module_name().clone();
        let path = join_path(connect.info().prefix(), &settings.path);
        let refusal = |text: String| gateway_failure(controller, module.clone(), path.clone(), text);
        if !path.starts_with('/') {
            failures.push(refusal("a gateway path starts with `/`".to_owned()));
        }
        if path.contains(['{', '}']) {
            failures.push(refusal("a gateway path is matched as written and takes no `{param}` segment".to_owned()));
        }
        if matches!(&*settings.event, "id" | "data") {
            failures.push(refusal(format!("the event field `{}` is a key the envelope reserves", settings.event)));
        }
        for text in zero_settings(settings) {
            failures.push(refusal(text));
        }
        let mut events: HashMap<String, Event> = HashMap::new();
        for mounted in messages.iter().filter(|mounted| same_registration(mounted, connect)) {
            let Some(ws) = mounted.handler::<WsHandler>() else {
                failures.push(refusal(format!(
                    "its message handler `{}` is mounted with a handler value that is not a `ulo_ws::WsHandler`",
                    mounted.name()
                )));
                continue;
            };
            let Some(event) = mounted.info().route() else {
                failures.push(refusal(format!(
                    "its message handler `{}` is mounted with no event; `HandlerSpec::route` sets it",
                    mounted.name()
                )));
                continue;
            };
            if matches!(handler.messages, Messages::Raw { .. }) {
                let reason = Unreached::RawGateway;
                failures.push(
                    refusal(format!(
                        "its `#[message(\"{event}\")]` handler is on a gateway implementing `ulo_ws::Gateway` by hand, which {reason}"
                    ))
                    .because(reason),
                );
                continue;
            }
            if event == "cancel" {
                failures.push(refusal("`cancel` is the envelope's reserved event, and a handler spells it".to_owned()));
                continue;
            }
            if events.contains_key(event) {
                failures.push(refusal(format!("two handlers answer the event `{event}`")));
                continue;
            }
            events.insert(event.to_owned(), Event { mounted: mounted.clone(), call: Arc::clone(&ws.call) });
        }
        if let Some(taken) = table.iter().find(|taken| same_path(&taken.path, &path)) {
            let first = taken.controller;
            let first_module = taken.connect.info().module_name().clone();
            let shown = path.clone();
            failures.push(Failure::naming(vec![first, controller], move |names: &Names<'_>| {
                format!(
                    "two gateways on the path `{shown}`: `{}` in {first_module} and `{}` in {module}",
                    names.of(first),
                    names.of(controller)
                )
            }));
            continue;
        }
        table.push(Arc::new(GatewayRuntime {
            path: Arc::from(path.as_str()),
            namespace: settings.namespace.as_deref().map(Arc::from),
            event_field: Arc::from(&*settings.event),
            controller,
            limits: Limits::resolve(settings, defaults),
            origins: Arc::clone(&origins),
            handler: Arc::clone(&handler),
            connect: connect.clone(),
            events,
            live: AtomicUsize::new(0),
        }));
    }
    // A message handler reaches a call only through its controller's connect handler, which
    // `Mount::once::<G>(<G as GatewayConfig>::mount_gateway)` mounts; one whose controller mounted
    // none would be listed by `AppHandle::handlers` and never run.
    for mounted in messages.iter().filter(|mounted| !connects.iter().any(|connect| same_registration(mounted, connect))) {
        let controller = mounted.controller().key().type_name();
        let module = mounted.info().module_name().clone();
        let name = mounted.name();
        failures.push(Failure::naming(vec![controller], move |names: &Names<'_>| {
            format!(
                "`{}::{name}` in {module} is mounted for WebSocket on a controller that mounted no gateway; \
                 `m.once::<G>(<G as GatewayConfig>::mount_gateway)` mounts it",
                names.of(controller)
            )
        }));
    }
    table
}

/// Whether a message handler and a connect handler come from one controller registration: one
/// controller type registered by one module.
fn same_registration(message: &MountedHandler<Ws>, connect: &MountedHandler<WsConnect>) -> bool {
    message.controller() == connect.controller() && message.info().module() == connect.info().module()
}

/// The zero refusals of a server's or a module's defaults, and each `origins` entry that is not an
/// origin, `owner` naming which.
pub(crate) fn check_defaults(owner: &str, defaults: &GatewayDefaults, failures: &mut Failures) {
    let settings = GatewaySettings {
        max_message: defaults.max_message,
        max_connections: defaults.max_connections,
        max_inflight: defaults.max_inflight,
        max_outbound: defaults.max_outbound,
        ping_interval: defaults.ping_interval,
        pong_timeout: defaults.pong_timeout,
        ..GatewaySettings::at("/")
    };
    for text in zero_settings(&settings) {
        failures.push(format!("{owner}: {text}"));
    }
    let none = HashSet::new();
    let names = Names::new(&none);
    if let Some(failure) = zero_count(
        "server_max_inflight",
        defaults.server_max_inflight,
        "stop reading every connection before its first message",
    ) {
        failures.push(format!("{owner}: {}", failure.text(&names)));
    }
    let mut refusals = Vec::new();
    OriginCheck::of(&defaults.origins, &mut refusals);
    for text in refusals {
        failures.push(format!("{owner}: {text}"));
    }
}

/// Each limit in `settings` that would refuse everything it governs, as text.
fn zero_settings(settings: &GatewaySettings) -> Vec<String> {
    let none = HashSet::new();
    let names = Names::new(&none);
    let mut texts: Vec<String> = [
        zero_count("max_connections", settings.max_connections, "refuse every connection as it opens"),
        zero_count("max_inflight", settings.max_inflight, "stop reading every connection before its first message"),
        zero_count("max_outbound", settings.max_outbound, "overflow every connection at its first outbound message"),
        zero_bound("ping_interval", settings.ping_interval, "ping every connection without pause"),
        zero_bound("pong_timeout", settings.pong_timeout, "end every connection at its first Ping"),
    ]
    .into_iter()
    .flatten()
    .map(|failure| failure.text(&names))
    .collect();
    if settings.max_message == Some(0) {
        texts.push(
            "`.max_message(0)` would close every connection with 1009 at its first message; leave it unset for the 64 MiB \
             default"
                .to_owned(),
        );
    }
    texts
}

fn gateway_failure(controller: TypeName, module: ModuleName, path: String, text: String) -> Failure {
    Failure::naming(vec![controller], move |names: &Names<'_>| {
        format!("gateway `{}` in {module} at `{path}`: {text}", names.of(controller))
    })
}

/// `path` under the controller's `.at(prefix)`, joined as `ulo_http` joins a route to its prefix:
/// one `/` between them and the prefix's trailing slash dropped, so `/graphql` and `/` give
/// `/graphql`, and `/api` and `/chat` give `/api/chat`.
pub(crate) fn join_path(prefix: Option<&str>, path: &str) -> String {
    let Some(prefix) = prefix else { return path.to_owned() };
    let prefix = prefix.trim_end_matches('/');
    let route = path.trim_start_matches('/');
    let mut joined = String::with_capacity(prefix.len() + route.len() + 2);
    if !prefix.starts_with('/') {
        joined.push('/');
    }
    joined.push_str(prefix);
    if !route.is_empty() {
        if !joined.ends_with('/') {
            joined.push('/');
        }
        joined.push_str(route);
    }
    joined
}

/// Whether two paths take the same requests: one trailing slash is insignificant.
pub(crate) fn same_path(a: &str, b: &str) -> bool {
    normalized(a) == normalized(b)
}

pub(crate) fn normalized(path: &str) -> &str {
    match path.strip_suffix('/') {
        Some(stripped) if !stripped.is_empty() => stripped,
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use http::header::{RETRY_AFTER, WWW_AUTHENTICATE};
    use ulo_http::WithHttpStatus;
    use ulo_transport::{Detail, Details};

    use super::*;

    fn retry(kind: ErrorKind) -> CallError {
        CallError::new(kind, "later").with_details(Details::new().with(Detail::RetryAfter(Duration::from_millis(1500))))
    }

    fn header(refused: &ConnectRefused, name: http::HeaderName) -> Option<&str> {
        refused.headers.get(name).map(|value| value.to_str().expect("an ASCII header"))
    }

    /// Under `refuse = handshake` a refusal by kind answers HTTP's status for the kind.
    #[test]
    fn a_handshake_refusal_answers_the_kind_s_http_status() {
        let cases = [
            (ErrorKind::BadRequest, 400),
            (ErrorKind::Unauthorized, 401),
            (ErrorKind::Forbidden, 403),
            (ErrorKind::NotFound, 404),
            (ErrorKind::Conflict, 409),
            (ErrorKind::Unprocessable, 422),
            (ErrorKind::TooManyRequests, 429),
            (ErrorKind::Timeout, 504),
            (ErrorKind::Unavailable, 503),
            (ErrorKind::Unimplemented, 501),
            (ErrorKind::Internal, 500),
            (ErrorKind::Cancelled, 499),
        ];
        for (kind, status) in cases {
            assert_eq!(ConnectRefused::kind(kind, "why").status.as_u16(), status, "{kind:?}");
        }
    }

    /// A 429 and a 503 carry `Retry-After` from a `RetryAfter` detail, rounded up to whole
    /// seconds, and carry none without one.
    #[test]
    fn a_handshake_refusal_carries_retry_after_from_the_detail() {
        for kind in [ErrorKind::TooManyRequests, ErrorKind::Unavailable] {
            assert_eq!(header(&ConnectRefused::from(retry(kind)), RETRY_AFTER), Some("2"), "{kind:?}");
            assert_eq!(header(&ConnectRefused::kind(kind, "later"), RETRY_AFTER), None, "{kind:?} without a detail");
        }
    }

    /// The status `WithHttpStatus` names wins over the kind's, and the headers follow it: a
    /// `Conflict` sent as 429 carries `Retry-After`, a `TooManyRequests` sent as 409 does not.
    #[test]
    fn a_handshake_refusal_honours_with_http_status() {
        let precondition =
            ConnectRefused::from(CallError::new(ErrorKind::Conflict, "gone").with_http_status(StatusCode::PRECONDITION_FAILED));
        assert_eq!(precondition.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(precondition.close_code, CloseCode::POLICY_VIOLATION, "the close code stays the kind's");
        let as_429 = ConnectRefused::from(retry(ErrorKind::Conflict).with_http_status(StatusCode::TOO_MANY_REQUESTS));
        assert_eq!(header(&as_429, RETRY_AFTER), Some("2"));
        let as_409 = ConnectRefused::from(retry(ErrorKind::TooManyRequests).with_http_status(StatusCode::CONFLICT));
        assert_eq!((as_409.status, header(&as_409, RETRY_AFTER)), (StatusCode::CONFLICT, None));
        let ignored = ConnectRefused::from(CallError::new(ErrorKind::Forbidden, "no").with_http_status(StatusCode::OK));
        assert_eq!(ignored.status, StatusCode::FORBIDDEN, "a 200 is not an error's status");
    }

    /// A 401 carries its error's own challenge, and none when its error names none: the server
    /// answering the handshake adds its own then.
    #[test]
    fn a_handshake_401_carries_the_error_s_challenge() {
        assert_eq!(header(&ConnectRefused::kind(ErrorKind::Unauthorized, "who"), WWW_AUTHENTICATE), None);
        let basic = ConnectRefused::from(CallError::unauthorized("Basic realm=\"ws\""));
        assert_eq!(header(&basic, WWW_AUTHENTICATE), Some("Basic realm=\"ws\""));
    }

    /// A refusal written as a close code alone has no kind and answers 403.
    #[test]
    fn a_handshake_refusal_by_code_alone_is_403() {
        let code = CloseCode::new(4406).expect("an application's code");
        let refused = ConnectRefused::code(code, "no subprotocol").expect("the reason fits");
        assert_eq!((refused.status, refused.headers.len()), (StatusCode::FORBIDDEN, 0));
    }

    /// A rebuilt refusal keeps the status, `Retry-After` and challenge, and loses a header of any
    /// other name.
    /// Planted breaks: dropping the status, the `Retry-After` or the challenge mapping fails the
    /// comparison of the matching case.
    #[test]
    fn call_error_keeps_the_status_retry_after_and_challenge_and_loses_other_headers() {
        let cases = [
            ConnectRefused::from(retry(ErrorKind::TooManyRequests)),
            ConnectRefused::from(CallError::unauthorized("Basic realm=\"ws\"")),
            ConnectRefused::from(CallError::unauthorized("Basic realm=\"caf\u{e9}\"")),
            ConnectRefused::from(CallError::new(ErrorKind::Conflict, "gone").with_http_status(StatusCode::PRECONDITION_FAILED)),
        ];
        for original in cases {
            let rebuilt = ConnectRefused::from(call_error(Box::new(original.clone())));
            assert_eq!((rebuilt.status, &rebuilt.headers), (original.status, &original.headers), "{original:?}");
            let mut marked = original.clone();
            marked.headers.insert("x-trace", "abc".parse().expect("a header value"));
            let lost = ConnectRefused::from(call_error(Box::new(marked)));
            assert_eq!((lost.status, &lost.headers), (original.status, &original.headers), "only the other header is lost");
        }
    }
}
