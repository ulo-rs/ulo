//! What a transport is to the core: its marker trait [`Transport`], the enhancer roles generic
//! over one ([`Guard`], [`Interceptor`], [`ErrorHandler`] and their dyn-compatible twins), and in
//! the submodules the handler registration (`controller`, `handler`, `enhancer`, `metadata`,
//! `inputs`), the per-call pipeline (`pipeline`, `next`) and the [`Server`](crate::Server) trait
//! (`server`). Everything public is re-exported at the crate root.
//!
//! `Guard<Http>` and `Guard<Rpc>` are different traits, so an HTTP guard and an RPC guard are
//! different roles. A role comes only from a trait implementation; there are no marker
//! attributes, and a global enhancer is a contribution under its role key.

pub(crate) mod controller;
pub(crate) mod enhancer;
pub(crate) mod handler;
pub(crate) mod inputs;
pub(crate) mod metadata;
pub(crate) mod next;
pub(crate) mod pipeline;
pub(crate) mod server;

use std::any::{Any, type_name};
use std::future::Future;

use crate::timer::{BoxError, BoxFuture};
use crate::transport::inputs::Inputs;
use crate::transport::next::Next;

/// A transport's marker type: its key, its per-call context, its reply, and the execution inputs
/// it seeds. `ulo_http::Http`, `ulo_rpc::Rpc`, `ulo_ws::Ws` and `ulo_grpc::Grpc` implement it.
///
/// A transport crate implements it once, on a type with no values, and names it wherever the
/// core is generic over a transport: `Guard<Http>`, `AnyGuard<Http>`, `HandlerSpec<Http, _>`,
/// `Server::Transport`. An application names the marker and never implements the trait.
///
/// A transport's `Cx` holds the call's [`ExecutionRef`](crate::ExecutionRef) beside the call's
/// wire data, and every clone is the same call. Everything a guard or interceptor writes goes
/// through a shared reference and interior mutability. A reply that streams carries a clone of
/// `Cx`, through which it reads the execution and observes its cancellation after `intercept`
/// has returned; the transport holds the [`Execution`](crate::Execution), and so the
/// per-execution instances, until the reply is written. A request body stream lives on `Cx`
/// behind a take-once slot, not as an execution input: inputs are `Sync` and a body stream is
/// read once.
///
/// ```
/// use std::sync::Arc;
///
/// use ulo::{ExecutionRef, Inputs, Transport};
///
/// /// A message queue's transport.
/// pub struct Queue;
///
/// /// The topic a message arrived on, seeded into every call's execution.
/// pub struct Topic(pub String);
///
/// /// One call: its execution and the message.
/// #[derive(Clone)]
/// pub struct QueueCx {
///     pub exec: ExecutionRef,
///     pub body: Arc<[u8]>,
/// }
///
/// impl Transport for Queue {
///     const KEY: &'static str = "queue";
///     type Cx = QueueCx;
///     type Reply = Vec<u8>;
///
///     fn inputs(d: &mut Inputs) {
///         d.input::<Topic>();
///     }
/// }
/// ```
pub trait Transport: 'static {
    /// The key a transport-scoped enhancer entry names, `#[guards(http = AuthGuard)]`, and the
    /// transport's name in [`HandlerInfo::transport`](crate::HandlerInfo::transport) and
    /// [`BoundAddr::transport`](crate::BoundAddr::transport). The shipped keys are `http`, `ws`,
    /// `ws_connect`, `rpc` and `grpc`; a key is a Rust identifier, unique among the transports an
    /// application uses. `ws_connect` is the connection phase of a WebSocket gateway, whose
    /// handler `ulo-ws` mounts itself: no method carries the key, so no `#[guards(..)]` entry can
    /// be scoped to it.
    ///
    /// A transport's handler attribute emits
    /// `const __ULO_KEY_<name>: &'static str = <Tr as Transport>::KEY;` beside each handler's mount
    /// function, and `#[handlers]` asserts every controller-level scoped key against those
    /// constants, so `#[guards(htpp = AuthGuard)]` is a compile error spanned on `htpp`.
    const KEY: &'static str;

    /// Whether a controller's `.at(prefix)` reaches this transport's handlers: an HTTP route and a
    /// WebSocket gateway path are joined to it, an RPC pattern and a gRPC method path are not.
    /// `false` unless the transport says otherwise, so a transport that joins no prefix needs no
    /// declaration to have one refused. `wire()` refuses a controller with a prefix none of whose
    /// handlers belongs to a transport answering `true`, since nothing would read it.
    const READS_PREFIX: bool = false;

    /// Whether `dispatch` builds the handler's controller ahead of the interceptor chain, once
    /// every guard has admitted, so a failure to build it reaches the error handlers without
    /// passing through the interceptors. `true` unless the transport says otherwise. A transport
    /// answering `false` leaves the controller to the handler, which builds it inside the chain
    /// if it reads it at all: `ulo_ws::WsConnect`, whose handler is a gateway's connection phase
    /// and reads the gateway only to call a hook it implements.
    const BUILDS_CONTROLLER: bool = true;

    /// The per-call context guards, interceptors and error handlers receive: a cheap-clone handle
    /// to the call's execution and its wire data, `ulo_http::HttpCx` for HTTP.
    type Cx: Clone + Send + Sync;

    /// What a handler's answer becomes and what an interceptor and an error handler return:
    /// `ulo_http::Response` for HTTP.
    type Reply: Send;

    /// The execution inputs this transport seeds, recorded with the transport as their seeder:
    /// `d.input::<RequestHead>().input::<ClientAddr>()`.
    ///
    /// `wire()` calls it once per transport type, the first time a handler of that transport
    /// mounts, so an application imports no module to declare a transport's inputs. A module's
    /// own `m.input::<T>().seeded_by::<Tr>()` with the same key and seeder is the same
    /// declaration, not a duplicate. A transport whose handlers mount nowhere declares nothing.
    /// The default declares none.
    fn inputs(_d: &mut Inputs) {}

    /// The request method a handler of this transport answers, read off the value its controller
    /// passed to [`HandlerSpec::new`](crate::HandlerSpec::new) when the handler mounts, for
    /// [`HandlerInfo::request_method`](crate::HandlerInfo::request_method). `None` unless the transport says
    /// otherwise: `ulo_http::Http` answers its `HttpHandler`'s method, and a transport that routes
    /// by a pattern, a gRPC path or an event alone has none.
    fn request_method(_handler: &dyn Any) -> Option<&str> {
        None
    }
}

/// Decides whether a call to a handler of transport `T` proceeds.
///
/// A guard is declared on a controller or a handler with `#[guards(..)]`, or globally as a
/// contribution under [`AnyGuard<T>`]. The pipeline calls [`can_activate`](Self::can_activate)
/// once per call, before any interceptor is built: the global guards first, then the
/// controller's, then the handler's, each built only once the one before it has admitted.
///
/// `Ok(true)` admits the call. `Ok(false)` refuses a caller the guard knows and will not admit,
/// as [`GuardRejected`](crate::GuardRejected): 403 on HTTP, `PERMISSION_DENIED` on gRPC.
/// `Err(CallError::unauthorized(..))` (`ulo_transport::CallError`) refuses a caller that has not
/// authenticated: 401 with its challenge on HTTP, `UNAUTHENTICATED` on gRPC. Any other `Err` goes
/// to the error handlers as it stands, and a panic arrives there as
/// [`PanicRecovered`](crate::PanicRecovered). A refusal skips every later guard, the
/// interceptors and the handler.
///
/// A guard reads the call through `cx`, and the handler's declared metadata through
/// `cx.exec().handler()`. One type implements `Guard` for each transport it serves.
///
/// ```
/// use ulo::{BoxError, Guard};
/// use ulo_http::{Http, HttpCx};
/// use ulo_transport::CallError;
///
/// /// Admits a request whose bearer token is `secret`.
/// pub struct Bearer;
///
/// impl Guard<Http> for Bearer {
///     async fn can_activate(&self, cx: &HttpCx) -> Result<bool, BoxError> {
///         match cx.headers().get("authorization") {
///             None => Err(CallError::unauthorized("Bearer").into()),
///             Some(token) => Ok(token == "Bearer secret"),
///         }
///     }
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a guard for `{T}`",
    label = "a guard for `{T}` is needed here",
    note = "implement `Guard<{T}>` for `{Self}`"
)]
pub trait Guard<T: Transport>: Send + Sync + 'static {
    /// Whether the call `cx` proceeds: `Ok(true)` admits it, `Ok(false)` refuses it as
    /// `GuardRejected`, and an `Err` goes to the error handlers.
    fn can_activate(&self, cx: &T::Cx) -> impl Future<Output = Result<bool, BoxError>> + Send;
}

/// Wraps the handler of transport `T` and the interceptors inside it.
///
/// An interceptor is declared on a controller or a handler with `#[interceptors(..)]`, or
/// globally as a contribution under [`AnyInterceptor<T>`]. Interceptors are built once every
/// guard has admitted the call, and run global outermost, then the controller's, then the
/// handler's, each tier in the order written. [`intercept`](Self::intercept) runs the rest of the
/// chain with [`Next::run`](crate::Next::run), and may change the reply it answers or answer
/// without calling it.
///
/// An error the handler or an inner interceptor returns, a panic included, is the `Err` of
/// `next.run`; an `Err` item of a streamed reply arrives inside the stream `next.run` answered
/// with. An interceptor never sees a guard's refusal, which comes before any interceptor is
/// built, nor a reply an error handler produced, since the error handlers run after the whole
/// chain has returned.
///
/// ```
/// use std::time::Instant;
///
/// use ulo::{BoxError, Interceptor, Next};
/// use ulo_http::{Http, HttpCx, Response};
///
/// /// Logs how long each call took.
/// pub struct Timing;
///
/// impl Interceptor<Http> for Timing {
///     async fn intercept(&self, cx: &HttpCx, next: Next<'_, Http>) -> Result<Response, BoxError> {
///         let started = Instant::now();
///         let reply = next.run().await;
///         eprintln!("{} {} took {:?}", cx.method(), cx.uri().path(), started.elapsed());
///         reply
///     }
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an interceptor for `{T}`",
    label = "an interceptor for `{T}` is needed here",
    note = "implement `Interceptor<{T}>` for `{Self}`"
)]
pub trait Interceptor<T: Transport>: Send + Sync + 'static {
    /// Runs around the rest of the chain for the call `cx`: `next.run()` runs it once, and what
    /// this returns is the call's reply or its error.
    fn intercept(&self, cx: &T::Cx, next: Next<'_, T>) -> impl Future<Output = Result<T::Reply, BoxError>> + Send;
}

/// Turns an error of a call to a handler of transport `T` into a reply, or hands it on.
///
/// An error handler is declared on a controller or a handler with `#[error_handlers(..)]`, or
/// globally as a contribution under [`AnyErrorHandler<T>`]. Errors reach the error handlers
/// method level first, then controller, then global, each tier last-declared first. `Ok` claims
/// the error with a reply; `Err` hands the next handler the error it returns, the same one or a
/// reshaped one. An error no handler claims is rendered by the transport.
///
/// A guard's refusal arrives as [`GuardRejected`](crate::GuardRejected), and a panic in a guard,
/// an interceptor, the handler or an earlier error handler as
/// [`PanicRecovered`](crate::PanicRecovered); [`is_panic`](crate::is_panic) also answers for a
/// panic in a construction. An error raised after a streamed reply has begun reaches the same
/// handlers with `cx.exec().is_late()` answering `true`.
///
/// `handle` takes the error before the context, the reverse of [`Guard::can_activate`]: the error
/// is the handler's primary input and the context is what it reads to shape the reply.
///
/// ```
/// use ulo::{BoxError, ErrorHandler, GuardRejected};
/// use ulo_http::{Http, HttpBody, HttpCx, Response, StatusCode};
///
/// /// Answers a guard's refusal with a plain-text 403 and hands every other error on.
/// pub struct Refusals;
///
/// impl ErrorHandler<Http> for Refusals {
///     async fn handle(&self, err: BoxError, _cx: &HttpCx) -> Result<Response, BoxError> {
///         if !err.is::<GuardRejected>() {
///             return Err(err);
///         }
///         let mut reply = Response::new(HttpBody::from("not allowed"));
///         *reply.status_mut() = StatusCode::FORBIDDEN;
///         Ok(reply)
///     }
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an error handler for `{T}`",
    label = "an error handler for `{T}` is needed here",
    note = "implement `ErrorHandler<{T}>` for `{Self}`"
)]
pub trait ErrorHandler<T: Transport>: Send + Sync + 'static {
    /// Claims `err` with a reply (`Ok`), or hands the next error handler the error it returns.
    fn handle(&self, err: BoxError, cx: &T::Cx) -> impl Future<Output = Result<T::Reply, BoxError>> + Send;
}

/// The dyn-compatible twin of [`Guard`], implemented for every guard; its trait object is the
/// role key [`AnyGuard`].
pub trait ErasedGuard<T: Transport>: Send + Sync + 'static {
    /// [`Guard::can_activate`], boxed.
    fn can_activate<'a>(&'a self, cx: &'a T::Cx) -> BoxFuture<'a, Result<bool, BoxError>>;

    /// The guard's type name, which a refusal reports as `GuardRejected::guard`.
    fn name(&self) -> &'static str;
}

impl<T: Transport, G: Guard<T>> ErasedGuard<T> for G {
    fn can_activate<'a>(&'a self, cx: &'a T::Cx) -> BoxFuture<'a, Result<bool, BoxError>> {
        Box::pin(Guard::can_activate(self, cx))
    }

    fn name(&self) -> &'static str {
        type_name::<G>()
    }
}

/// The dyn-compatible twin of [`Interceptor`]; its trait object is the role key [`AnyInterceptor`].
pub trait ErasedInterceptor<T: Transport>: Send + Sync + 'static {
    /// [`Interceptor::intercept`], boxed.
    fn intercept<'a>(&'a self, cx: &'a T::Cx, next: Next<'a, T>) -> BoxFuture<'a, Result<T::Reply, BoxError>>;
}

impl<T: Transport, I: Interceptor<T>> ErasedInterceptor<T> for I {
    fn intercept<'a>(&'a self, cx: &'a T::Cx, next: Next<'a, T>) -> BoxFuture<'a, Result<T::Reply, BoxError>> {
        Box::pin(Interceptor::intercept(self, cx, next))
    }
}

/// The dyn-compatible twin of [`ErrorHandler`]; its trait object is the role key [`AnyErrorHandler`].
pub trait ErasedErrorHandler<T: Transport>: Send + Sync + 'static {
    /// [`ErrorHandler::handle`], boxed.
    fn handle<'a>(&'a self, err: BoxError, cx: &'a T::Cx) -> BoxFuture<'a, Result<T::Reply, BoxError>>;
}

impl<T: Transport, E: ErrorHandler<T>> ErasedErrorHandler<T> for E {
    fn handle<'a>(&'a self, err: BoxError, cx: &'a T::Cx) -> BoxFuture<'a, Result<T::Reply, BoxError>> {
        Box::pin(ErrorHandler::handle(self, err, cx))
    }
}

/// The role key for global guards of transport `T`: every contribution under it guards every
/// handler of `T`, `into AnyGuard<Http>: [AuthGuard]` in `#[module]` or
/// `m.enhancer::<AnyGuard<Http>>().provide::<AuthGuard>(|a| a)` in a hand-written module. They
/// run before the controller's and the handler's, in collection order.
pub type AnyGuard<T> = dyn ErasedGuard<T>;

/// The role key for global interceptors of transport `T`, contributed as [`AnyGuard`]'s are.
/// They wrap the controller's and the handler's, the first contributed outermost.
pub type AnyInterceptor<T> = dyn ErasedInterceptor<T>;

/// The role key for global error handlers of transport `T`, contributed as [`AnyGuard`]'s are.
/// They are offered an error after the handler's and the controller's, the last contributed
/// first.
pub type AnyErrorHandler<T> = dyn ErasedErrorHandler<T>;

mod sealed {
    use super::{AnyErrorHandler, AnyGuard, AnyInterceptor, Transport};

    pub trait Sealed {}
    impl<T: Transport> Sealed for AnyGuard<T> {}
    impl<T: Transport> Sealed for AnyInterceptor<T> {}
    impl<T: Transport> Sealed for AnyErrorHandler<T> {}
}

/// The role keys: `AnyGuard<T>`, `AnyInterceptor<T>` and `AnyErrorHandler<T>` for every
/// `T: Transport`, and nothing else.
///
/// [`ModuleDef::enhancer`](crate::ModuleDef::enhancer) takes only a role key, which this trait
/// bounds. Roles are decided by `TypeId` during `wire()`: a contribution under a role key
/// that a mounted handler's transport reads, or that any module contributes to through
/// `enhancer`, is an enhancer, whichever builder registered it, and no type name is read. The
/// role's kind and transport are the key's own type, which the contribution's record already
/// carries; the trait adds nothing to them.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a role key",
    label = "a global enhancer is contributed under a role key",
    note = "the role keys are `AnyGuard<T>`, `AnyInterceptor<T>` and `AnyErrorHandler<T>` for a `T: Transport`"
)]
pub trait Role: sealed::Sealed + Send + Sync + 'static {}

impl<T: Transport> Role for AnyGuard<T> {}
impl<T: Transport> Role for AnyInterceptor<T> {}
impl<T: Transport> Role for AnyErrorHandler<T> {}
