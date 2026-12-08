//! gRPC's pre-dispatch stage: `ulo_http::PreDispatch<Grpc>`, scoped by method path, run by the
//! server around its dispatcher through `ulo_http::stage`. A scope is matched against the call's
//! path, so an entry runs for a method no handler answers under its scope too, before
//! UNIMPLEMENTED, and before the reflection service; never before the health service. A response
//! an entry answers with a non-200 HTTP status is translated with `code_for_http`.

use std::sync::Arc;

use ulo::{AppHandle, BoxError, BoxFuture, ExecutionRef, MountedHandler};
use ulo_http::stage::StageHost;
use ulo_http::{HttpBody, Request, Response};

use crate::dispatch::{Dispatcher, status_reply};
use crate::status;
use crate::transport::{Caller, Grpc, GrpcMetadata};

/// The gRPC server's pre-dispatch stage: HTTP middleware and tower layers a module declares, run
/// on each call's HTTP/2 request before it is routed to a handler. It is
/// [`ulo_http::PreDispatch`] keyed to [`Grpc`], so its entries, builder methods and refusals are
/// that type's, and an entry declared for one transport never runs on the other.
///
/// An entry written with `apply_for` or `layer_for` is scoped by method path, a pattern whose last
/// segment may be `*`: `/users.v1.UserService/*` covers every method of the service.
///
/// ```
/// use ulo::{BoxError, ModuleDef, injectable};
/// use ulo_grpc::{CallError, ErrorKind};
/// use ulo_http::middleware::{Middleware, Next};
/// use ulo_http::{Request, Response};
///
/// #[injectable]
/// pub struct ApiKeyAuth;
///
/// impl Middleware for ApiKeyAuth {
///     async fn handle(&self, req: Request, next: Next<'_>) -> Result<Response, BoxError> {
///         if req.headers().contains_key("x-api-key") {
///             return next.run(req).await;
///         }
///         Err(CallError::new(ErrorKind::Forbidden, "an API key is required").into())
///     }
/// }
///
/// fn register(m: &mut ModuleDef<'_>) {
///     m.provide::<ApiKeyAuth>();
///     m.meta::<ulo_grpc::PreDispatch>().apply_for::<ApiKeyAuth>(["/users.v1.UserService/*"]);
/// }
/// # let _ = register;
/// ```
///
/// A scope matches the call's path, whether or not a handler answers it: the entry above refuses
/// a call without a key to a method `UserService` lacks as it refuses one to a method it has, so
/// UNIMPLEMENTED reaches only a caller the entry admitted. Scoped entries run before the
/// reflection service too, which lists the API they protect, so `apply_for::<ApiKeyAuth>(["/*"])`
/// refuses an anonymous reflection listing; they never run before the health service, which
/// load balancers and orchestrators call without credentials. Unscoped entries run for every
/// call, health included.
///
/// An entry's `Err` is offered to the error handlers, and rendered as a status as a handler's is
/// when none claims it: an unscoped entry's, and a scoped one's on a path no handler answers, to
/// the global error handlers alone; a scoped one's on a routed path to the matched handler's tiers,
/// then the global ones. A response an entry answers itself with an
/// HTTP status other than 200 is sent as the status [`code_for_http`](crate::code_for_http) gives
/// it, its headers kept beside the status.
pub type PreDispatch = ulo_http::PreDispatch<Grpc>;

/// One call's sub-step, as an entry's failure is offered to the error handlers: the global ones in
/// the unscoped sub-step, the matched handler's tiers then the global ones in the scoped one, and
/// the global ones alone for a path no handler answers. The failure is answered as a status in the
/// response's headers.
pub(crate) struct StageCx {
    dispatcher: Arc<Dispatcher>,
    exec: ExecutionRef,
    /// The path and metadata as the sub-step received them, for the context the error handlers
    /// read: the request itself is the failing entry's.
    path: Arc<str>,
    metadata: GrpcMetadata,
    caller: Caller,
    handler: Option<MountedHandler<Grpc>>,
}

impl StageCx {
    pub(crate) fn new(dispatcher: &Arc<Dispatcher>, exec: ExecutionRef, req: &Request, handler: Option<MountedHandler<Grpc>>) -> Self {
        StageCx {
            dispatcher: Arc::clone(dispatcher),
            exec,
            path: Arc::from(req.path()),
            metadata: GrpcMetadata::from_headers(req.headers()),
            caller: Caller::of(&req.conn),
            handler,
        }
    }
}

impl StageHost for StageCx {
    fn app(&self) -> &AppHandle {
        &self.dispatcher.app
    }

    fn exec(&self) -> &ExecutionRef {
        &self.exec
    }

    fn fail(&self, err: BoxError) -> BoxFuture<'_, Response> {
        Box::pin(async move {
            let cx = self.dispatcher.context(
                &self.exec,
                Arc::clone(&self.path),
                self.metadata.clone(),
                self.caller.clone(),
                self.handler.clone(),
                None,
                None,
            );
            let reply = match ulo::recover(self.handler.as_ref(), &self.exec, &cx, err).await {
                Ok(reply) => reply,
                Err(err) => status_reply(status::render(err, &self.exec, cx.app())),
            };
            reply.map(HttpBody::new)
        })
    }
}
