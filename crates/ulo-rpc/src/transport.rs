use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_core::Stream;
use futures_core::stream::BoxStream;
use futures_util::StreamExt;
use serde::Serialize;
use ulo::{AppHandle, BoxError, ExecutionRef, Ext, Extensions, Inputs, LookupError, Timer, Transport};
use ulo_transport::{CallError, Details, ExtractError, FromCall, IntoReply, IntoReplyError};

use crate::codec::Codec;
use crate::frame::Data;
use crate::link::Pattern;
use crate::queue::Drain;

/// The RPC transport's marker type, key `"rpc"`: the `T` in `Guard<Rpc>`, `Interceptor<Rpc>`,
/// `HandlerSpec<Rpc, _>` and [`FromCall<Rpc>`](FromCall).
///
/// Every call and every event runs in an execution of its own, whose context is [`RpcCx`] and
/// whose answer is a [`Reply`]. In an enhancer attribute, `rpc = ..` scopes an entry to RPC
/// handlers, as in `#[guards(rpc = ServiceTokenGuard)]`. The execution inputs [`CallHeaders`] and
/// [`LinkInfo`] are seeded into every call's execution, so a dependency resolved inside it can
/// read them.
pub struct Rpc;

impl Transport for Rpc {
    const KEY: &'static str = "rpc";

    type Cx = RpcCx;
    type Reply = Reply;

    fn inputs(d: &mut Inputs) {
        d.input::<CallHeaders>().input::<LinkInfo>();
    }
}

/// One call's or event's context: what a guard, an interceptor or an error handler receives as
/// `&RpcCx`, and what a handler takes as a `cx: RpcCx` parameter.
///
/// It carries the call's execution, the pattern the call named, its headers, the link it arrived
/// on, the app and the app's `Timer`. Cloning is cheap, and every clone is the same call.
#[derive(Clone)]
pub struct RpcCx {
    pub(crate) inner: Arc<CxInner>,
}

pub(crate) struct CxInner {
    pub(crate) exec: ExecutionRef,
    pub(crate) pattern: Pattern,
    pub(crate) headers: CallHeaders,
    pub(crate) link: LinkInfo,
    pub(crate) app: AppHandle,
    pub(crate) timer: Arc<dyn Timer>,
    /// The link's codec, which decodes the payload and encodes the reply.
    pub(crate) codec: Codec,
    /// Whether the reply reaches the caller: `false` for an event handler and for a call sent as
    /// `evt`, whose reply the dispatcher drops unwritten.
    pub(crate) answers: bool,
    /// The payload, taken once by the one parameter that consumes it.
    pub(crate) body: Mutex<Option<Body>>,
}

/// What a call carries as its payload: one `d`, or a streamed request's `in` items until
/// `in_end`, which closes the queue, held up to the server's `max_queued_items` and
/// `max_queued_bytes`.
pub(crate) enum Body {
    Data(Data),
    Stream(Drain<Data>),
}

impl RpcCx {
    pub(crate) fn new(inner: CxInner) -> Self {
        RpcCx { inner: Arc::new(inner) }
    }

    pub(crate) fn take_body(&self) -> Option<Body> {
        self.inner.body.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl RpcCx {
    /// The call's execution: its deadline, its cancellation and the dependencies resolved in it.
    pub fn exec(&self) -> &ExecutionRef {
        &self.inner.exec
    }

    /// The execution's extensions, where a guard or an interceptor leaves values for the handler.
    pub fn extensions(&self) -> &Extensions {
        self.inner.exec.extensions()
    }

    /// The extension `T` a guard or an interceptor wrote, as an `Ext<T>` parameter reads it.
    ///
    /// # Errors
    ///
    /// A [`LookupError`], `NotFound` when this execution holds no `T`.
    pub fn ext<T: Send + Sync + 'static>(&self) -> Result<Ext<T>, LookupError> {
        self.inner.exec.resolver().ext::<T>()
    }

    /// The pattern the call named.
    pub fn pattern(&self) -> &str {
        self.inner.pattern.as_str()
    }

    /// The headers the call carried.
    pub fn headers(&self) -> &CallHeaders {
        &self.inner.headers
    }

    /// The link the call arrived on.
    pub fn link(&self) -> &LinkInfo {
        &self.inner.link
    }

    /// The app serving the call.
    pub fn app(&self) -> &AppHandle {
        &self.inner.app
    }

    /// The app's `Timer`, which anything timed inside a reply reads.
    pub fn timer(&self) -> &Arc<dyn Timer> {
        &self.inner.timer
    }

    /// The link's codec, which decodes the call's payload and encodes its reply.
    pub fn codec(&self) -> Codec {
        self.inner.codec
    }

    /// `value` encoded by the link's codec as the call's one `res`, as a handler returning a
    /// `Serialize` value is answered: what an error handler claiming an error answers with a value
    /// of its own. `Reply::None` is the empty answer.
    ///
    /// ```
    /// # use ulo::BoxError;
    /// # use ulo_rpc::{Reply, RpcCx};
    /// # use ulo_transport::CallError;
    /// # #[derive(Debug)] struct OutOfStock { sku: String }
    /// # impl std::fmt::Display for OutOfStock { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("out of stock") } }
    /// # impl std::error::Error for OutOfStock {}
    /// # #[derive(serde::Serialize)] struct Backorder { sku: String }
    /// async fn handle(err: BoxError, cx: &RpcCx) -> Result<Reply, BoxError> {
    ///     match err.downcast_ref::<CallError>().and_then(|call| call.source_as::<OutOfStock>()) {
    ///         Some(out) => Ok(cx.reply(&Backorder { sku: out.sku.clone() })?),
    ///         None => Err(err),
    ///     }
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// An [`IntoReplyError`], which the caller reads as `Internal`: a value the codec refuses, and,
    /// on a call whose reply reaches its caller over a link whose codec is JSON, a value that
    /// writes raw bytes, `Bytes`, `Some(Bytes)` or `BytesMut` among them, carrying the reason
    /// `binary_unsupported`.
    pub fn reply<T: Serialize + ?Sized>(&self, value: &T) -> Result<Reply, IntoReplyError> {
        encode_reply(self.codec(), self.inner.answers, value).map(Reply::One)
    }

    /// `items` as the call's reply stream, as a handler returning a stream is answered: each `Ok`
    /// encoded by the link's codec and written as `item`, the end as `end`. An `Err` item, or an
    /// item the codec refuses, runs the matched handler's error handlers on the late path and ends
    /// the stream. A link carrying no streamed reply answers the call `unimplemented` with
    /// `reason: "shape_unsupported"`.
    pub fn reply_stream<S, U, E>(&self, items: S) -> Reply
    where
        S: Stream<Item = Result<U, E>> + Send + 'static,
        U: Serialize + Send + 'static,
        E: Into<CallError> + Send + 'static,
    {
        self.encoded_stream(items.map(|item| item.map_err(|err| BoxError::from(err.into()))))
    }

    /// A stream of values as `Reply::Many`, each `Ok` encoded by the link's codec; a value the codec
    /// refuses becomes an `Err` item of kind `Internal` holding the `IntoReplyError`.
    pub(crate) fn encoded_stream<S, U>(&self, items: S) -> Reply
    where
        S: Stream<Item = Result<U, BoxError>> + Send + 'static,
        U: Serialize + Send + 'static,
    {
        let codec = self.codec();
        let answers = self.inner.answers;
        let items: BoxStream<'static, Result<Data, BoxError>> = Box::pin(items.map(move |item| {
            item.and_then(|value| encode_reply(codec, answers, &value).map_err(|err| BoxError::from(CallError::from(err))))
        }));
        Reply::Many(items)
    }
}

/// `value` as a reply payload, refused where it writes raw bytes on a link whose codec carries none
/// and the reply reaches its caller; an event's value is dropped unwritten and not read. A handler
/// declaring a binary reply is refused at `prepare` there; this catches one that answers raw bytes
/// without declaring it.
fn encode_reply<T: Serialize + ?Sized>(codec: Codec, answers: bool, value: &T) -> Result<Data, IntoReplyError> {
    match codec.encode_checked(value) {
        Ok((_, true)) if answers && !codec.binary() => Err(IntoReplyError::new(
            "the reply writes raw bytes, which a JSON link carries only as an array of numbers; set `.codec(Codec::Cbor)` on the link",
        )
        .with_details(Details::new().with(crate::dispatch::reason("binary_unsupported")))),
        Ok((data, _)) => Ok(data),
        Err(err) => Err(IntoReplyError::new(err)),
    }
}

impl AsRef<ExecutionRef> for RpcCx {
    fn as_ref(&self) -> &ExecutionRef {
        &self.inner.exec
    }
}

/// The context as a handler parameter, `cx: RpcCx`, as `HttpCx` is on HTTP.
impl FromCall<Rpc> for RpcCx {
    async fn from_call(cx: &RpcCx) -> Result<Self, ExtractError> {
        Ok(cx.clone())
    }
}

/// An RPC call's answer: what a handler's return value becomes, what an interceptor's `next.run()`
/// returns, and what an error handler answers with in place of an error.
///
/// Most code never names it: a handler returns a `Serialize` value or a stream, and the attributes
/// convert it. An interceptor or an error handler builds one from a value with [`RpcCx::reply`] or
/// [`RpcCx::reply_stream`], which encode with the link's codec, and a hand-written handler answers
/// one directly.
///
/// An `Err` item of a `Many` stream goes to the matched handler's error handlers through
/// [`ulo::dispatch_late`] and is then written as an `err` frame, which ends the stream; the stream
/// is reported to stream-end hooks as cut off. Those hooks see a stream once the server writes it
/// as the call's reply: a stream an interceptor discards in favour of another answer reports
/// nothing.
pub enum Reply {
    /// No payload: an empty `res` for a call, and nothing for an event.
    None,
    /// One payload, already encoded by the link's codec, written as a `res` frame.
    One(Data),
    /// A streamed reply: each `Ok` payload written as an `item` frame, then `end`.
    Many(BoxStream<'static, Result<Data, BoxError>>),
}

/// A reply already built, an interceptor's or a hand-written one, answered as it stands.
impl IntoReply<Rpc> for Reply {
    fn into_reply(self, _cx: &RpcCx) -> Result<Reply, IntoReplyError> {
        Ok(self)
    }
}

/// A payload already encoded by the link's codec, answered as one `res`.
impl IntoReply<Rpc> for Data {
    fn into_reply(self, _cx: &RpcCx) -> Result<Reply, IntoReplyError> {
        Ok(Reply::One(self))
    }
}

impl fmt::Debug for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reply::None => f.write_str("Reply::None"),
            Reply::One(data) => f.debug_tuple("Reply::One").field(data).finish(),
            Reply::Many(_) => f.write_str("Reply::Many(..)"),
        }
    }
}

/// A call's headers: the frame's `h` on TCP, UDP and Redis, the broker's own message headers on
/// NATS, AMQP, MQTT and Kafka. A handler takes them as a `CallHeaders` parameter, a guard reads
/// them through [`RpcCx::headers`], and the client sets them with `.header(name, value)` on a call.
///
/// Names are kept as sent, in order, and a name may repeat. [`get`](Self::get) matches a name
/// exactly, case included; the framework's own reads of `deadline-ms`, `traceparent` and
/// `tracestate` ignore case.
///
/// `deadline-ms` is reserved: the client writes it from the call's bound, the time left in
/// milliseconds, and refuses a call whose caller set it. The server makes the first value under
/// that name the execution's deadline, and refuses a call whose value it cannot read `BadRequest`
/// with the reason `bad_deadline` before the handler runs. Both match the name without regard to
/// case, so `Deadline-Ms` is refused by the client and read by the server as `deadline-ms` is.
///
/// The W3C Trace Context headers are reserved per call. On a call made
/// `.within` an execution that carries a trace context, forwarded or its own, the client writes
/// `traceparent` from it and refuses a caller's, `BadRequest` with the reason `"reserved_header"`.
/// It writes `tracestate` too: a context the execution received is forwarded as it arrived, and a
/// caller's `tracestate` on that call is refused the same way, since only a participant may add an
/// entry; into a context a `TraceSource` originated, the caller's entries are merged, at the left,
/// as W3C Trace Context §3.5 has a vendor add its own. On a call with no `.within`, or within an
/// execution carrying no context, a `TraceMode::Off` app's among them, both are ordinary headers.
/// The server reads both into the execution's inbound context; a value it cannot read is ignored,
/// never refused, and the call runs with no context, as the specification has a recipient restart
/// the trace.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CallHeaders {
    pub(crate) entries: Vec<(String, String)>,
}

/// Names only: a call's headers carry bearer tokens, and `{:?}` of them lands in logs.
impl fmt::Debug for CallHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.entries.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("CallHeaders").field("names", &names).finish()
    }
}

impl CallHeaders {
    /// No headers.
    pub fn new() -> Self {
        CallHeaders::default()
    }

    /// The first value under `name`, matched exactly.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.entries.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    /// The first value under a name equal to `name` without regard to ASCII case.
    pub(crate) fn get_ignoring_case(&self, name: &str) -> Option<&str> {
        self.entries.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    /// Appends `value` under `name`, keeping any value already under it.
    pub fn insert(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.entries.push((name.into(), value.into()));
    }

    /// Every `(name, value)` pair, in the order received or inserted.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.entries.iter().map(|(key, value)| (key.as_str(), value.as_str()))
    }

    /// The number of `(name, value)` pairs, a repeated name counted once per value.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether there are no headers.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `deadline-ms`, the remaining time in milliseconds: `Ok(None)` when the header is absent,
    /// and `Err` with the value as sent when it is not a whole number of milliseconds a `u64`
    /// holds, an empty, negative or overflowing value among them.
    pub(crate) fn deadline(&self) -> Result<Option<Duration>, &str> {
        let Some(value) = self.get_ignoring_case("deadline-ms") else { return Ok(None) };
        value.trim().parse::<u64>().map(|millis| Some(Duration::from_millis(millis))).map_err(|_| value)
    }
}

impl FromCall<Rpc> for CallHeaders {
    async fn from_call(cx: &RpcCx) -> Result<Self, ExtractError> {
        Ok(cx.inner.headers.clone())
    }
}

/// The link a call arrived on, read with [`RpcCx::link`] and seeded into the execution as an
/// input: its name, which on a broker is also the OpenTelemetry `messaging.system` value, and the
/// caller's address on TCP and UDP, events included.
#[derive(Clone, Debug)]
pub struct LinkInfo {
    pub(crate) name: &'static str,
    pub(crate) peer: Option<SocketAddr>,
}

impl LinkInfo {
    /// `Link::NAME`: `tcp`, `udp`, `nats`, `redis`, `rabbitmq`, `mqtt`, `kafka`.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The caller's address on TCP and UDP; `None` on a broker.
    pub fn peer(&self) -> Option<SocketAddr> {
        self.peer
    }
}

/// The source of the `Unavailable` error a request raises when it names a pattern no handler on
/// the server takes. On TCP and UDP a caller can name any pattern. A broker link delivers what the
/// server subscribed to, and the server routes by the exact pattern, so on NATS and MQTT a handler
/// pattern holding a wildcard subscribes to subjects or topics that then reach no handler.
///
/// The global error handlers receive the error; unclaimed, it is answered as an `err` frame with
/// the reason `pattern_unhandled`. An error handler tells it from a handler's own `Unavailable`
/// with `err.downcast_ref::<CallError>().and_then(|call| call.source_as::<NoHandler>())`.
#[derive(Debug)]
pub struct NoHandler {
    pub(crate) pattern: String,
}

const _: () = assert!(size_of::<NoHandler>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl NoHandler {
    pub(crate) fn new(pattern: &str) -> Self {
        NoHandler { pattern: pattern.to_owned() }
    }

    /// The pattern the request named.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }
}

impl fmt::Display for NoHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no handler for pattern `{}`", self.pattern)
    }
}

impl std::error::Error for NoHandler {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_headers_debug_output_carries_names_and_no_value() {
        let mut headers = CallHeaders::new();
        headers.insert("authorization", "Bearer s3cr3t");
        headers.insert("x-tenant", "acme");
        let text = format!("{headers:?}");
        assert!(!text.contains("s3cr3t") && !text.contains("acme"), "a value appears in {text}");
        assert!(text.contains("authorization") && text.contains("x-tenant"), "the names are kept: {text}");
    }
}
