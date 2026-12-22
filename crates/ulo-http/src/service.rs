use std::any::Any;
use std::fmt;
use std::future::{Future, poll_fn};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http::header::{ALLOW, CONNECTION, CONTENT_LENGTH, HOST, HeaderName, HeaderValue, TRANSFER_ENCODING, UPGRADE};
use http::{HeaderMap, Method, StatusCode, Version};
use http_body::{Body as _, Frame, SizeHint};
use tracing::{Instrument, Span, field};
use ulo::{
    AppHandle, BoxError, BoxFuture, CancelReason, DispatchStage, ExecOptions, Execution, ExecutionRef, MountedHandler,
    Runtime, StreamOutcome, Timer, TraceMode, Transport,
};
use ulo_transport::{Admission, CallError, ErrorKind, ExtractError, Permit, span};

use crate::backend::HttpConfig;
use crate::body::HttpBody;
use crate::cx::{BodySlot, CxInner, HttpCx, MatchedRoute, PathParams};
use crate::limits::MB;
use crate::embed::{Forwardable, OriginalPath};
use crate::miss::{MethodNotAllowed, MethodNotImplemented, NoRoute};
use crate::pre_dispatch::{self, Rest, Stage, StageCx};
use crate::render;
use crate::request::{ConnInfo, OnUpgrade, Request};
use crate::response::Response;
use crate::router::pattern::{Pattern, has_backslash, has_dot_segment};
use crate::router::{RouteTarget, Routed, Router};
use crate::routing::Routing;
use crate::trace;
use crate::transport::{ClientAddr, Http, ReceivedUri, RequestHead};
use crate::upgrade::{ServingConfig, UpgradeHandler};

/// What a backend calls per request: load shedding, the pre-dispatch stage, routing, `dispatch`,
/// rendering. `Clone`, an `Arc` inside, so each connection task holds its own.
///
/// Per request, in order:
/// 1. Over the server's in-flight bound: 503 with `Retry-After`.
/// 2. An HTTP/1.x request carrying two `Host` lines, or `Content-Length` beside
///    `Transfer-Encoding`, or a WebSocket handshake carrying `Transfer-Encoding`: 400 as a problem
///    document with `Connection: close`, answered directly, no execution opened (RFC 9112 §3.2,
///    §6.3). hyper drops the `Content-Length` of a request carrying both as it parses the head, so
///    on hyper and the hosts built on it such a request arrives with its `Transfer-Encoding`
///    alone, its body read by it, and hyper closes the connection after the answer.
/// 3. `Execution::open` at the root module. Refused during the drain: 503 with `Retry-After` and
///    `Connection: close`, answered directly, no pre-dispatch stage.
/// 4. The target as received kept as a [`ReceivedUri`] in the request's
///    extensions, the inputs `RequestHead` and `ClientAddr` seeded, as the client sent them; the
///    `ulo_transport::span::call` span entered, its `url.path` the request's
///    [`OriginalPath`] when an embedding's adapter supplied one, and
///    the path received otherwise. The body is held to the largest body limit any route declares,
///    the server's when that is larger, and a read past it ends with `ExtractError::TooLarge`.
/// 5. A path holding a `.` or `..` segment, each dot raw, `%2E` or `%2e`, or a `\`, raw, `%5C` or
///    `%5c`, answers 400 as a problem document, offered to no error handler and seen by no
///    pre-dispatch entry, with `Routing::Unrouted` and the headers each `Cors` given to
///    `PreDispatch::apply_value` adds to a response it passes. Under an embedding's
///    `Miss::Forward`, such a path that no route or upgrade path matches, its segments compared as
///    received, is answered as a forwardable miss instead, before any entry, so the host routes it
///    as the client sent it. A path an unscoped entry rewrites to a refused one is answered 400 at
///    routing, logged at `warn`. Otherwise the unscoped pre-dispatch entries, in order, inside
///    `AppHandle::catch_panic`.
/// 6. `RequestHead` reseeded with the head routing reads, so a path an unscoped entry rewrote is
///    the one every later reader sees, and the body narrowed to the matched route's limit, the
///    server's for a miss or an upgrade path, the bytes already read counted against it. An
///    `Upgrade` request on an upgrade path, inside an embedding's prefix, goes to its
///    `UpgradeHandler`, after the scoped entries whose scope matches its path. Otherwise routing: a
///    miss runs the scoped entries whose scope matches its path, then is offered to the global
///    error handlers through `ulo::recover(None, ..)` as a `CallError` whose source is
///    [`NoRoute`], [`MethodNotAllowed`] or [`MethodNotImplemented`], rendered 404, 405 with
///    `Allow`, or 501, when none claims it; `OPTIONS` with no handler answers 204 with `Allow`. A
///    request outside an embedding's prefix runs no scoped entry. Under an embedding's
///    `Miss::Forward`, a miss the host can route again runs no scoped entry and reaches no error
///    handler.
/// 7. `Execution::route_to` the controller's module, the route's timeout armed on the app's
///    `Timer`, the scoped entries whose scope matches the path run. When the timeout passes
///    before an answer, the execution is cancelled with `CancelReason::Deadline`, then the pipeline
///    is dropped, so a handler's future dropped at its current await reads the reason. The error
///    handlers, the matched handler's tiers then the global ones, then receive `Timeout` under
///    `HttpConfig::timeout_grace`, which bounds their answer's body as well: unclaimed, not
///    answered within the grace, or answered with a body still open when it runs out or, one the
///    server waits on, past 1 MiB within it, it renders 504.
/// 8. `RequestHead` reseeded and the `HttpCx` built from the request as the stage leaves it, and
///    `ulo::dispatch` with the route's call; an error no handler claims rendered as problem
///    details, `Timeout` (504) when the execution's cancel reason is `Deadline`. A path parameter
///    that is not UTF-8 once percent-decoded replaces the call with a `Malformed` failure naming
///    `path`, 400 unclaimed, after the guards and interceptors admit.
/// 9. A final 1xx is passed to the backend only as an [`UpgradeHandler`]'s 101: a backend writes a
///    101 as a protocol switch that hands the connection away, and any other 1xx as an interim
///    answer after which the client reads the next response as this one's. A handler, a
///    pre-dispatch entry or an error handler answering one, or an upgrade handler answering a 1xx
///    other than 101, gets the internal-error 500 problem document in its place, logged at
///    `error` with the route and the handler routing matched. An upgrade handler's 101 to an
///    HTTP/1.x request carrying `Transfer-Encoding`, whatever protocol it switches to, gets the 400
///    of step 2 in its place, with `Connection: close`: RFC 9112 §6.1 has the connection close
///    after the answer to such a request, and a 101 hands it over with the body unread. The same
///    request answered with anything else keeps its framing. `100 Continue` is the backend's
///    answer to `Expect`, never a handler's. The request's upgrade future, whoever takes it,
///    yields the connection only when the response handed to the backend is that 101; after any
///    other answer the connection a backend hands over is dropped, which closes it.
/// 10. The response's headers merged with `HttpCx::response_headers`, a `HEAD` answered by a `GET`
///     handler stripped of its body, [`Routing`] in its extensions (`Routing::Unrouted` when the
///     request was answered before routing decided), a body of unknown length wrapped in
///     `ulo_transport::Tracked` unless it already is, so `on_stream_end` learns how every stream
///     ended whoever built the response, and the body wrapped so that a drop before its end fires
///     `CancelReason::Disconnected`. The request counts against the in-flight bound, and its
///     execution stays open, until the backend drops that body. A stream the backend never writes,
///     on a `HEAD` answer or a 1xx, 204, 205 or 304, reports `Completed` instead, when the service
///     answers: the outcome concerns the body, and such a response owes the client none. A 1xx,
///     204, 205 or 304 reaches the backend with an empty body whatever body the handler gave it,
///     one carrying a stream is logged at `warn`, and a 205 loses any `Content-Length` or
///     `Transfer-Encoding` it was given, so the backend writes `Content-Length: 0`.
///
/// The future [`call`](AppService::call) answers cancels the execution with
/// `CancelReason::Disconnected` when it is dropped before it answers: a backend drops it when the
/// peer closes the connection or resets its HTTP/2 stream before the response's head is produced,
/// as hyper does. The reason is written before the pipeline inside the future drops, so a
/// handler's future dropped at its current await reads it; once the future has answered, the
/// response body carries the disconnect instead. A host that keeps a call running after its peer
/// has left declares so in its `EmbedLimits`, through `pending_close` and `pending_reset`.
///
/// A call still running when the end of the drain cancels its execution with
/// `CancelReason::Drain` is abandoned. Before the response is produced, the pipeline is dropped
/// and the answer is the 503 of step 3, `Connection: close` included, with the `Routing` the call
/// had decided. The pipeline is polled before the cancellation, so a response ready in the poll
/// the cancellation wakes is the answer; when that response's body has no known length, the drain
/// is checked once more as the service returns it and the answer is the 503 instead, the body
/// being one the next step would cut. Once it is produced, a body of no known length ends with an
/// error frame, a `CallError` of kind `Unavailable`, and reports `CutOff(Some(Drain))`, which a
/// backend writes as a closed HTTP/1.1 connection or a reset HTTP/2 stream; a body of known length
/// is written whole. A frame ready in the poll the cancellation wakes is written before the error
/// frame, and no frame is taken in a later poll.
///
/// A panic while the backend polls the response body ends the body with an error frame, reports
/// the stream `CutOff` and is logged as `PanicRecovered` with stage `Handler`, so it never
/// reaches the server's connection task.
#[derive(Clone)]
pub struct AppService {
    pub(crate) inner: Arc<ServiceInner>,
}

/// Everything a request reads, built once in `prepare`.
pub(crate) struct ServiceInner {
    pub(crate) app: AppHandle,
    pub(crate) router: Router,
    pub(crate) stage: Stage,
    pub(crate) upgrades: Vec<(Pattern, Arc<dyn UpgradeHandler>)>,
    pub(crate) admission: Admission,
    pub(crate) config: Arc<HttpConfig>,
    pub(crate) timer: Arc<dyn Timer>,
    pub(crate) runtime: Arc<dyn Runtime>,
    /// The embedding's normalized `.nested_at` prefix; empty for a backend.
    pub(crate) mount: Arc<str>,
    /// The embedding's `Miss::Forward`: a miss on a request nothing has changed is answered
    /// forwardable rather than through the error handlers.
    pub(crate) forward: bool,
}

impl AppService {
    pub(crate) fn new(inner: ServiceInner) -> Self {
        AppService { inner: Arc::new(inner) }
    }

    /// The app's runtime: the one every execution of this service runs on, and the one a backend
    /// spawns its connections on, with anything hyper or another server library spawns per
    /// connection.
    pub fn runtime(&self) -> &Arc<dyn Runtime> {
        &self.inner.runtime
    }

    /// Answers one request; never fails, an error being rendered as a response.
    pub fn call(&self, req: Request) -> impl Future<Output = Response> + Send + use<> {
        let inner = Arc::clone(&self.inner);
        async move { inner.respond(req).await }
    }
}

/// What one request carries from its entry to routing and back.
struct Tracking {
    /// Set once routing has decided; the response gains it on the way out, `Routing::Unrouted`
    /// when it is unset.
    routing: OnceLock<Routing>,
    /// Kept under `Miss::Forward` only.
    forward: Option<Untouched>,
    /// Set when an `UpgradeHandler` answered 101: the one 1xx the service passes to the backend.
    switched: AtomicBool,
    /// Set when the response handed to the backend is that 101, which alone lets the request's
    /// upgrade future yield the connection: hyper hands the connection to whoever holds the
    /// future once the connection's last exchange ends, whatever status the request was answered.
    handed: AtomicBool,
}

/// What a request must still be for its miss to be forwarded: its body never polled and its path
/// as the client sent it.
struct Untouched {
    polled: Arc<AtomicBool>,
    path: String,
}

impl Tracking {
    fn route(&self, routing: Routing) {
        let _ = self.routing.set(routing);
    }

    /// Whether `req` still has its original body unread and its original path.
    fn forwardable(&self, req: &Request) -> bool {
        self.forward.as_ref().is_some_and(|untouched| !untouched.polled.load(Ordering::Acquire) && req.path() == untouched.path)
    }
}

/// A routing miss, as routing decided it.
enum Miss {
    NotFound,
    MethodNotAllowed(HeaderValue),
    NotImplemented,
    Options(HeaderValue, Arc<str>),
}

impl ServiceInner {
    async fn respond(self: Arc<Self>, mut req: Request) -> Response {
        let Some(permit) = self.admission.try_admit() else {
            return render::shed(&self.config);
        };
        if let Some(refused) = ambiguous(req.head.version, &req.head.headers, &self.config) {
            return refused;
        }
        let mut opts = ExecOptions::new();
        // A `tracestate` with no `traceparent` is discarded (W3C Trace Context §4.2), so a request
        // without one carries no context to extract.
        if self.app.trace_mode() == TraceMode::On
            && req.head.headers.contains_key(trace::TRACEPARENT)
            && let Some(ctx) = trace::extract(&req.head.headers)
        {
            opts = opts.trace(ctx);
        }
        let Ok(exec) = Execution::open(&self.app.root(), opts) else {
            return render::draining(&self.config);
        };
        req.head.extensions.insert(ReceivedUri(req.head.uri.clone()));
        exec.seed(RequestHead { parts: req.head.clone() });
        if let Some(peer) = req.conn.peer {
            exec.seed(ClientAddr(peer));
        }
        let handle = exec.handle();
        let forward = self.forward.then(|| {
            let polled = Arc::new(AtomicBool::new(false));
            let body = std::mem::take(&mut req.body);
            req.body = HttpBody::new(Watched { inner: body, polled: Arc::clone(&polled) });
            Untouched { polled, path: req.path().to_owned() }
        });
        // The route's own limit is not known before routing, and a route's may exceed the
        // server's, so the body is read under the largest any route takes until `route` narrows it.
        req.body = std::mem::take(&mut req.body).capped(self.router.max_body_ceiling);
        let tracking = Arc::new(Tracking { routing: OnceLock::new(), forward, switched: AtomicBool::new(false), handed: AtomicBool::new(false) });
        if let Some(pending) = req.upgrade.take() {
            req.upgrade = Some(gated(pending, Arc::clone(&tracking)));
        }
        let method = req.head.method.clone();
        let version = req.head.version;
        let framed = framed_by_transfer_encoding(version, &req.head.headers);
        let call_span = span::call(&self.app, &exec, span::Kind::Server, <Http as Transport>::KEY, method.as_str(), None);
        call_span.record(span::HTTP_REQUEST_METHOD, method.as_str());
        let path = req.head.extensions.get::<OriginalPath>().map_or_else(|| req.head.uri.path(), OriginalPath::as_str);
        call_span.record(span::URL_PATH, path);
        call_span.record(span::URL_SCHEME, if req.conn.tls.is_some() { "https" } else { "http" });
        let exec = Arc::new(exec);
        let pipeline = match self.refused(&req, &tracking) {
            Some(refused) => Box::pin(std::future::ready(refused)),
            None => self.unscoped(Arc::clone(&exec), req, call_span.clone(), Arc::clone(&tracking)),
        };
        let pipeline = pipeline.instrument(call_span.clone());
        // No await follows this one before the response is returned with its body in `ExecBody`,
        // which takes over the disconnect from there.
        let mut response = match (CancelOnDrop { fut: until_drained(pipeline, &handle), exec: handle.clone(), done: false }).await {
            // A stream answered once the drain's end has cancelled the call would be cut at its
            // first poll, and a backend that has not yet written the head then closes the
            // connection with nothing written. The refusal is the answer instead, with the
            // route the call reached. What remains is the hand-off to the backend: a drain ending
            // after this check and before the head is flushed is a cut like any other.
            Some(response) if by_drain(&handle) && cut_at_first_poll(&response, &method) => {
                drop(response);
                let mut refused = render::draining(&self.config);
                refused.extensions_mut().remove::<Routing>();
                refused
            }
            Some(response) => response,
            // The call outlived the drain window. Routing is whatever the call had decided.
            None => {
                let mut refused = render::draining(&self.config);
                refused.extensions_mut().remove::<Routing>();
                refused
            }
        };
        if response.status().is_informational() && !(response.status() == StatusCode::SWITCHING_PROTOCOLS && tracking.switched.load(Ordering::Acquire)) {
            response = interim_refused(response.status(), &tracking, &self.config);
        } else if response.status() == StatusCode::SWITCHING_PROTOCOLS && framed {
            // The upgrade future is left unhanded, so the connection closes after the 400.
            let why = "an upgrade request carries `Transfer-Encoding`";
            tracing::debug!(reason = why, "an upgrade handler's 101 was replaced: answered 400 and the connection closed");
            response = refused_and_closed(why, version, &self.config);
        } else if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            tracking.handed.store(true, Ordering::Release);
        }
        // Set here rather than where routing decides, so a pre-dispatch entry that rebuilt the
        // response does not drop it.
        if response.extensions().get::<Routing>().is_none() {
            response.extensions_mut().insert(tracking.routing.get().cloned().unwrap_or(Routing::Unrouted));
        }
        let status = response.status();
        call_span.record(span::HTTP_RESPONSE_STATUS_CODE, status.as_u16());
        trace::record_status(&call_span, status);
        // A body the backend never writes is dropped unread, which is not the peer leaving.
        let unwritten = method == Method::HEAD || carries_none(status);
        if status == StatusCode::RESET_CONTENT {
            response.headers_mut().remove(CONTENT_LENGTH);
            response.headers_mut().remove(TRANSFER_ENCODING);
        }
        let app = self.app.clone();
        response.map(|body| {
            let body = if unwritten {
                call_span.in_scope(|| owes_nothing(&body, status, &handle));
                // A backend that writes what it is handed would put this body on the wire after the
                // head, where a client reads it as the start of the next response.
                if carries_none(status) { HttpBody::empty() } else { body }
            } else {
                body.tracked(handle.clone())
            };
            HttpBody::new(ExecBody::new(body, exec, handle, app, permit, unwritten))
        })
    }

    /// The answer to a path [`malformed`] refuses, before any entry runs; `None` for any other.
    /// Under `Miss::Forward` a path no route or upgrade path of the app matches, its segments
    /// compared as received, is the host's and is answered forwardable, untouched. Any other is
    /// the app's and answers the 400 with the headers the `Cors` values `apply_value` was given add.
    fn refused(&self, req: &Request, tracking: &Tracking) -> Option<Response> {
        let mut refused = malformed(req.path(), &self.config)?;
        if self.forward && !self.routes(req) {
            tracking.route(Routing::NotFound);
            return Some(self.forwardable());
        }
        self.stage.decorate_refusal(req, &mut refused);
        Some(refused)
    }

    /// Whether a route of the app matches `req`'s path, whatever the method, or an upgrade path
    /// matches an `Upgrade` request's: a path outside the embedding's prefix matches none.
    fn routes(&self, req: &Request) -> bool {
        if req.head.extensions.get::<crate::embed::OutsidePrefix>().is_some() {
            return false;
        }
        let upgrade = req.headers().contains_key(UPGRADE) && self.upgrades.iter().any(|(path, _)| path.matches(req.path()).is_some());
        upgrade || !matches!(self.router.route(req.method(), req.path()), Routed::NotFound)
    }

    /// The unscoped sub-step, routing after it.
    fn unscoped(self: &Arc<Self>, exec: Arc<Execution>, req: Request, call_span: Span, tracking: Arc<Tracking>) -> BoxFuture<'static, Response> {
        let steps = self.stage.runnable();
        let at = (!steps.is_empty()).then(|| StageCx {
            service: Arc::clone(self),
            exec: exec.handle(),
            head: Arc::new(RequestHead { parts: req.head.clone() }),
            conn: req.conn.clone(),
            route: None,
        });
        let this = Arc::clone(self);
        let end: Rest = Box::new(move |req| this.route(exec, req, call_span, tracking));
        match at {
            Some(at) => pre_dispatch::run(Arc::new(at), steps, 0, req, end),
            None => end(req),
        }
    }

    fn route(self: Arc<Self>, exec: Arc<Execution>, req: Request, call_span: Span, tracking: Arc<Tracking>) -> BoxFuture<'static, Response> {
        Box::pin(async move {
            if let Some(refused) = malformed(req.path(), &self.config) {
                tracing::warn!(path = req.path(), "an unscoped pre-dispatch entry rewrote the path to one refused before routing; answered 400");
                return refused;
            }
            exec.seed(RequestHead { parts: req.head.clone() });
            let outside = req.head.extensions.get::<crate::embed::OutsidePrefix>().is_some();
            if !outside && req.headers().contains_key(UPGRADE) {
                let taker = self.upgrades.iter().find(|(path, _)| path.matches(req.path()).is_some()).map(|(_, taker)| Arc::clone(taker));
                if let Some(taker) = taker {
                    let limit = self.config.max_body;
                    let req = narrowed(req, limit);
                    let serving = ServingConfig(Arc::clone(&self.config));
                    let marks = Arc::clone(&tracking);
                    let end: Rest = Box::new(move |req| {
                        let mut req = narrowed(req, limit);
                        req.head.extensions.insert(serving);
                        let answer = taker.upgrade(req);
                        Box::pin(async move {
                            let response = answer.await;
                            if response.status() == StatusCode::SWITCHING_PROTOCOLS {
                                marks.switched.store(true, Ordering::Release);
                            }
                            response
                        })
                    });
                    return self.unrouted(&exec.handle(), req, end).await;
                }
            }
            let routed = match self.router.route(req.method(), req.path()) {
                _ if outside => Err(Miss::NotFound),
                Routed::Found { target, params, head_from_get } => Ok((Arc::clone(target), params, head_from_get)),
                Routed::NotFound => Err(Miss::NotFound),
                Routed::MethodNotAllowed { allow } => Err(Miss::MethodNotAllowed(allow)),
                Routed::NotImplemented => Err(Miss::NotImplemented),
                Routed::Options { allow, route } => Err(Miss::Options(allow, route)),
            };
            let miss = match routed {
                Ok((target, params, head_from_get)) => {
                    tracking.route(Routing::Matched { route: Arc::clone(&target.route), handler: Arc::clone(target.handler.info()) });
                    let req = narrowed(req, target.max_body);
                    return self.found(&exec, req, target, params, head_from_get, &call_span).await;
                }
                Err(miss) => miss,
            };
            tracking.route(match &miss {
                Miss::NotFound => Routing::NotFound,
                Miss::Options(_, route) => Routing::Options { route: Arc::clone(route) },
                Miss::MethodNotAllowed(_) => Routing::MethodNotAllowed,
                Miss::NotImplemented => Routing::MethodNotImplemented,
            });
            let handle = exec.handle();
            let req = narrowed(req, self.config.max_body);
            // Under `Miss::Forward` a path no route matches belongs to the host when it can route
            // the request again, and the host protects its own routes: no scoped entry speaks for
            // them. A miss the app answers itself, its body read or its path rewritten, runs them.
            if outside || (matches!(miss, Miss::NotFound) && tracking.forwardable(&req)) {
                return self.unmatched(&exec, req, miss, &tracking).await;
            }
            let this = Arc::clone(&self);
            let at = Arc::clone(&exec);
            let end: Rest = Box::new(move |req| Box::pin(async move { this.unmatched(&at, req, miss, &tracking).await }));
            self.unrouted(&handle, req, end).await
        })
    }

    /// The scoped entries whose scope matches the path of a request no route matched, then `end`.
    /// Their failures are offered to the global error handlers only, no handler having matched.
    fn unrouted(self: &Arc<Self>, exec: &ExecutionRef, req: Request, end: Rest) -> BoxFuture<'static, Response> {
        let steps = self.stage.unrouted().runnable(&req);
        if steps.is_empty() {
            return end(req);
        }
        let at = StageCx {
            service: Arc::clone(self),
            exec: exec.clone(),
            head: Arc::new(RequestHead { parts: req.head.clone() }),
            conn: req.conn.clone(),
            route: None,
        };
        pre_dispatch::run(Arc::new(at), steps, 0, req, end)
    }

    /// A miss's answer: forwardable under `Miss::Forward` when nothing changed the request,
    /// otherwise offered to the global error handlers.
    async fn unmatched(&self, exec: &Arc<Execution>, req: Request, miss: Miss, tracking: &Tracking) -> Response {
        if matches!(miss, Miss::NotFound) && self.forward {
            if tracking.forwardable(&req) {
                return self.forwardable();
            }
            tracing::warn!(
                path = req.path(),
                "a miss under `Miss::Forward` is answered 404 by the app: a pre-dispatch entry read the body or rewrote the path, \
                 so the host cannot route the request again"
            );
        }
        self.miss(exec, req, miss).await
    }

    async fn found(
        self: &Arc<Self>,
        exec: &Arc<Execution>,
        req: Request,
        target: Arc<RouteTarget>,
        params: PathParams,
        head_from_get: bool,
        call_span: &Span,
    ) -> Response {
        exec.route_to(target.handler.module());
        let handle = exec.handle();
        call_span.record(span::HTTP_ROUTE, &*target.route);
        call_span.record(span::OTEL_NAME, field::display(RouteName { method: req.method(), pattern: &target.route }));
        call_span.record(span::HANDLER, field::display(HandlerName(&target.handler)));
        let timeout = target.timeout;
        let response = match timeout {
            None => self.scoped(Arc::clone(exec), req, target, params).await,
            Some(after) => self.timed(Arc::clone(exec), req, target, params, after).await,
        };
        if head_from_get {
            owes_nothing(response.body(), response.status(), &handle);
            without_body(response)
        } else {
            response
        }
    }

    /// The scoped sub-step and `dispatch`, raced against the route's timeout.
    async fn timed(
        self: &Arc<Self>,
        holder: Arc<Execution>,
        req: Request,
        target: Arc<RouteTarget>,
        params: PathParams,
        after: Duration,
    ) -> Response {
        // The pipeline owns the request, and a timeout drops it with the request inside.
        let head = Arc::new(RequestHead { parts: req.head.clone() });
        let conn = req.conn.clone();
        let exec = holder.handle();
        let pipeline = self.scoped(holder, req, Arc::clone(&target), params.clone());
        match race(pipeline, self.timer.sleep(after), &exec).await {
            Raced::Done(response, deadline) => response.map(|body| body.rewrapped(|inner| TimedBody { inner, deadline, exec })),
            Raced::Expired => self.expired(&exec, head, conn, &target, params).await,
        }
    }

    /// A route timeout that passed before an answer: the error handlers receive `Timeout` with a
    /// context built from the head as the scoped sub-step received it, no body and no upgrade.
    /// What they answer, or the error they return rendered as it stands, is the response; with
    /// none by the end of the grace, the canonical 504 is, and the headers they wrote are dropped.
    /// The grace bounds the body too: it is read under what remains of it and, ending in time,
    /// written whole with its exact length. A body whose end is reached on the first poll is
    /// already produced and is written whatever its size; one the server waits on is held to
    /// [`BUFFER_CAP`], 1 MiB. The first poll reads at most [`FRAMES_PER_POLL`] frames, so a body of
    /// 33 or more frames over 1 MiB is one the server waits on and answers 504 even when every
    /// frame is ready. A body still open when the grace runs out, an `Sse` among them, was
    /// not a single reply produced in time, and neither was a waited-on body that yields more than
    /// the cap before it ends: each is dropped for the same 504, logged at `warn`.
    async fn expired(&self, exec: &ExecutionRef, head: Arc<RequestHead>, conn: ConnInfo, target: &RouteTarget, params: PathParams) -> Response {
        let route = MatchedRoute {
            handler: target.handler.clone(),
            pattern: Arc::clone(&target.pattern),
            params,
            max_body: target.max_body,
        };
        let cx = self.context(exec, head, conn, Some(route), None);
        let recovering = ulo::recover(Some(&target.handler), exec, &cx, Box::new(render::timed_out()));
        let mut grace = self.config.grace().map(|grace| self.timer.sleep(grace));
        let Some(outcome) = within(recovering, grace.as_mut()).await else {
            return render::problem(&render::timed_out(), &self.config);
        };
        let response = match outcome {
            Ok(response) => response,
            Err(err) => render::render_as_is(err, cx.app(), &self.config),
        };
        match completed(response, exec, grace.as_mut()).await {
            Ok(response) => merge_headers(&cx, response),
            Err(Incomplete::Open) => {
                tracing::warn!(
                    route = &*target.route,
                    "an error handler answered a timed-out call with a stream; the stream was ended at the deadline"
                );
                render::problem(&render::timed_out(), &self.config)
            }
            Err(Incomplete::Oversized) => {
                tracing::warn!(
                    route = &*target.route,
                    limit = BUFFER_CAP,
                    "an error handler answered a timed-out call with a body larger than the buffer for a reply after the deadline; it was dropped at the deadline"
                );
                render::problem(&render::timed_out(), &self.config)
            }
            Err(Incomplete::Failed(err)) => {
                tracing::debug!(error = %err, "the response an error handler answered a timed-out call with failed while it was read");
                render::problem(&render::timed_out(), &self.config)
            }
        }
    }

    /// The scoped sub-step, `dispatch` after it.
    fn scoped(self: &Arc<Self>, exec: Arc<Execution>, req: Request, target: Arc<RouteTarget>, params: PathParams) -> BoxFuture<'static, Response> {
        let steps = target.stage.runnable(&req);
        if steps.is_empty() {
            return self.dispatch(exec, req, target, params);
        }
        let at = StageCx {
            service: Arc::clone(self),
            exec: exec.handle(),
            head: Arc::new(RequestHead { parts: req.head.clone() }),
            conn: req.conn.clone(),
            route: Some((Arc::clone(&target), params.clone())),
        };
        let this = Arc::clone(self);
        let end: Rest = Box::new(move |req| this.dispatch(exec, req, target, params));
        pre_dispatch::run(Arc::new(at), steps, 0, req, end)
    }

    fn dispatch(self: &Arc<Self>, holder: Arc<Execution>, req: Request, target: Arc<RouteTarget>, params: PathParams) -> BoxFuture<'static, Response> {
        let this = Arc::clone(self);
        Box::pin(async move {
            let Request { head, body, conn, .. } = req;
            // A body a scoped entry replaced is held to the route's limit as the one it replaced.
            let body = body.capped(target.max_body);
            // The handler's `Dep<RequestHead>` and its `cx.head()` are one head: the request as
            // the scoped entries left it.
            holder.seed(RequestHead { parts: head.clone() });
            let exec = holder.handle();
            let undecodable = params.undecodable.clone();
            let route = MatchedRoute {
                handler: target.handler.clone(),
                pattern: Arc::clone(&target.pattern),
                params,
                max_body: target.max_body,
            };
            let cx = this.context(&exec, Arc::new(RequestHead { parts: head }), conn, Some(route), Some(body));
            let call = Arc::clone(&target.call);
            // A parameter that decodes to no UTF-8 fails where a `Path<T>` would, after the
            // guards and inside the interceptors, whatever the handler reads.
            let answered = match undecodable {
                None => ulo::dispatch(&target.handler, &exec, &cx, move |cx| (*call)(cx)).await,
                Some(name) => ulo::dispatch(&target.handler, &exec, &cx, move |cx| undecodable_param(cx, name)).await,
            };
            let response = match answered {
                Ok(response) => response,
                Err(err) => render::render_error(err, &exec, cx.app(), &this.config),
            };
            merge_headers(&cx, response)
        })
    }

    /// The 404 a forwardable miss answers, with [`Forwardable`] in its extensions for the
    /// adapter. It skips the error handlers: the host routes the request again, and a host that
    /// does not still sends a 404.
    fn forwardable(&self) -> Response {
        let mut response = render::problem(&NoRoute::error(), &self.config);
        response.extensions_mut().insert(Forwardable { _private: () });
        response
    }

    async fn miss(&self, holder: &Arc<Execution>, req: Request, miss: Miss) -> Response {
        let err: BoxError = match miss {
            Miss::Options(allow, _) => return options(allow),
            Miss::NotFound => Box::new(NoRoute::error()),
            Miss::MethodNotAllowed(allow) => Box::new(MethodNotAllowed::new(req.head.method.clone(), allow).into_error()),
            Miss::NotImplemented => Box::new(MethodNotImplemented::error(req.head.method.clone())),
        };
        let Request { head, body, conn, .. } = req;
        let body = body.capped(self.config.max_body);
        holder.seed(RequestHead { parts: head.clone() });
        let exec = &holder.handle();
        let cx = self.context(exec, Arc::new(RequestHead { parts: head }), conn, None, Some(body));
        let response = match ulo::recover::<Http>(None, exec, &cx, err).await {
            Ok(response) => response,
            Err(err) => render::render_error(err, exec, cx.app(), &self.config),
        };
        merge_headers(&cx, response)
    }

    /// A request's context, as `dispatch` and the error handlers read it.
    pub(crate) fn context(
        &self,
        exec: &ExecutionRef,
        head: Arc<RequestHead>,
        conn: ConnInfo,
        route: Option<MatchedRoute>,
        body: Option<HttpBody>,
    ) -> HttpCx {
        HttpCx {
            inner: Arc::new(CxInner {
                exec: exec.clone(),
                app: self.app.clone(),
                head,
                conn,
                route,
                body: Mutex::new(BodySlot::new(body)),
                response_headers: Mutex::new(HeaderMap::new()),
                config: Arc::clone(&self.config),
                mount: Arc::clone(&self.mount),
                timer: Arc::clone(&self.timer),
            }),
        }
    }
}

/// `cx`'s response headers added to `response`, a name the response already carries keeping the
/// response's values.
pub(crate) fn merge_headers(cx: &HttpCx, mut response: Response) -> Response {
    let written = std::mem::take(&mut *cx.response_headers());
    let headers = response.headers_mut();
    let mut name: Option<HeaderName> = None;
    let mut keep = false;
    // A `HeaderMap` yields a name with its first value and `None` with each further one.
    for (next, value) in written {
        if let Some(next) = next {
            keep = !headers.contains_key(&next);
            name = Some(next);
        }
        if let (true, Some(name)) = (keep, &name) {
            headers.append(name.clone(), value);
        }
    }
    response
}

/// The 500 that replaces a final 1xx no `UpgradeHandler` answered, logged at `error` naming what
/// routing decided. A backend writes a 101 as a protocol switch and hands the connection to
/// whoever holds its upgrade future, and a 100, 102 or 103 as an interim answer after which the
/// client reads the next response on the connection as this request's, so a route reflecting a
/// status would let a client take over the connection or desynchronise it. `100 Continue` is the
/// backend's answer to `Expect`, never a handler's.
fn interim_refused(status: StatusCode, tracking: &Tracking, config: &HttpConfig) -> Response {
    match tracking.routing.get() {
        Some(Routing::Matched { route, handler }) => tracing::error!(
            status = status.as_u16(),
            route = &**route,
            handler = %format_args!("{}::{}", handler.controller(), handler.name()),
            module = %handler.module_name(),
            "a handler answered with a 1xx status, which only an upgrade handler's 101 may be; answered 500"
        ),
        routing => tracing::error!(
            status = status.as_u16(),
            routing = ?routing.unwrap_or(&Routing::Unrouted),
            "a pre-dispatch entry or an error handler answered with a 1xx status, which only an upgrade handler's 101 may be; answered 500"
        ),
    }
    render::problem(&CallError::new(ErrorKind::Internal, "internal error"), config)
}

/// `pending`, yielding the connection only when the response handed to the backend is an
/// `UpgradeHandler`'s 101; otherwise the connection the backend hands over is dropped, which
/// closes it.
fn gated(pending: OnUpgrade, tracking: Arc<Tracking>) -> OnUpgrade {
    OnUpgrade::new(async move {
        let upgraded = pending.await?;
        if tracking.handed.load(Ordering::Acquire) {
            Ok(upgraded)
        } else {
            Err("the request was not answered with an upgrade handler's 101, so its connection is not handed over".into())
        }
    })
}

/// The 400 a path refused before routing answers: one holding a `.` or `..` segment, or a `\`
/// raw or as `%5C`.
fn malformed(path: &str, config: &HttpConfig) -> Option<Response> {
    if has_dot_segment(path) {
        return Some(render::dot_segment(config));
    }
    has_backslash(path).then(|| render::backslash(config))
}

/// The call a route runs in place of its handler when the path parameter `name` decodes to bytes
/// that are not UTF-8: `ExtractError::Malformed` naming `path`, 400 unless an error handler
/// claims it. The message names the parameter and holds none of its bytes.
fn undecodable_param(cx: HttpCx, name: Arc<str>) -> BoxFuture<'static, Result<Response, BoxError>> {
    Box::pin(async move {
        let text = format!("the path parameter `{name}` is not UTF-8 once percent-decoded");
        let source = cx.app().redact_as(BoxError::from(text.clone()), text);
        Err(BoxError::from(ExtractError::malformed("path", source)))
    })
}

/// `req` with its body held to `limit` bytes from here on, the bytes an unscoped entry read before
/// routing counted.
fn narrowed(mut req: Request, limit: u64) -> Request {
    req.body = std::mem::take(&mut req.body).capped(limit);
    req
}

/// 204 with `Allow`: `OPTIONS` on a path whose routes have no `OPTIONS` handler.
fn options(allow: HeaderValue) -> Response {
    let mut response = Response::new(HttpBody::empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    response.headers_mut().insert(ALLOW, allow);
    response
}

/// Whether `ExecBody` would end `response`'s body with the drain's error frame at its first poll:
/// a body of no known length that the backend writes, so not a `HEAD` answer's or one its status
/// forbids.
fn cut_at_first_poll(response: &Response, method: &Method) -> bool {
    response.body().size_hint().exact().is_none() && *method != Method::HEAD && !carries_none(response.status())
}

/// Whether `status` forbids content: 1xx, 204 and 304 (RFC 9110 §6.4.1).
fn forbids_body(status: StatusCode) -> bool {
    status.is_informational() || status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED
}

/// Whether a response of `status` reaches the backend with an empty body: one [`forbids_body`]
/// covers, and 205, which RFC 9110 §15.3.6 forbids to generate content and which, unlike a 204,
/// may say `Content-Length: 0`.
fn carries_none(status: StatusCode) -> bool {
    forbids_body(status) || status == StatusCode::RESET_CONTENT
}

/// 400 with `Connection: close` for an HTTP/1.x request two readers can read differently, answered
/// before an execution opens, offered to no error handler and seen by no pre-dispatch entry, with
/// `Routing::Unrouted`: one with more than one `Host` line, one carrying `Content-Length` beside
/// `Transfer-Encoding` (RFC 9112 §3.2, §6.3), and a WebSocket handshake, a request whose `Upgrade`
/// lists `websocket`, carrying `Transfer-Encoding`. The close is what §6.3 requires of the second:
/// whatever the backend read of the body, the connection is not read again. hyper drops the
/// `Content-Length` of such a request as it parses the head and closes the connection after
/// answering it with anything but a 101, so on hyper and the hosts built on it the request arrives
/// here with its `Transfer-Encoding` alone and is read by it. A handshake has no body, and a 101
/// hands the connection over unread, so a handshake carrying `Transfer-Encoding` is refused
/// whether or not it carried `Content-Length`, which hyper has dropped by then. HTTP/2 carries the
/// authority in `:authority`, and an h2 server refuses `Transfer-Encoding` before the service sees
/// the request. `ulo-ws-hyper` answers a handshake on its own port through it as well
/// (`__private::ambiguous_head`).
pub(crate) fn ambiguous(version: Version, headers: &HeaderMap, config: &HttpConfig) -> Option<Response> {
    let why = ambiguity(version, headers)?;
    tracing::debug!(reason = why, "a request was refused before routing: answered 400 and the connection closed");
    Some(refused_and_closed(why, version, config))
}

/// Which of [`ambiguous`]'s rules a request breaks, as the refusal's detail.
pub(crate) fn ambiguity(version: Version, headers: &HeaderMap) -> Option<&'static str> {
    if version > Version::HTTP_11 {
        return None;
    }
    if headers.get_all(HOST).iter().nth(1).is_some() {
        Some("the request carries more than one `Host` line")
    } else if headers.contains_key(CONTENT_LENGTH) && headers.contains_key(TRANSFER_ENCODING) {
        Some("the request carries `Content-Length` beside `Transfer-Encoding`")
    } else if headers.contains_key(TRANSFER_ENCODING) && lists_websocket(headers) {
        Some("a WebSocket handshake carries `Transfer-Encoding`")
    } else {
        None
    }
}

/// The 400 problem document with detail `why`, `Connection: close`, the request's `version` and
/// `Routing::Unrouted`.
fn refused_and_closed(why: &str, version: Version, config: &HttpConfig) -> Response {
    let mut refused = render::problem(&CallError::new(ErrorKind::BadRequest, why), config);
    refused.headers_mut().insert(CONNECTION, HeaderValue::from_static("close"));
    // hyper reads the response's version to decide the connection's persistence: an HTTP/1.1
    // answer to an HTTP/1.0 request asking for `keep-alive` has its `close` replaced.
    *refused.version_mut() = version;
    refused.extensions_mut().insert(Routing::Unrouted);
    refused
}

/// Whether an HTTP/1.x request's body is framed by `Transfer-Encoding`: a 101 to it would hand the
/// connection over with the body unread. HTTP/2 carries no `Transfer-Encoding`.
fn framed_by_transfer_encoding(version: Version, headers: &HeaderMap) -> bool {
    version <= Version::HTTP_11 && headers.contains_key(TRANSFER_ENCODING)
}

/// Whether an `Upgrade` line lists `websocket`, ignoring case (RFC 9110 §7.8).
pub(crate) fn lists_websocket(headers: &HeaderMap) -> bool {
    headers
        .get_all(UPGRADE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|item| item.trim().eq_ignore_ascii_case("websocket"))
}

/// Reports `Completed` for a stream the backend never writes, on a `HEAD` answer or a status that
/// forbids content: the response owes the client no body, so its head is all it delivers, and a
/// `CutOff` would read as a client that missed part of it. A status that forbids content carrying
/// a stream is the handler's mistake and is logged at `warn`; a `HEAD` answer carrying the `GET`
/// answer's stream is not one. A body of known length reports nothing, as it does when written.
fn owes_nothing(body: &HttpBody, status: StatusCode, exec: &ExecutionRef) {
    if !body.streams() {
        return;
    }
    if carries_none(status) {
        tracing::warn!(status = status.as_u16(), "a response carried a streaming body its status forbids; the body was discarded");
    }
    exec.report_stream_end(StreamOutcome::Completed);
}

/// `response` without its body: RFC 9110 has a `HEAD` answer carry the `GET` answer's headers and
/// no content, a known length kept as `Content-Length`. A 1xx or 204 answer must not carry
/// `Content-Length` (RFC 9110 §8.6), and a 304 may carry only the length a 200 would have had,
/// which the dropped body does not establish, so none of those gains one.
fn without_body(response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    if !forbids_body(parts.status) && !parts.headers.contains_key(CONTENT_LENGTH)
        && let Some(length) = body.size_hint().exact()
    {
        parts.headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
    }
    Response::from_parts(parts, HttpBody::empty())
}

enum Raced {
    /// The pipeline answered first; the sleep, still pending, goes on with the body.
    Done(Response, Option<BoxFuture<'static, ()>>),
    Expired,
}

/// `pipeline` raced against the route's timeout. The pipeline is polled first, so an answer ready
/// in the poll the sleep fires in counts as answered; when the sleep wins, `exec` is cancelled
/// with `CancelReason::Deadline` and the pipeline then dropped at its current await, so a handler's
/// future dropped there reads the reason.
async fn race(mut pipeline: BoxFuture<'static, Response>, sleep: BoxFuture<'static, ()>, exec: &ExecutionRef) -> Raced {
    let mut sleep = Some(sleep);
    poll_fn(move |cx| {
        if let Poll::Ready(response) = pipeline.as_mut().poll(cx) {
            return Poll::Ready(Raced::Done(response, sleep.take()));
        }
        match sleep.as_mut().map(|sleep| sleep.as_mut().poll(cx)) {
            Some(Poll::Ready(())) => {
                exec.cancel_with(CancelReason::Deadline);
                Poll::Ready(Raced::Expired)
            }
            _ => Poll::Pending,
        }
    })
    .await
}

/// Whether `exec` was cancelled by the end of the drain (`CancelReason::Drain`).
fn by_drain(exec: &ExecutionRef) -> bool {
    exec.cancel_reason() == Some(CancelReason::Drain)
}

/// `pipeline`, or `None` once the end of the drain has cancelled `exec` with `CancelReason::Drain`:
/// the call is abandoned, `pipeline` dropped at its current await so a handler's future dropped
/// there reads the reason, and its caller answers the 503 of a refusal. The pipeline is polled
/// first, so an answer ready in the poll the cancellation wakes, one the handler chose on
/// observing it included, is the call's answer.
async fn until_drained(pipeline: impl Future<Output = Response>, exec: &ExecutionRef) -> Option<Response> {
    let mut pipeline = pin!(pipeline);
    let mut cancelled = pin!(exec.cancelled());
    let mut watching = true;
    poll_fn(|cx| {
        if let Poll::Ready(response) = pipeline.as_mut().poll(cx) {
            return Poll::Ready(Some(response));
        }
        if watching && cancelled.as_mut().poll(cx).is_ready() {
            if by_drain(exec) {
                return Poll::Ready(None);
            }
            // A cancellation that is not the drain's leaves the pipeline to run on, and a resolved
            // listener is not polled again.
            watching = false;
        }
        Poll::Pending
    })
    .await
}

pin_project_lite::pin_project! {
    /// `fut`, cancelling `exec` with `CancelReason::Disconnected` when dropped before `fut`
    /// completes: the backend dropped the call before the response's head was produced, the peer
    /// having closed the connection or reset its HTTP/2 stream. The cancellation is written before
    /// `fut` drops, so a handler's future dropped inside it reads the reason. Once `fut` has
    /// completed, the drop does nothing.
    struct CancelOnDrop<F> {
        #[pin]
        fut: F,
        exec: ExecutionRef,
        done: bool,
    }

    impl<F> PinnedDrop for CancelOnDrop<F> {
        fn drop(this: Pin<&mut Self>) {
            let this = this.project();
            if !*this.done {
                this.exec.cancel_with(CancelReason::Disconnected);
            }
        }
    }
}

impl<F: Future> Future for CancelOnDrop<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.project();
        let polled = this.fut.poll(cx);
        if polled.is_ready() {
            *this.done = true;
        }
        polled
    }
}

/// `fut` raced against the grace, polled first: `None` when the grace runs out, `fut` dropped at
/// its current await. With no grace, `fut` runs to its end.
async fn within<F: Future>(fut: F, mut grace: Option<&mut BoxFuture<'static, ()>>) -> Option<F::Output> {
    let mut fut = pin!(fut);
    poll_fn(move |cx| {
        if let Poll::Ready(output) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(output));
        }
        match grace.as_mut() {
            Some(sleep) => sleep.as_mut().poll(cx).map(|()| None),
            None => Poll::Pending,
        }
    })
    .await
}

/// Why the error handlers' response to a passed deadline is not written.
enum Incomplete {
    /// Its body was still open when the grace ran out.
    Open,
    /// Its body did not end on the first poll and yielded more than [`BUFFER_CAP`] before it ended.
    Oversized,
    /// Its body failed while it was read.
    Failed(BoxError),
}

/// The most `completed` buffers of a body it waits on in the error handlers' response to a passed
/// deadline, 1 MiB: a waited-on body past it is answered as a stream is, so an error handler cannot
/// make the server accumulate an unbounded body while it waits for the end. A body ended on the
/// first poll is not held to it: its frames were already produced.
const BUFFER_CAP: u64 = MB;

/// How many ready frames `completed` reads before it yields to the runtime, the first poll's
/// included: a body whose frames are always ready never returns `Pending` itself, and the grace's
/// timer only fires once the runtime gets to run its driver.
const FRAMES_PER_POLL: usize = 32;

/// The error handlers' response to a passed deadline with its body read under what remains of the
/// grace, buffered, its length then exact, its trailers kept. HTTP has no message boundaries, so a
/// body that completes is HTTP's single reply. A body whose end is reached on the first poll, at
/// most [`FRAMES_PER_POLL`] frames all ready, is buffered whatever its size: `Full` and any body
/// produced at once. Any other body is one the server waits on, buffered only within
/// [`BUFFER_CAP`], the bytes of the first poll counted.
async fn completed(response: Response, exec: &ExecutionRef, mut grace: Option<&mut BoxFuture<'static, ()>>) -> Result<Response, Incomplete> {
    let (parts, body) = response.into_parts();
    if body.is_end_stream() {
        return Ok(Response::from_parts(parts, body));
    }
    let hint = body.size_hint();
    // Wrapped here rather than by the service: a body this path does not write, still open at the
    // grace's end, over the cap or failing, is dropped before the service sees it, and reports
    // `CutOff` through this wrap. A body written as the buffered copy reports through the copy,
    // which reports first.
    let mut body = body.tracked(exec.clone());
    let mut data = BytesMut::new();
    let mut trailers = None;
    let mut waited = false;
    poll_fn(|cx| {
        let mut pending = false;
        for _ in 0..FRAMES_PER_POLL {
            match Pin::new(&mut body).poll_frame(cx) {
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Err(Incomplete::Failed(err))),
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(bytes) if waited && (data.len() + bytes.len()) as u64 > BUFFER_CAP => return Poll::Ready(Err(Incomplete::Oversized)),
                    Ok(bytes) => data.extend_from_slice(&bytes),
                    Err(frame) => {
                        trailers = frame.into_trailers().ok();
                        return Poll::Ready(Ok(()));
                    }
                },
                Poll::Pending => {
                    pending = true;
                    break;
                }
            }
            if body.is_end_stream() {
                return Poll::Ready(Ok(()));
            }
        }
        // Not ended on this poll: from here the body is one the server waits on.
        waited = true;
        if data.len() as u64 > BUFFER_CAP {
            return Poll::Ready(Err(Incomplete::Oversized));
        }
        if grace.as_mut().is_some_and(|sleep| sleep.as_mut().poll(cx).is_ready()) {
            return Poll::Ready(Err(Incomplete::Open));
        }
        // A pending body wakes the task itself. One still ready after `FRAMES_PER_POLL` frames is
        // polled again after the runtime's other work.
        if !pending {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    })
    .await?;
    // A body of unknown length is a stream: kept until the buffered copy is written, so its end is
    // reported then rather than when it was read.
    let read = hint.exact().is_none().then(|| Read { body, exec: exec.clone() });
    let data = Some(data.freeze()).filter(|data| !data.is_empty());
    Ok(Response::from_parts(parts, HttpBody::new(Buffered { data, trailers, read })))
}

/// A response body read whole: its data in one frame, then its trailers.
struct Buffered {
    data: Option<Bytes>,
    trailers: Option<HeaderMap>,
    read: Option<Read>,
}

/// The stream a [`Buffered`] body was read from, and its execution.
struct Read {
    body: HttpBody,
    exec: ExecutionRef,
}

/// Reports the stream's end as the buffered copy's write ended: `Completed` once every frame was
/// handed to the backend, `CutOff` when the backend dropped it before, the peer having left. The
/// first report stays, so the `Tracked` stream dropped after it, which read its own end, reports
/// nothing.
impl Drop for Buffered {
    fn drop(&mut self) {
        let Some(Read { body, exec }) = self.read.take() else { return };
        let outcome = if self.data.is_none() && self.trailers.is_none() {
            StreamOutcome::Completed
        } else {
            StreamOutcome::CutOff(exec.cancel_reason())
        };
        exec.report_stream_end(outcome);
        drop(body);
    }
}

impl http_body::Body for Buffered {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        if let Some(data) = this.data.take() {
            return Poll::Ready(Some(Ok(Frame::data(data))));
        }
        Poll::Ready(this.trailers.take().map(|trailers| Ok(Frame::trailers(trailers))))
    }

    fn is_end_stream(&self) -> bool {
        self.data.is_none() && self.trailers.is_none()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.data.as_ref().map_or(0, |data| data.len() as u64))
    }
}

/// A route's timeout passing after its answer began: the execution is cancelled with `Deadline`,
/// which a streaming body observes through `cancelled()`, and the body is otherwise left to end as
/// it ends.
struct TimedBody {
    inner: HttpBody,
    deadline: Option<BoxFuture<'static, ()>>,
    exec: ExecutionRef,
}

impl http_body::Body for TimedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        if let Some(deadline) = this.deadline.as_mut()
            && deadline.as_mut().poll(cx).is_ready()
        {
            this.deadline = None;
            this.exec.cancel_with(CancelReason::Deadline);
        }
        let frame = Pin::new(&mut this.inner).poll_frame(cx);
        if matches!(frame, Poll::Ready(None)) || this.inner.is_end_stream() {
            this.deadline = None;
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// The outermost response body: it keeps the execution and the in-flight permit until the
/// backend drops it, and a drop before the body's end is the peer leaving, so it fires
/// `CancelReason::Disconnected`. A body ending in an error frame was cut off by the server, not
/// the peer.
struct ExecBody {
    inner: HttpBody,
    /// The execution's holder, dropped after `inner`: the execution ends once the body has.
    _holder: Arc<Execution>,
    exec: ExecutionRef,
    /// The app, whose redaction a panic's message goes through.
    app: AppHandle,
    _permit: Permit,
    ended: bool,
    /// Resolves when the execution is cancelled; built when the body first waits.
    cancelled: Option<BoxFuture<'static, ()>>,
    /// The execution was cancelled, and not by the drain: `cancelled` has resolved and is dropped.
    settled: bool,
    /// The last poll answered `Pending`: the next poll continues that wait rather than starting a
    /// new one.
    waiting: bool,
}

impl ExecBody {
    /// A body that has nothing to write commits the answer here: the backend's write of the head,
    /// which follows, is the final one.
    fn new(inner: HttpBody, holder: Arc<Execution>, exec: ExecutionRef, app: AppHandle, permit: Permit, unwritten: bool) -> Self {
        let ended = unwritten || inner.is_end_stream();
        if ended {
            exec.commit();
        }
        ExecBody { inner, _holder: holder, exec, app, _permit: permit, ended, cancelled: None, settled: false, waiting: false }
    }

    /// The drain ended while the body was open: its stream is reported cut off by the drain, the
    /// body dropped without another poll, and the shutdown refusal is the error frame that ends it.
    fn cut_off(&mut self) -> BoxError {
        self.ended = true;
        self.exec.report_stream_end(StreamOutcome::CutOff(Some(CancelReason::Drain)));
        drop(std::mem::take(&mut self.inner));
        CallError::new(ErrorKind::Unavailable, render::SHUTTING_DOWN).into()
    }

    /// A panic in the body's `poll_frame`: the body is ended, its stream reported `CutOff`, the
    /// panicked body dropped without another poll, and the panic logged as `PanicRecovered` with
    /// stage `Handler`. Answers the error frame that ends the body, which the server observes as
    /// a body cut off by the server.
    fn recover(&mut self, payload: Box<dyn Any + Send>, cx: &mut Context<'_>) -> BoxError {
        self.ended = true;
        self.exec.report_stream_end(StreamOutcome::CutOff(self.exec.cancel_reason()));
        let panicked = std::mem::take(&mut self.inner);
        // A stream that panicked may panic again in its drop.
        let _ = catch_unwind(AssertUnwindSafe(move || drop(panicked)));
        let error = panic_recovered(&self.app, payload, cx);
        tracing::error!(error = %error, "a response body panicked while it was written; it ends with an error frame");
        error
    }
}

/// `payload` as `PanicRecovered` with stage `Handler`, its message redacted: resumed inside
/// `AppHandle::catch_panic`, which builds it. Resuming runs no panic hook, so the panic is
/// reported once, where it happened.
fn panic_recovered(app: &AppHandle, payload: Box<dyn Any + Send>, cx: &mut Context<'_>) -> BoxError {
    let mut caught = pin!(app.catch_panic(DispatchStage::Handler, async move { rethrow(payload) }));
    // One poll completes this: `catch_panic` polls the inner future under `catch_unwind` with no
    // await before it, and the inner future resumes the panic on its first poll. `poll_frame` is
    // synchronous and cannot wait for a second poll, so an await added in the block above, or in
    // `catch_panic` ahead of the inner poll, returns `Pending` here, and the panic is then
    // reported by the fallback below with its stage and redaction lost.
    match caught.as_mut().poll(cx) {
        Poll::Ready(Err(error)) => error,
        _ => BoxError::from("a response body panicked"),
    }
}

fn rethrow(payload: Box<dyn Any + Send>) -> Result<(), BoxError> {
    resume_unwind(payload)
}

impl http_body::Body for ExecBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        // A stream still open when the drain ends is cut off, not completed: the error frame makes
        // the backend close the connection (HTTP/1.1) or reset the stream (HTTP/2) rather than
        // write the terminating chunk or `END_STREAM`. A body of known length is written whole.
        // The body is polled before the cancellation, so a frame ready in the poll the
        // cancellation wakes goes out; a wait that begins once the drain has cancelled the call
        // takes no further frame, which ends a body whose frames are always ready.
        let watching = !this.ended && !this.settled && this.inner.size_hint().exact().is_none();
        if watching && !this.waiting && by_drain(&this.exec) {
            return Poll::Ready(Some(Err(this.cut_off())));
        }
        // The body is never polled again after a panic: `recover` replaces it.
        let frame = match catch_unwind(AssertUnwindSafe(|| Pin::new(&mut this.inner).poll_frame(cx))) {
            Ok(frame) => frame,
            Err(payload) => return Poll::Ready(Some(Err(this.recover(payload, cx)))),
        };
        // The answer commits as its last frame, or its clean end, is handed to the backend to write.
        // An end polled after an error frame commits nothing: the body was cut off.
        match &frame {
            Poll::Ready(None) => {
                if !this.ended {
                    this.exec.commit();
                }
                this.ended = true;
            }
            Poll::Ready(Some(Err(_))) => this.ended = true,
            Poll::Ready(Some(Ok(_))) if this.inner.is_end_stream() => {
                this.ended = true;
                this.exec.commit();
            }
            Poll::Ready(Some(Ok(_))) => {}
            Poll::Pending => {
                if watching {
                    let exec = &this.exec;
                    let cancelled = this.cancelled.get_or_insert_with(|| {
                        let exec = exec.clone();
                        Box::pin(async move { exec.cancelled().await })
                    });
                    if cancelled.as_mut().poll(cx).is_ready() {
                        if by_drain(exec) {
                            return Poll::Ready(Some(Err(this.cut_off())));
                        }
                        // Cancelled for another reason, which leaves the body to run on; a
                        // resolved listener is not polled again.
                        this.settled = true;
                        this.cancelled = None;
                    }
                }
            }
        }
        this.waiting = frame.is_pending();
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for ExecBody {
    // Runs before `inner` drops, so a `Tracked` stream inside reports the reason.
    fn drop(&mut self) {
        if !self.ended {
            self.exec.cancel_with(CancelReason::Disconnected);
        }
    }
}

/// The span's display name, `GET /users/{id}`.
struct RouteName<'a> {
    method: &'a Method,
    pattern: &'a str,
}

impl fmt::Display for RouteName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.method, self.pattern)
    }
}

/// The span's `ulo.handler`: `UsersController::get`.
struct HandlerName<'a>(&'a MountedHandler<Http>);

impl fmt::Display for HandlerName<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}::{}", self.0.controller(), self.0.name())
    }
}

/// A request body under `Miss::Forward`, recording whether anything polled it: a body read in
/// part cannot be handed back to the host.
struct Watched {
    inner: HttpBody,
    polled: Arc<AtomicBool>,
}

impl http_body::Body for Watched {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        self.polled.store(true, Ordering::Release);
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
