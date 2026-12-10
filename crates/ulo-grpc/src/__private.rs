//! Support for the code `ulo-grpc-macros` and `ulo-build` generate. Not part of the public API:
//! names and shapes here change with the generators.
//!
//! `#[method(Marker)]` writes, beside the handler, a hidden method taking the same parameters that
//! calls the handler and turns its output into an [`Answer`] through [`ReplyProbe`]. The
//! `ulo-handler-codegen` call then reads that hidden method, whose `Result<Answer, BoxError>` is
//! an `IntoReply<Grpc>` answer. The detour exists because a handler answers a prost message or a
//! stream of them, and neither can implement `IntoReply<Grpc>`: a blanket impl in this crate over a
//! foreign trait is refused by the orphan rule, and a message `ulo-build` wrote cannot cover `()`
//! or a `prost_types` message.
//!
//! The hidden method also carries the compile-time checks of the handler against its marker: each
//! body-consuming parameter's message type and shape through [`ParamProbe`], and the reply's
//! message type and shape through [`ReplyProbe`]. A mismatch leaves
//! [`ParamCheck::__ulo_matches`] or [`Checked::__ulo_checked`] uncallable, an E0599 whose type
//! spells what the handler declares beside what the marker requires:
//! `Checked<(Shaped<true>, UserEvent), (Shaped<false>, User)>` is a stream of `UserEvent`
//! returned for a unary method replying `User`.

use std::cell::Cell;
use std::marker::PhantomData;

use ulo::{BoxError, Shape};
use ulo_transport::{CallError, ErrorKind, IntoReply, IntoReplyError};

/// `ulo-transport`, under the path the code `ulo-handler-codegen` writes names it by,
/// `::ulo_grpc::__private::transport`.
pub use ulo_transport as transport;

/// The codec every client `ulo-build` writes names, as `codec_path`.
pub use tonic_prost::ProstCodec;

use crate::extract::{Message, Request, Streaming};
use crate::method::Method;
use crate::transport::{Grpc, GrpcCx, IntoGrpcReply, IntoGrpcStream, Reply};

/// A compile-time check of a handler's message and reply types against its marker: the bounds
/// fail where they differ. No generator in the workspace calls it; `#[ulo_grpc::method]` checks
/// through [`ParamProbe`] and [`ReplyProbe`].
pub fn check_types<M, Req, Res>()
where
    M: Method<Request = Req, Response = Res>,
{
}

/// Whether a method of shape `shape` streams its request: the const argument of every
/// [`ParamProbe`] check.
pub const fn streams_request(shape: Shape) -> bool {
    matches!(shape, Shape::ClientStreaming | Shape::Bidi)
}

/// Whether a method of shape `shape` streams its reply: the const argument of the
/// [`ReplyProbe`] check.
pub const fn streams_reply(shape: Shape) -> bool {
    matches!(shape, Shape::ServerStreaming | Shape::Bidi)
}

/// One side of a call, one message or a stream of them, as a type the checks compare.
pub struct Shaped<const STREAMED: bool>;

/// What one parameter declares beside what the marker requires;
/// [`__ulo_matches`](Self::__ulo_matches) exists only where the two are one type. Every method the
/// generated code calls here is named `__ulo_*`, so it does not meet a user trait's method of a
/// common name at the call (`ulo::__private`): where the two types differ, a user's `matches`
/// implemented for every type would be the method the call reaches, and the check would pass.
pub struct ParamCheck<Got, Want>(PhantomData<fn() -> (Got, Want)>);

impl<T> ParamCheck<T, T> {
    /// Called by the code `#[ulo_grpc::method]` writes; it exists only where the two types agree.
    pub fn __ulo_matches(self) {}
}

/// `(&&ParamProbe::<M, P>::new()).__ulo_body::<{ streams_request(M::SHAPE) }>().__ulo_matches()`,
/// written once per parameter: `Message<T>` and `Request<T>` declare one message `T`,
/// `Streaming<T>` a stream of `T`, each compared with `M::Request` and `M`'s request shape; any
/// other parameter compares `()` with `()`. Ranked by autoref at the concrete parameter type, so
/// an alias of `Message` is checked as one.
pub struct ParamProbe<M, P>(PhantomData<fn() -> (M, P)>);

impl<M, P> ParamProbe<M, P> {
    /// The probe for parameter type `P` of a handler bound to marker `M`, as `#[ulo_grpc::method]`
    /// writes it.
    pub fn new() -> Self {
        ParamProbe(PhantomData)
    }
}

impl<M, P> Default for ParamProbe<M, P> {
    fn default() -> Self {
        ParamProbe::new()
    }
}

/// The [`ParamProbe`] arm for a body extractor, `Message<T>`, `Request<T>` or `Streaming<T>`,
/// imported anonymously by the code `#[ulo_grpc::method]` writes.
pub trait ViaBody<M: Method> {
    /// The shape and message type the parameter declares.
    type Got;
    /// The parameter's declaration beside the marker's request.
    fn __ulo_body<const STREAMED: bool>(&self) -> ParamCheck<Self::Got, (Shaped<STREAMED>, M::Request)>;
}

impl<M: Method, T> ViaBody<M> for &ParamProbe<M, Message<T>> {
    type Got = (Shaped<false>, T);

    fn __ulo_body<const STREAMED: bool>(&self) -> ParamCheck<Self::Got, (Shaped<STREAMED>, M::Request)> {
        ParamCheck(PhantomData)
    }
}

impl<M: Method, T> ViaBody<M> for &ParamProbe<M, Request<T>> {
    type Got = (Shaped<false>, T);

    fn __ulo_body<const STREAMED: bool>(&self) -> ParamCheck<Self::Got, (Shaped<STREAMED>, M::Request)> {
        ParamCheck(PhantomData)
    }
}

impl<M: Method, T> ViaBody<M> for &ParamProbe<M, Streaming<T>> {
    type Got = (Shaped<true>, T);

    fn __ulo_body<const STREAMED: bool>(&self) -> ParamCheck<Self::Got, (Shaped<STREAMED>, M::Request)> {
        ParamCheck(PhantomData)
    }
}

/// The [`ParamProbe`] arm for any other parameter, which compares nothing; imported anonymously
/// by the code `#[ulo_grpc::method]` writes.
pub trait NotBody {
    /// A check that always holds.
    fn __ulo_body<const STREAMED: bool>(&self) -> ParamCheck<(), ()>;
}

impl<M, P> NotBody for ParamProbe<M, P> {
    fn __ulo_body<const STREAMED: bool>(&self) -> ParamCheck<(), ()> {
        ParamCheck(PhantomData)
    }
}

/// The handler's output turned into an answer, with what it declares beside what the marker
/// requires; [`__ulo_checked`](Self::__ulo_checked) exists only where the two are one type.
pub struct Checked<Got, Want> {
    answer: Result<Answer, BoxError>,
    _types: PhantomData<fn() -> (Got, Want)>,
}

impl<Got, Want> Checked<Got, Want> {
    fn new(answer: Result<Answer, BoxError>) -> Self {
        Checked { answer, _types: PhantomData }
    }
}

impl<T> Checked<T, T> {
    /// The answer, called by the code `#[ulo_grpc::method]` writes; it exists only where the two
    /// types agree.
    pub fn __ulo_checked(self) -> Result<Answer, BoxError> {
        self.answer
    }
}

/// The reply probe of a gRPC handler:
/// `(&&&&&&ReplyProbe::<M, _>::new(out)).__ulo_answer::<{ streams_reply(M::SHAPE) }>().__ulo_checked()`.
///
/// Six arms, each one reference deeper than the priority reads, the first that applies winning: a
/// `Result` of an [`IntoGrpcStream`] whose error converts into a `CallError`, then one whose
/// error boxes, then a bare [`IntoGrpcStream`]; then the same three over an [`IntoGrpcReply`].
/// The streams come first, so a type that is both is answered as a stream. An `Err` becomes
/// `BoxError::from(CallError::from(e))` on the first arm of each three and is boxed unchanged on
/// the second, as `ulo-handler-codegen`'s probe does, so a `tonic::Status` returned as the error
/// reaches the wire as it stands. The methods take `&self`, which the ranking needs, so the value
/// sits in a `Cell`.
pub struct ReplyProbe<M, V> {
    value: Cell<Option<V>>,
    _marker: PhantomData<fn() -> M>,
}

impl<M, V> ReplyProbe<M, V> {
    /// The probe around a handler's output `value`, for a handler bound to marker `M`.
    pub fn new(value: V) -> Self {
        ReplyProbe { value: Cell::new(Some(value)), _marker: PhantomData }
    }

    /// The value, once. The generated code converts each probe once; a second call is answered
    /// as an internal error rather than a panic.
    fn take(&self) -> Result<V, BoxError> {
        self.value.take().ok_or_else(|| BoxError::from(CallError::new(ErrorKind::Internal, "internal error")))
    }
}

/// [`ReplyProbe`]'s arm for a `Result` of a reply stream whose error converts into a
/// `CallError`; imported anonymously by the code `#[ulo_grpc::method]` writes.
pub trait StreamViaCallError<M: Method> {
    /// The shape and message type the output declares.
    type Got;
    /// The output as an answer, beside the marker's reply.
    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)>;
}

/// [`ReplyProbe`]'s arm for a `Result` of a reply stream whose error boxes as it stands; imported
/// anonymously by the code `#[ulo_grpc::method]` writes.
pub trait StreamViaBoxError<M: Method> {
    /// The shape and message type the output declares.
    type Got;
    /// The output as an answer, beside the marker's reply.
    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)>;
}

/// [`ReplyProbe`]'s arm for a bare reply stream; imported anonymously by the code
/// `#[ulo_grpc::method]` writes.
pub trait StreamValue<M: Method> {
    /// The shape and message type the output declares.
    type Got;
    /// The output as an answer, beside the marker's reply.
    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)>;
}

/// [`ReplyProbe`]'s arm for a `Result` of one reply whose error converts into a `CallError`;
/// imported anonymously by the code `#[ulo_grpc::method]` writes.
pub trait ValueViaCallError<M: Method> {
    /// The shape and message type the output declares.
    type Got;
    /// The output as an answer, beside the marker's reply.
    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)>;
}

/// [`ReplyProbe`]'s arm for a `Result` of one reply whose error boxes as it stands; imported
/// anonymously by the code `#[ulo_grpc::method]` writes.
pub trait ValueViaBoxError<M: Method> {
    /// The shape and message type the output declares.
    type Got;
    /// The output as an answer, beside the marker's reply.
    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)>;
}

/// [`ReplyProbe`]'s arm for a bare reply; imported anonymously by the code
/// `#[ulo_grpc::method]` writes.
pub trait Value<M: Method> {
    /// The shape and message type the output declares.
    type Got;
    /// The output as an answer, beside the marker's reply.
    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)>;
}

impl<M: Method, S: IntoGrpcStream, E: Into<CallError>> StreamViaCallError<M> for &&&&&ReplyProbe<M, Result<S, E>> {
    type Got = (Shaped<true>, S::Message);

    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)> {
        Checked::new(match self.take() {
            Ok(Ok(stream)) => Ok(Answer::stream(stream)),
            Ok(Err(err)) => Err(BoxError::from(err.into())),
            Err(err) => Err(err),
        })
    }
}

impl<M: Method, S: IntoGrpcStream, E: Into<BoxError>> StreamViaBoxError<M> for &&&&ReplyProbe<M, Result<S, E>> {
    type Got = (Shaped<true>, S::Message);

    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)> {
        Checked::new(match self.take() {
            Ok(Ok(stream)) => Ok(Answer::stream(stream)),
            Ok(Err(err)) => Err(err.into()),
            Err(err) => Err(err),
        })
    }
}

impl<M: Method, S: IntoGrpcStream> StreamValue<M> for &&&ReplyProbe<M, S> {
    type Got = (Shaped<true>, S::Message);

    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)> {
        Checked::new(self.take().map(Answer::stream))
    }
}

impl<M: Method, V: IntoGrpcReply, E: Into<CallError>> ValueViaCallError<M> for &&ReplyProbe<M, Result<V, E>> {
    type Got = (Shaped<false>, V::Message);

    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)> {
        Checked::new(match self.take() {
            Ok(Ok(value)) => Ok(Answer::value(value)),
            Ok(Err(err)) => Err(BoxError::from(err.into())),
            Err(err) => Err(err),
        })
    }
}

impl<M: Method, V: IntoGrpcReply, E: Into<BoxError>> ValueViaBoxError<M> for &ReplyProbe<M, Result<V, E>> {
    type Got = (Shaped<false>, V::Message);

    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)> {
        Checked::new(match self.take() {
            Ok(Ok(value)) => Ok(Answer::value(value)),
            Ok(Err(err)) => Err(err.into()),
            Err(err) => Err(err),
        })
    }
}

impl<M: Method, V: IntoGrpcReply> Value<M> for ReplyProbe<M, V> {
    type Got = (Shaped<false>, V::Message);

    fn __ulo_answer<const STREAMED: bool>(&self) -> Checked<Self::Got, (Shaped<STREAMED>, M::Response)> {
        Checked::new(self.take().map(Answer::value))
    }
}

type LateReply = Box<dyn FnOnce(&GrpcCx) -> Result<Reply, IntoReplyError> + Send>;

/// A handler's output as its reply, built once the call's context is known: a stream needs it for
/// the late path its `Err` items take.
pub struct Answer(LateReply);

impl Answer {
    fn value<V: IntoGrpcReply>(value: V) -> Answer {
        Answer(Box::new(move |_: &GrpcCx| value.into_grpc_reply()))
    }

    fn stream<S: IntoGrpcStream>(stream: S) -> Answer {
        Answer(Box::new(move |cx: &GrpcCx| stream.into_grpc_stream(cx)))
    }
}

impl IntoReply<Grpc> for Answer {
    fn into_reply(self, cx: &GrpcCx) -> Result<Reply, IntoReplyError> {
        (self.0)(cx)
    }
}
