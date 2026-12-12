//! Support for the code `ulo-ws-macros` generates: `#[gateway(..)]`'s hook probes and
//! `#[message]`'s reply probe. Not part of the public API: names and shapes here change with the
//! macros.

use std::any::TypeId;
use std::cell::Cell;
use std::future::Future;
use std::marker::PhantomData;

use futures_core::Stream;
use futures_util::StreamExt;
use serde::Serialize;
use ulo::{BoxError, Mount, Shape, Transport};
use ulo_transport::{CallError, ErrorKind, IntoReply};

/// `ulo-transport`, which `#[gateway(..)]` names for `Count::Max` when a limit is an integer
/// literal.
pub use ulo_transport as transport;

use crate::gateway::{AfterInit, ConnectHandler, Gateway, OnConnect, OnDisconnect};
use crate::handler::GatewayHooks;
use crate::transport::{Reply, Ws, WsCx};

/// `(&&HookProbe::<Self>::new()).__ulo_on_connect(hooks)` and its two siblings:
/// `hooks.on_connect()` where the gateway type implements the hook's trait, `hooks` unchanged
/// otherwise. Every probe method here is named `__ulo_*`, so it does not meet a user trait's
/// method of a common name at the call (`ulo::__private`).
pub struct HookProbe<G>(PhantomData<fn() -> G>);

impl<G> HookProbe<G> {
    /// The probe `#[gateway(..)]`'s `mount_gateway` calls the three hook methods on.
    pub fn new() -> Self {
        HookProbe(PhantomData)
    }
}

impl<G> Default for HookProbe<G> {
    fn default() -> Self {
        HookProbe::new()
    }
}

/// The `OnConnect` probe's arm for a gateway implementing it: adds the hook.
pub trait ViaOnConnect<G> {
    fn __ulo_on_connect(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G>;
}

impl<G: OnConnect> ViaOnConnect<G> for &HookProbe<G> {
    fn __ulo_on_connect(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G> {
        hooks.on_connect()
    }
}

/// The `OnConnect` probe's fallback arm: leaves the hooks unchanged.
pub trait NoOnConnect<G> {
    fn __ulo_on_connect(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G>;
}

impl<G> NoOnConnect<G> for HookProbe<G> {
    fn __ulo_on_connect(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G> {
        hooks
    }
}

/// The `OnDisconnect` probe's arm for a gateway implementing it: adds the hook.
pub trait ViaOnDisconnect<G> {
    fn __ulo_on_disconnect(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G>;
}

impl<G: OnDisconnect> ViaOnDisconnect<G> for &HookProbe<G> {
    fn __ulo_on_disconnect(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G> {
        hooks.on_disconnect()
    }
}

/// The `OnDisconnect` probe's fallback arm: leaves the hooks unchanged.
pub trait NoOnDisconnect<G> {
    fn __ulo_on_disconnect(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G>;
}

impl<G> NoOnDisconnect<G> for HookProbe<G> {
    fn __ulo_on_disconnect(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G> {
        hooks
    }
}

/// The `AfterInit` probe's arm for a gateway implementing it: adds the hook.
pub trait ViaAfterInit<G> {
    fn __ulo_after_init(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G>;
}

impl<G: AfterInit> ViaAfterInit<G> for &HookProbe<G> {
    fn __ulo_after_init(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G> {
        hooks.after_init()
    }
}

/// The `AfterInit` probe's fallback arm: leaves the hooks unchanged.
pub trait NoAfterInit<G> {
    fn __ulo_after_init(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G>;
}

impl<G> NoAfterInit<G> for HookProbe<G> {
    fn __ulo_after_init(&self, hooks: GatewayHooks<G>) -> GatewayHooks<G> {
        hooks
    }
}

/// The `Mount::once` key of a hand-written gateway's connect handler, apart from the gateway
/// type's own key, which a `#[message]` mount function spends on `mount_gateway`.
pub struct HandWritten<G>(PhantomData<fn() -> G>);

/// What `Gateway::mount` runs once per controller type, through `Mount::once::<HandWritten<G>>`.
pub fn mount_hand_written<G: Gateway>(m: &mut Mount<'_>) {
    crate::gateway::mount::<G>(m, ConnectHandler::hand_written::<G>());
}

/// The paths `#[message]` gives `ulo-handler-codegen` for its generated call: `Param` and
/// `controller` as `ulo-transport` writes them, and the WebSocket reply probe in place of
/// `ulo-transport`'s, which reaches only `IntoReply` types.
pub mod reply {
    /// The names `ulo-handler-codegen` reaches under `<transport>::__private`.
    pub mod __private {
        pub use crate::__private::{IntoReplyProbe, ViaBoxError, ViaCallError, ViaRefused, ViaValue};
        pub use ulo_transport::__private::{Param, ViaCall, ViaContainer, controller};
    }
}

/// The value-side marker of an [`Answer`] that is an `IntoReply<Ws>` type: `Frame`, `Reply`.
pub enum ViaReply {}
/// The value-side marker of an [`Answer`] that is a stream of `Result<T: Serialize, E>`.
pub enum ViaStream {}
/// The value-side marker of an [`Answer`] that is a `T: Serialize`, `()` included.
pub enum ViaSerde {}

/// What a message handler may answer with, besides the `Result` around it: `()`, any
/// `T: Serialize`, a `Frame` or `Reply`, and a stream of `Result<T, E>` with `T: Serialize` and
/// `E: Into<CallError>`. Read by the reply probe `#[message]` generates.
///
/// `IntoReply<Ws>` cannot carry the serializable values and the streams itself: a blanket
/// `impl<T: Serialize> IntoReply<Ws> for T` is refused by the orphan rule, `T` being an uncovered
/// type parameter ahead of the local `Ws` (E0210), and the stream and serde blankets would
/// overlap besides (E0119). The marker `M` keeps the three blankets apart as three traits, and the
/// reply probe infers it from the one whose where-clauses the concrete value meets, as `Param<T, M>`
/// infers `ViaCall` or `ViaContainer`. A type that is both a stream and serializable is ambiguous
/// at the handler, a compile error there.
pub trait Answer<M>: Send + 'static {
    /// The handler's value as the message's reply.
    fn answer(self, cx: &WsCx) -> Result<Reply, BoxError>;
}

impl<V: IntoReply<Ws>> Answer<ViaReply> for V {
    fn answer(self, cx: &WsCx) -> Result<Reply, BoxError> {
        self.into_reply(cx).map_err(|err| BoxError::from(CallError::from(err)))
    }
}

/// Each item encoded by the gateway's codec; an `Err` item becomes the late path's error, and an
/// item that does not encode an internal one.
impl<S, T, E> Answer<ViaStream> for S
where
    S: Stream<Item = Result<T, E>> + Send + 'static,
    T: Serialize + Send + 'static,
    E: Into<CallError> + Send + 'static,
{
    fn answer(self, cx: &WsCx) -> Result<Reply, BoxError> {
        let codec = cx.conn().inner.gateway.settings().codec;
        let frames = self.map(move |item| match item {
            Ok(value) => codec.encode(&value).map_err(|err| BoxError::from(encode_failure(err))),
            Err(err) => {
                let err: CallError = err.into();
                Err(BoxError::from(err))
            }
        });
        Ok(Reply::Many(Box::pin(frames)))
    }
}

/// `()` is no answer, `Reply::None`; any other value is encoded by the gateway's codec.
impl<T: Serialize + Send + 'static> Answer<ViaSerde> for T {
    fn answer(self, cx: &WsCx) -> Result<Reply, BoxError> {
        if TypeId::of::<T>() == TypeId::of::<()>() {
            return Ok(Reply::None);
        }
        let codec = cx.conn().inner.gateway.settings().codec;
        codec.encode(&self).map(Reply::One).map_err(|err| BoxError::from(encode_failure(err)))
    }
}

fn encode_failure(err: BoxError) -> CallError {
    CallError::new(ErrorKind::Internal, "internal error").with_source(err)
}

/// The WebSocket reply probe, the shape of `ulo-transport`'s with [`Answer`] on the value side:
/// `(&&&IntoReplyProbe::<Ws, _>::new(out)).__ulo_into_reply(&cx)`. Method lookup tries four arms
/// in the order `ulo-transport`'s probe documents: `Result<V, E: Into<CallError>>`, then
/// `Result<V, E: Into<BoxError>>`, then any other `Result<V, E>`, which is refused, then any `V`.
/// Each arm's trait carries the value marker `M`, inferred from `V: Answer<M>`.
pub struct IntoReplyProbe<T, V> {
    value: Cell<Option<V>>,
    _t: PhantomData<fn() -> T>,
}

impl<T, V> IntoReplyProbe<T, V> {
    /// The probe around a handler's returned value.
    pub fn new(value: V) -> Self {
        IntoReplyProbe { value: Cell::new(Some(value)), _t: PhantomData }
    }

    /// The value, once; a second call is answered as an internal error rather than a panic.
    fn take(&self) -> Result<V, BoxError> {
        self.value.take().ok_or_else(|| BoxError::from(CallError::new(ErrorKind::Internal, "internal error")))
    }
}

/// The reply probe's first arm: `Result<V, E>` with `E: Into<CallError>`.
pub trait ViaCallError<M> {
    fn __ulo_into_reply(&self, cx: &<Ws as Transport>::Cx) -> Result<Reply, BoxError>;
}

/// The reply probe's second arm: `Result<V, E>` with `E: Into<BoxError>`.
pub trait ViaBoxError<M> {
    fn __ulo_into_reply(&self, cx: &<Ws as Transport>::Cx) -> Result<Reply, BoxError>;
}

/// The reply probe's last arm: any `V: Answer<M>`.
pub trait ViaValue<M> {
    fn __ulo_into_reply(&self, cx: &<Ws as Transport>::Cx) -> Result<Reply, BoxError>;
}

impl<V: Answer<M>, E: Into<CallError>, M> ViaCallError<M> for &&IntoReplyProbe<Ws, Result<V, E>> {
    fn __ulo_into_reply(&self, cx: &WsCx) -> Result<Reply, BoxError> {
        match self.take()? {
            Ok(value) => value.answer(cx),
            Err(err) => {
                let err: CallError = err.into();
                Err(BoxError::from(err))
            }
        }
    }
}

impl<V: Answer<M>, E: Into<BoxError>, M> ViaBoxError<M> for &&&IntoReplyProbe<Ws, Result<V, E>> {
    fn __ulo_into_reply(&self, cx: &WsCx) -> Result<Reply, BoxError> {
        match self.take()? {
            Ok(value) => value.answer(cx),
            Err(err) => Err(err.into()),
        }
    }
}

/// The reply probe's refusal arm: `Result<V, E>` whose `E` meets neither error arm. It ranks
/// below both and above [`ViaValue`], which a `Serialize` `Result` would otherwise reach and
/// answer as data. Calling it fails on `E: ErrSide`, which nothing satisfies.
pub trait ViaRefused<M, E> {
    fn __ulo_into_reply(&self, cx: &<Ws as Transport>::Cx) -> Result<Reply, BoxError>
    where
        E: ulo_transport::__private::ErrSide;
}

impl<V: Answer<M>, E, M> ViaRefused<M, E> for &IntoReplyProbe<Ws, Result<V, E>> {
    fn __ulo_into_reply(&self, _cx: &WsCx) -> Result<Reply, BoxError>
    where
        E: ulo_transport::__private::ErrSide,
    {
        unreachable!("`E: ErrSide` is satisfied by no type")
    }
}

impl<V: Answer<M>, M> ViaValue<M> for IntoReplyProbe<Ws, V> {
    fn __ulo_into_reply(&self, cx: &WsCx) -> Result<Reply, BoxError> {
        self.take()?.answer(cx)
    }
}

/// `(&&&ReplyShapeProbe::of(&|| async { .. })).__ulo_streams()`: whether a handler's output is a
/// stream, read off the type the handler returns rather than its spelling, so a stream behind a
/// type alias and an opaque `impl Stream` count alike. `#[message]` sets the handler's
/// [`Shape`](ulo::Shape) from it, which the gateway table reads to refuse a message without an
/// `id` to a streaming handler before the handler runs.
///
/// The attribute writes, in the mount function, a closure that is never called, whose future
/// calls the handler with the receiver and each parameter bound to `unreachable!()`:
///
/// ```text
/// let __ulo_reply = ReplyShapeProbe::of(&|| async move {
///     let __ulo_this: &Self = unreachable!();
///     let __ulo_arg0: Payload<Query> = unreachable!();
///     Self::watch(__ulo_this, __ulo_arg0).await
/// });
/// ```
///
/// [`of`](Self::of) names the future's output `R`, and three arms ranked by autoref read it: a
/// `Result` whose `Ok` side is a stream on `&&ReplyShapeProbe`, a stream on `&ReplyShapeProbe`,
/// any other output on `ReplyShapeProbe`. A handler answering a `Reply` it builds with
/// [`WsCx::reply_stream`] reads as no stream.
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

/// The first-ranked arm of the reply-shape probe: a `Result` whose `Ok` side is a stream.
pub trait StreamsInResult {
    fn __ulo_streams(&self) -> bool;
}

impl<S: Stream, E> StreamsInResult for &&ReplyShapeProbe<Result<S, E>> {
    fn __ulo_streams(&self) -> bool {
        true
    }
}

/// The second-ranked arm of the reply-shape probe: a bare stream.
pub trait StreamsBare {
    fn __ulo_streams(&self) -> bool;
}

impl<S: Stream> StreamsBare for &ReplyShapeProbe<S> {
    fn __ulo_streams(&self) -> bool {
        true
    }
}

/// The fallback arm of the reply-shape probe: any output that is no stream.
pub trait StreamsNot {
    fn __ulo_streams(&self) -> bool;
}

impl<R> StreamsNot for ReplyShapeProbe<R> {
    fn __ulo_streams(&self) -> bool {
        false
    }
}

/// The shape `#[message]` declares: [`Shape::ServerStreaming`] for a handler whose output is a
/// stream, [`Shape::Unary`] otherwise.
pub fn shape(streams: bool) -> Shape {
    if streams { Shape::ServerStreaming } else { Shape::Unary }
}
