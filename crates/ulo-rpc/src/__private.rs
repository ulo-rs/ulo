//! Support for the code `ulo-rpc-macros` generates. Not part of the public API: names and shapes
//! here change with the macros.
//!
//! The attributes build their `ulo_handler_codegen::Paths` with `transport: ::ulo_rpc`, so the
//! generated call names `::ulo_rpc::__private::{Param, controller}`, re-exported below from
//! `ulo-transport`, and this module's own reply probe in place of `ulo-transport`'s. A handler
//! returning a bare `Invoice` or an `impl Stream` cannot go through `ulo-transport`'s probe: its
//! value arm asks `V: IntoReply<Rpc>`, and `impl<V: Serialize> IntoReply<Rpc> for V` is refused
//! by the orphan rule (E0210, an uncovered `V` before the local `Rpc`) before any overlap with
//! `()` or a stream could be (E0119).

use std::any::TypeId;
use std::cell::Cell;
use std::future::Future;
use std::marker::PhantomData;

use futures_core::Stream;
use futures_util::StreamExt;
use bytes::Bytes;
use serde::Serialize;
use ulo::{BoxError, Shape};
use ulo_transport::{CallError, ErrorKind, IntoReply};

/// `ulo-transport`, which the generated code reaches through `ulo_rpc` so an application needs no
/// dependency of its own on it.
pub use ulo_transport as transport;
/// The notes each parameter records, read by [`noted`] and [`streams_request`].
pub use ulo_transport::ParamNotes;
/// The parameter extraction and controller lookup the generated call names.
pub use ulo_transport::__private::{Param, ViaCall, ViaContainer, controller};

use crate::extract::StreamedRequest;
use crate::frame::PayloadKind;
use crate::handler::RpcHandler;
use crate::transport::{Reply, Rpc, RpcCx};

/// The shape a handler's signature declares: `streams_request` from its parameters' notes
/// ([`streams_request`]), `streams_reply` from the [`ReplyShapeProbe`] over its output.
pub fn shape(streams_request: bool, streams_reply: bool) -> Shape {
    match (streams_request, streams_reply) {
        (false, false) => Shape::Unary,
        (false, true) => Shape::ServerStreaming,
        (true, false) => Shape::ClientStreaming,
        (true, true) => Shape::Bidi,
    }
}

/// `(&&&ReplyShapeProbe::of(&|| async { .. })).__ulo_streams()`: whether a handler's output
/// streams its reply, read off the type the handler returns rather than its spelling, so a stream
/// behind a type alias and an opaque `impl Stream` count alike.
///
/// The attribute writes, in the mount function, a closure that is never called, whose future
/// calls the handler with the receiver and each parameter bound to `unreachable!()`:
///
/// ```text
/// let __ulo_reply = ReplyShapeProbe::of(&|| async move {
///     let __ulo_this: &Self = unreachable!();
///     let __ulo_arg0: Payload<Order> = unreachable!();
///     Self::create(__ulo_this, __ulo_arg0).await
/// });
/// ```
///
/// [`of`](Self::of) names the future's output `R`, and three arms ranked by autoref read it: a
/// `Result` whose `Ok` side is a stream on `&&ReplyShapeProbe`, a stream on `&ReplyShapeProbe`,
/// any other output on `ReplyShapeProbe`. `#[event]` reads the same probe through
/// `__ulo_event_reply`, whose two stream arms answer [`StreamedReplyOnEvent`], refused by
/// `let (): ()` with E0308 at the return type.
pub struct ReplyShapeProbe<R>(PhantomData<fn() -> R>);

impl<R> ReplyShapeProbe<R> {
    /// The probe for the output of the future `_call` returns; `_call` is never run.
    pub fn of<F, Fut>(_call: &F) -> Self
    where
        F: Fn() -> Fut,
        Fut: Future<Output = R>,
    {
        ReplyShapeProbe(PhantomData)
    }
}

/// What `#[event]`'s probe answers for a handler whose output is a stream: an event is answered by
/// nothing, and a streamed reply is `#[message]`'s.
pub struct StreamedReplyOnEvent {
    _private: (),
}

/// The first-ranked arm of the reply-shape probe: a `Result` whose `Ok` side is a stream.
pub trait StreamsInResult {
    /// `true`: the output streams its reply.
    fn __ulo_streams(&self) -> bool;
    /// A [`StreamedReplyOnEvent`], which `#[event]`'s `let (): ()` refuses.
    fn __ulo_event_reply(&self) -> StreamedReplyOnEvent;
}

impl<S: Stream, E> StreamsInResult for &&ReplyShapeProbe<Result<S, E>> {
    fn __ulo_streams(&self) -> bool {
        true
    }

    fn __ulo_event_reply(&self) -> StreamedReplyOnEvent {
        StreamedReplyOnEvent { _private: () }
    }
}

/// The second-ranked arm of the reply-shape probe: a bare stream.
pub trait StreamsBare {
    /// `true`: the output streams its reply.
    fn __ulo_streams(&self) -> bool;
    /// A [`StreamedReplyOnEvent`], which `#[event]`'s `let (): ()` refuses.
    fn __ulo_event_reply(&self) -> StreamedReplyOnEvent;
}

impl<S: Stream> StreamsBare for &ReplyShapeProbe<S> {
    fn __ulo_streams(&self) -> bool {
        true
    }

    fn __ulo_event_reply(&self) -> StreamedReplyOnEvent {
        StreamedReplyOnEvent { _private: () }
    }
}

/// The fallback arm of the reply-shape probe: any output that is no stream.
pub trait StreamsNot {
    /// `false`: the output does not stream.
    fn __ulo_streams(&self) -> bool;
    /// `()`, which `#[event]`'s `let (): ()` accepts.
    fn __ulo_event_reply(&self);
}

impl<R> StreamsNot for ReplyShapeProbe<R> {
    fn __ulo_streams(&self) -> bool {
        false
    }

    fn __ulo_event_reply(&self) {}
}

/// `(&&__ulo_reply).__ulo_binary_value()`: whether a handler's output, its `Result` unwrapped, is
/// `Bytes`, read at the type the handler returns. `Result<V, E>` on `&ReplyShapeProbe`, any other
/// output on `ReplyShapeProbe`. A `Result` whose `Ok` side is a stream is read by
/// [`BinaryStreamInResult`] instead; `Option<Bytes>` and a user type holding `Bytes` are read as not
/// binary here, as `Payload<Option<Bytes>>` is on the request side; on a JSON link `RpcCx::reply`
/// refuses one that writes raw bytes.
pub trait BinaryValueInResult {
    /// Whether the `Ok` side is `Bytes`.
    fn __ulo_binary_value(&self) -> bool;
}

impl<V: 'static, E> BinaryValueInResult for &ReplyShapeProbe<Result<V, E>> {
    fn __ulo_binary_value(&self) -> bool {
        TypeId::of::<V>() == TypeId::of::<Bytes>()
    }
}

/// The fallback arm of the binary-value probe: an output that is not a `Result`.
pub trait BinaryValueBare {
    /// Whether the output is `Bytes`.
    fn __ulo_binary_value(&self) -> bool;
}

impl<R: 'static> BinaryValueBare for ReplyShapeProbe<R> {
    fn __ulo_binary_value(&self) -> bool {
        TypeId::of::<R>() == TypeId::of::<Bytes>()
    }
}

/// `(&&&__ulo_reply).__ulo_binary_stream()`: whether a handler's output is a stream of `Bytes`
/// items, bare or behind a `Result`, ranked as [`StreamsInResult`] ranks them.
pub trait BinaryStreamInResult {
    /// Whether the `Ok` side is a stream of `Bytes` items.
    fn __ulo_binary_stream(&self) -> bool;
}

impl<S, U: 'static, E, E2> BinaryStreamInResult for &&ReplyShapeProbe<Result<S, E>>
where
    S: Stream<Item = Result<U, E2>>,
{
    fn __ulo_binary_stream(&self) -> bool {
        TypeId::of::<U>() == TypeId::of::<Bytes>()
    }
}

/// The second-ranked arm of the binary-stream probe: a bare stream.
pub trait BinaryStreamBare {
    /// Whether the output is a stream of `Bytes` items.
    fn __ulo_binary_stream(&self) -> bool;
}

impl<S, U: 'static, E2> BinaryStreamBare for &ReplyShapeProbe<S>
where
    S: Stream<Item = Result<U, E2>>,
{
    fn __ulo_binary_stream(&self) -> bool {
        TypeId::of::<U>() == TypeId::of::<Bytes>()
    }
}

/// The fallback arm of the binary-stream probe: any output that is no stream.
pub trait BinaryStreamNot {
    /// `false`: the output is no stream.
    fn __ulo_binary_stream(&self) -> bool;
}

impl<R> BinaryStreamNot for ReplyShapeProbe<R> {
    fn __ulo_binary_stream(&self) -> bool {
        false
    }
}

/// The reply probe the generated call names:
/// `(&&&IntoReplyProbe::<Rpc, _>::new(out)).__ulo_into_reply(&cx)`, with `ViaCallError`,
/// `ViaBoxError`, `ViaRefused` and `ViaValue` imported anonymously.
///
/// The four arms rank the error side by autoref as `ulo-transport`'s do: `Result<V, E>` with
/// `E: Into<CallError>` on `&&IntoReplyProbe`, `Result<V, E>` with `E: Into<BoxError>` on
/// `&&&IntoReplyProbe`, any other `Result<V, E>`, refused, on `&IntoReplyProbe`, any answer on
/// `IntoReplyProbe`. The value side is an [`Answer`], whose
/// marker `M` the call infers from the one impl that applies, as `Param<T, M>` does for a
/// parameter: a reply already built or a user's own `IntoReply<Rpc>`, a stream of `Result` items,
/// or any `Serialize` value.
pub struct IntoReplyProbe<T, V> {
    value: Cell<Option<V>>,
    _t: PhantomData<fn() -> T>,
}

impl<T, V> IntoReplyProbe<T, V> {
    /// The probe over a handler's output `value`.
    pub fn new(value: V) -> Self {
        IntoReplyProbe { value: Cell::new(Some(value)), _t: PhantomData }
    }

    /// The value, once. The generated code converts each probe once; a second call is answered
    /// as an internal error rather than a panic.
    fn take(&self) -> Result<V, BoxError> {
        self.value.take().ok_or_else(|| BoxError::from(CallError::new(ErrorKind::Internal, "internal error")))
    }
}

/// The first-ranked arm of the reply probe: `Result<V, E>` with `E: Into<CallError>`, which keeps a
/// classified error's kind.
pub trait ViaCallError<M> {
    /// The handler's output as the call's reply, an `Err` as a [`CallError`] keeping its kind.
    fn __ulo_into_reply(&self, cx: &RpcCx) -> Result<Reply, BoxError>;
}

/// The second-ranked arm of the reply probe: `Result<V, E>` with `E: Into<BoxError>`.
pub trait ViaBoxError<M> {
    /// The handler's output as the call's reply, an `Err` boxed as it stands.
    fn __ulo_into_reply(&self, cx: &RpcCx) -> Result<Reply, BoxError>;
}

/// The fallback arm of the reply probe: an output that is not a `Result`.
pub trait ViaValue<M> {
    /// The handler's output as the call's reply.
    fn __ulo_into_reply(&self, cx: &RpcCx) -> Result<Reply, BoxError>;
}

impl<V: Answer<M>, E: Into<CallError>, M> ViaCallError<M> for &&IntoReplyProbe<Rpc, Result<V, E>> {
    fn __ulo_into_reply(&self, cx: &RpcCx) -> Result<Reply, BoxError> {
        match self.take()? {
            Ok(value) => value.answer(cx),
            Err(err) => {
                let err: CallError = err.into();
                Err(BoxError::from(err))
            }
        }
    }
}

impl<V: Answer<M>, E: Into<BoxError>, M> ViaBoxError<M> for &&&IntoReplyProbe<Rpc, Result<V, E>> {
    fn __ulo_into_reply(&self, cx: &RpcCx) -> Result<Reply, BoxError> {
        match self.take()? {
            Ok(value) => value.answer(cx),
            Err(err) => Err(err.into()),
        }
    }
}

/// The refusal arm of the reply probe: `Result<V, E>` whose `E` meets neither error arm. It
/// ranks below both and above [`ViaValue`], which a `Serialize` `Result` would otherwise reach
/// and answer as data. Calling it fails on `E: ErrSide`, which nothing satisfies.
pub trait ViaRefused<M, E> {
    /// Never callable: the `E: ErrSide` bound is met by no type, so the call fails to compile.
    fn __ulo_into_reply(&self, cx: &RpcCx) -> Result<Reply, BoxError>
    where
        E: ulo_transport::__private::ErrSide;
}

impl<V: Answer<M>, E, M> ViaRefused<M, E> for &IntoReplyProbe<Rpc, Result<V, E>> {
    fn __ulo_into_reply(&self, _cx: &RpcCx) -> Result<Reply, BoxError>
    where
        E: ulo_transport::__private::ErrSide,
    {
        unreachable!("`E: ErrSide` is satisfied by no type")
    }
}

impl<V: Answer<M>, M> ViaValue<M> for IntoReplyProbe<Rpc, V> {
    fn __ulo_into_reply(&self, cx: &RpcCx) -> Result<Reply, BoxError> {
        self.take()?.answer(cx)
    }
}

/// A handler's answer once its `Result`, if any, is unwrapped. The markers are disjoint at every
/// type that implements one impl only; a type implementing two, a user's `IntoReply<Rpc>` type that
/// is also `Serialize`, or a named stream type that is also `Serialize`, is ambiguous and fails
/// to compile asking for a type annotation. `()` takes `AsData` and is answered as no payload.
pub trait Answer<M>: Send + 'static {
    /// The answer as the call's [`Reply`], encoded with `cx`'s codec.
    fn answer(self, cx: &RpcCx) -> Result<Reply, BoxError>;
}

/// The marker of a reply already built: `Reply`, `Data`, or a user's own `IntoReply<Rpc>`.
pub enum AsReply {}

/// The marker of a `Serialize` value, encoded by the link's codec as one `res`.
pub enum AsData {}

/// The marker of a stream of `Result` items, each `Ok` written as `item`, its error side ranked
/// by [`ItemError`]'s marker `M`.
pub struct AsStream<M>(PhantomData<M>);

impl<V: IntoReply<Rpc>> Answer<AsReply> for V {
    fn answer(self, cx: &RpcCx) -> Result<Reply, BoxError> {
        <V as IntoReply<Rpc>>::into_reply(self, cx).map_err(|err| BoxError::from(CallError::from(err)))
    }
}

impl<V: Serialize + Send + 'static> Answer<AsData> for V {
    fn answer(self, cx: &RpcCx) -> Result<Reply, BoxError> {
        // `()` is `Serialize`, so it cannot have an `AsReply` impl of its own without making
        // every `()` answer ambiguous; it is told apart here instead.
        if TypeId::of::<V>() == TypeId::of::<()>() {
            return Ok(Reply::None);
        }
        cx.reply(&self).map_err(|err| BoxError::from(CallError::from(err)))
    }
}

impl<S, U, E, M> Answer<AsStream<M>> for S
where
    S: Stream<Item = Result<U, E>> + Send + 'static,
    U: Serialize + Send + 'static,
    E: ItemError<M>,
    M: 'static,
{
    fn answer(self, cx: &RpcCx) -> Result<Reply, BoxError> {
        Ok(cx.encoded_stream(self.map(|item| item.map_err(ItemError::into_boxed))))
    }
}

/// A stream item's error side: anything `Into<CallError>`, so a domain error keeps its kind on the
/// late path, or a `BoxError` as it stands. The two are disjoint, a `BoxError` being no
/// `Classify` error.
pub trait ItemError<M>: Send + 'static {
    /// The error as the stream's `Err` item carries it.
    fn into_boxed(self) -> BoxError;
}

/// The marker of a stream item error that converts into a `CallError`.
pub enum ItemCall {}

/// The marker of a stream item error that is a `BoxError` already.
pub enum ItemBoxed {}

impl<E: Into<CallError> + Send + 'static> ItemError<ItemCall> for E {
    fn into_boxed(self) -> BoxError {
        let err: CallError = self.into();
        BoxError::from(err)
    }
}

impl ItemError<ItemBoxed> for BoxError {
    fn into_boxed(self) -> BoxError {
        self
    }
}

/// `handler` reading a binary payload when a parameter noted [`PayloadKind::Binary`], `Bytes`,
/// `Payload<Bytes>` or `Inbound<Bytes>`, and as built otherwise: what the attributes write around
/// the handler value, `notes` collected by `ulo_handler_codegen::emit::notes`.
pub fn noted(handler: RpcHandler, notes: &ParamNotes) -> RpcHandler {
    if notes.of::<PayloadKind>().any(|kind| *kind == PayloadKind::Binary) { handler.payload(PayloadKind::Binary) } else { handler }
}

/// `handler` answering with a binary payload when `binary` holds, the reply side of [`noted`]:
/// what the attributes write around a `#[message]` handler, `binary` read off the reply probe.
pub fn replying(handler: RpcHandler, binary: bool) -> RpcHandler {
    if binary { handler.reply_payload(PayloadKind::Binary) } else { handler }
}

/// Whether a parameter noted a streamed request, an `Inbound<T>`: the request side of [`shape`].
pub fn streams_request(notes: &ParamNotes) -> bool {
    notes.of::<StreamedRequest>().next().is_some()
}
