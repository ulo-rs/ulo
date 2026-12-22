//! The one middleware stage, pre-dispatch, declared in module metadata.
//!
//! It runs in two sub-steps, because a path rewrite has to happen before route matching while a
//! scoped entry's failure is offered to the matched handler's error handlers:
//! 1. Unscoped entries, in the order written, modules in collection order. They can rewrite the
//!    path, they see misses, and they can answer without calling `next`.
//! 2. The route is matched and the execution routed to the controller's module
//!    (`Execution::route_to`); then the entries whose scope matches the request path run, the
//!    path the router matched. A request no route matches runs them too, before its 404, 405, 501
//!    or `OPTIONS` answer and before an upgrade handler takes it, so whether an entry runs never
//!    depends on the route table. In an embedding under `Miss::Forward`, a request no route
//!    matches runs none when the host can route it again: the host protects its own paths.
//!
//! Then `dispatch`. Both sub-steps run inside the error chain: an entry's `Err`, a middleware's or
//! a tower layer's, reaches the error handlers as a `BoxError` and its panic as `PanicRecovered`;
//! on a miss only the global error handlers apply. A request that arrives with no execution to
//! open, during the drain, never reaches the stage.
//!
//! There is no per-module middleware: auth for a group of routes is a scoped entry, which runs
//! before guards and can set `CurrentUser`; logging or transforming a module's responses is an
//! interceptor; rejecting a request is a guard.
//!
//! One stage type serves HTTP and gRPC: `PreDispatch` is HTTP's and `PreDispatch<Grpc>`
//! gRPC's, each a distinct metadata key its own server reads. A transport other than `ulo-http`
//! runs its stage through [`Stage`], handing each run a [`StageHost`] that renders a failure on
//! its wire.

use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use http::Method;
use ulo::{
    AppHandle, BoxError, BoxFuture, Dep, Dependencies, DispatchStage, ExecutionRef, LookupError, Meta, ModuleRef, TypeName,
    Unreached,
};
use ulo_transport::prepare::Failure;

use crate::body::HttpBody;
use crate::cors::Cors;
use crate::cx::{MatchedRoute, PathParams};
use crate::middleware::{ErasedMiddleware, Middleware, Next};
use crate::render;
use crate::request::{ConnInfo, Request};
use crate::response::Response;
use crate::router::RouteTarget;
use crate::router::pattern::{Pattern, ScopePattern, unreachable};
use crate::service::{ServiceInner, merge_headers};
use crate::tower_bridge::{Continuation, ErasedLayer, LayerOf, LayeredService, Service};
use crate::transport::{Http, HttpCarried, RequestHead};

/// The pre-dispatch stage's entries one module declares:
///
/// ```ignore
/// # // reason: names tower-http layers and an application's middleware types, none of which this crate depends on
/// m.meta::<ulo_http::PreDispatch>()
///     .apply_value(Cors::new().allow_origin("https://app.example").allow_credentials(true))
///     .apply::<RequestId>()                                           // unscoped: every request, misses included
///     .layer(TraceLayer::new_for_http())                              // tower, unscoped
///     .layer(HostAuthLayer::new()).supplies::<CurrentUser>()          // inserts `CurrentUser`
///     .layer_for(["/files/*"], RequestBodyLimitLayer::new(50 * MB))   // tower, scoped by route pattern
///     .apply_for::<ApiKeyAuth>(["/admin/*"]).exclude(["/admin/health"])
///     .adopt::<CurrentUser>();                                        // into the execution, as `Ext<CurrentUser>`
/// ```
///
/// A scope is a route pattern whose last segment may be `*`, matched against the request path,
/// routed or not: `apply_for::<ApiKeyAuth>(["/admin/*"])` runs for `/admin/users` and for an
/// unrouted `/admin/x` alike, except in an embedding under `Miss::Forward`, where an unrouted path
/// the host can route again is the host's and runs no scoped entry. `exclude` removes the paths it
/// matches from the entry written before it. A scoped entry's scopes and exclusions read the path
/// the router matched; an unscoped entry's `exclude`, which runs before routing, reads the path as
/// that entry receives it. The middleware types an entry names are declared as its dependencies, so
/// `wire()` checks that the declaring module sees them.
///
/// A request the server refuses before the stage reaches no entry: one over the in-flight bound or
/// arriving during the drain (503), one whose head two readers could read differently, and one
/// whose path holds a `.` or `..` segment or a `\` (400).
///
/// `prepare` refuses a scope or an exclusion that does not parse or whose static segment holds a
/// `\`, raw or as `%5C`, which no request reaching the stage holds, a scoped entry naming no pattern,
/// a scope that matches no path a route of the table matches once the entry's exclusions are
/// taken out, naming the entry's declaring location and the scope it wrote, an `exclude` or a
/// `supplies` written before any entry, a `supplies`
/// written after an `adopt`, and a `Cors` value the Fetch specification forbids.
///
/// `T` is the transport whose server runs the entries: `Http` unwritten, and `ulo_grpc::Grpc` for
/// gRPC's stage, `ulo_grpc::PreDispatch`, scoped by method path (`/users.v1.UserService/*`). An
/// entry declared for one never runs on the other.
pub struct PreDispatch<T = Http> {
    pub(crate) entries: Vec<Entry>,
    /// Where `exclude` was called with no entry before it, for `prepare` to report.
    pub(crate) stray_excludes: Vec<&'static Location<'static>>,
    /// Where `supplies` was called with no entry before it, for `prepare` to report.
    pub(crate) stray_supplies: Vec<&'static Location<'static>>,
    /// Where `supplies` was called after an `adopt` entry, for `prepare` to report. The
    /// declaration is kept off the entry, so the embedding's check never counts it.
    pub(crate) adopt_supplies: Vec<&'static Location<'static>>,
    _transport: PhantomData<fn() -> T>,
}

impl<T: HttpCarried> Default for PreDispatch<T> {
    fn default() -> Self {
        PreDispatch {
            entries: Vec::new(),
            stray_excludes: Vec::new(),
            stray_supplies: Vec::new(),
            adopt_supplies: Vec::new(),
            _transport: PhantomData,
        }
    }
}

/// One entry as declared.
pub(crate) struct Entry {
    pub(crate) step: Step,
    /// Written with `apply_for` or `layer_for`: it runs for the request paths `scope` matches,
    /// and an empty `scope` matches none.
    pub(crate) scoped: bool,
    pub(crate) scope: Vec<Cow<'static, str>>,
    pub(crate) exclude: Vec<Cow<'static, str>>,
    /// What the `supplies` calls written after it declare this entry inserts: an embedding
    /// declared without `host_extensions` reads them where the entry runs, for the routes it runs
    /// on for every request or, unscoped, for every route and every `adopt` written after it.
    pub(crate) supplies: Vec<Supply>,
    /// `Dep<M>` for a by-type middleware; nothing otherwise.
    pub(crate) dependencies: fn(&mut Dependencies),
    /// A check `prepare` runs, for a value it can validate: CORS refusing `*` with credentials.
    pub(crate) check: Option<Check>,
    /// The `Cors` value `apply_value` was given, whose response headers the 400 of a path refused
    /// before the stage carries.
    pub(crate) cors: Option<Cors>,
    pub(crate) location: &'static Location<'static>,
}

pub(crate) type Check = Arc<dyn Fn() -> Result<(), BoxError> + Send + Sync>;

/// One `supplies::<T>()`: the type, and where it was written, for a refusal to name.
pub(crate) struct Supply {
    pub(crate) ty: TypeName,
    pub(crate) location: &'static Location<'static>,
}

type ResolveMiddleware = fn(ModuleRef) -> BoxFuture<'static, Result<Arc<dyn ErasedMiddleware>, LookupError>>;

/// What an entry runs.
pub(crate) enum Step {
    /// Resolved per request through the declaring module, carrying the request's execution.
    ByType(ResolveMiddleware),
    Value(Arc<dyn ErasedMiddleware>),
    Layer(Arc<dyn ErasedLayer>),
    /// Copies one type from the request's `http::Extensions` into the execution's.
    Adopt(Adopt, TypeName),
}

/// What an `adopt::<T>()` entry runs.
pub(crate) type Adopt = fn(&http::request::Parts, &ExecutionRef);

impl<T: HttpCarried> Meta for PreDispatch<T> {
    fn dependencies(&self, d: &mut Dependencies) {
        for entry in &self.entries {
            (entry.dependencies)(d);
        }
    }
}

impl<T: HttpCarried> PreDispatch<T> {
    /// A middleware by type, unscoped: every request that reaches the stage, misses included.
    #[track_caller]
    pub fn apply<M: Middleware>(&mut self) -> &mut Self {
        self.push(Step::ByType(resolve::<M>), None, declare::<M>, None)
    }

    /// A middleware by value, built once and shared, unscoped. A `Cors` value is checked in
    /// `prepare`, and its response headers are what the 400 of a path refused before the stage
    /// carries. To get CORS headers on a refused path, give `Cors` here: a `Cors` applied by type,
    /// `apply::<Cors>()` or `apply_for::<Cors>(..)`, adds nothing to that 400.
    #[track_caller]
    pub fn apply_value<M: Middleware>(&mut self, middleware: M) -> &mut Self {
        let cors = (&middleware as &dyn Any).downcast_ref::<Cors>().cloned();
        let check = cors.clone().map(|cors| -> Check { Arc::new(move || cors.check().map_err(BoxError::from)) });
        self.push(Step::Value(Arc::new(middleware)), None, declare_nothing, check);
        if let Some(entry) = self.entries.last_mut() {
            entry.cors = cors;
        }
        self
    }

    /// A middleware by type, for the requests whose path `patterns` match, routed or not.
    #[track_caller]
    pub fn apply_for<M: Middleware>(&mut self, patterns: impl IntoIterator<Item = impl Into<Cow<'static, str>>>) -> &mut Self {
        let scope = patterns.into_iter().map(Into::into).collect();
        self.push(Step::ByType(resolve::<M>), Some(scope), declare::<M>, None)
    }

    /// A tower layer over [`Service`], unscoped: it wraps the whole stage before matching, so it
    /// can rewrite and it sees misses. Composed once, in `prepare`, never per request.
    ///
    /// A response the layer builds itself, tower-http's auth answering 401 for example, is a
    /// response and not an error, so error handlers do not see it. An `Err` its service returns
    /// reaches them as a middleware's `Err` does.
    #[track_caller]
    pub fn layer<L, S, B>(&mut self, layer: L) -> &mut Self
    where
        L: tower::Layer<Service, Service = S> + Send + Sync + 'static,
        S: tower::Service<http::Request<HttpBody>, Response = http::Response<B>> + Clone + Send + Sync + 'static,
        S::Error: Into<BoxError>,
        S::Future: Send + 'static,
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        self.push(Step::Layer(Arc::new(LayerOf(layer))), None, declare_nothing, None)
    }

    /// A tower layer for the requests whose path `patterns` match, routed or not. For each route,
    /// `prepare` builds its own stack from the entries whose scope can match its paths, in
    /// declaration order; routes with the same set share one stack.
    #[track_caller]
    pub fn layer_for<L, S, B>(&mut self, patterns: impl IntoIterator<Item = impl Into<Cow<'static, str>>>, layer: L) -> &mut Self
    where
        L: tower::Layer<Service, Service = S> + Send + Sync + 'static,
        S: tower::Service<http::Request<HttpBody>, Response = http::Response<B>> + Clone + Send + Sync + 'static,
        S::Error: Into<BoxError>,
        S::Future: Send + 'static,
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        let scope = patterns.into_iter().map(Into::into).collect();
        self.push(Step::Layer(Arc::new(LayerOf(layer))), Some(scope), declare_nothing, None)
    }

    /// Copies the value `V` from the request's `http::Extensions`, where a host's middleware or a
    /// tower layer before this entry put it, into the execution's extensions, so guards,
    /// interceptors and execution-scoped services read it as `Ext<V>`. Unscoped: it runs for
    /// every request, misses included, at its place in declaration order. A request carrying no
    /// `V` passes unchanged, and `Ext<V>` then fails with `LookupError::NotFound`.
    ///
    /// That is how a host's auth layer hands its user to the app's guards; a handler reads a host
    /// value directly with `Host<V>`. An embedding declared without `host_extensions` refuses it
    /// unless `V` is supplied before it runs: by `Embedded::forward::<V>(..)`, or by an unscoped
    /// entry written before it and declared with `.supplies::<V>()`.
    #[track_caller]
    pub fn adopt<V: Clone + Send + Sync + 'static>(&mut self) -> &mut Self {
        self.push(Step::Adopt(adopt::<V>, TypeName::of::<V>()), None, declare_nothing, None)
    }

    /// Declares that the entry written before it puts `V` in the request's `http::Extensions`,
    /// as a tower layer authenticating the request does. Runs nothing, on a backend or embedded.
    ///
    /// An embedding whose adapter is declared without `host_extensions` refuses a handler reading
    /// `Host<V>` and an `adopt::<V>()` entry unless `V` reaches them, and reads the declaration
    /// where the entry runs. After a scoped entry it reaches the handlers of the routes that
    /// entry runs for on every request, its scope matching each of their paths and no exclusion
    /// matching a path a request reaches them by: a path a route of higher precedence also
    /// matches is answered there, so `.exclude(["/admin/health"])` under `/admin/*` leaves
    /// `/admin/{page}` reached when the route `/admin/health` exists, and not when it is absent.
    /// After an unscoped one, every handler, and the `adopt` entries written after it. A scoped
    /// entry runs after routing, so its declaration reaches no `adopt`. A value the host keeps is
    /// copied in by `Embedded::forward::<V>(..)`, which reaches everything.
    ///
    /// An unscoped entry's `exclude` is not consulted: it matches the path as that entry receives
    /// it, which an entry after it may rewrite before routing. A supply after an excluding entry
    /// therefore lifts the refusal for the routes it excludes too, and a handler there reading
    /// `Host<V>` answers 500 (`HostMissing`) per request. Put the supplying entry where its
    /// exclusion matches the routes that read the value: an `exclude` covering none of them, or
    /// a scoped entry, whose exclusions are compared with route patterns when the server prepares.
    ///
    /// `prepare` reports the call, on a backend as well, when no entry is before it, and when the
    /// entry before it is an `adopt`, which inserts nothing into the request.
    #[track_caller]
    pub fn supplies<V: Clone + Send + Sync + 'static>(&mut self) -> &mut Self {
        let supply = Supply { ty: TypeName::of::<V>(), location: Location::caller() };
        match self.entries.last_mut() {
            Some(Entry { step: Step::Adopt(..), .. }) => self.adopt_supplies.push(supply.location),
            Some(entry) => entry.supplies.push(supply),
            None => self.stray_supplies.push(supply.location),
        }
        self
    }

    /// Removes the request paths `patterns` match from the entry written before it. With no entry
    /// before it, `prepare` reports the call.
    #[track_caller]
    pub fn exclude(&mut self, patterns: impl IntoIterator<Item = impl Into<Cow<'static, str>>>) -> &mut Self {
        match self.entries.last_mut() {
            Some(entry) => entry.exclude.extend(patterns.into_iter().map(Into::into)),
            None => self.stray_excludes.push(Location::caller()),
        }
        self
    }

    #[track_caller]
    fn push(
        &mut self,
        step: Step,
        scope: Option<Vec<Cow<'static, str>>>,
        dependencies: fn(&mut Dependencies),
        check: Option<Check>,
    ) -> &mut Self {
        self.entries.push(Entry {
            step,
            scoped: scope.is_some(),
            scope: scope.unwrap_or_default(),
            exclude: Vec::new(),
            supplies: Vec::new(),
            dependencies,
            check,
            cors: None,
            location: Location::caller(),
        });
        self
    }
}

fn resolve<M: Middleware>(module: ModuleRef) -> BoxFuture<'static, Result<Arc<dyn ErasedMiddleware>, LookupError>> {
    Box::pin(async move {
        let middleware = module.get::<M>().await?;
        let middleware: Arc<dyn ErasedMiddleware> = middleware.into_arc();
        Ok::<_, LookupError>(middleware)
    })
}

fn declare<M: Middleware>(d: &mut Dependencies) {
    d.add::<Dep<M>>();
}

fn declare_nothing(_: &mut Dependencies) {}

fn adopt<T: Clone + Send + Sync + 'static>(head: &http::request::Parts, exec: &ExecutionRef) {
    if let Some(value) = head.extensions.get::<T>() {
        exec.extensions().insert(value.clone());
    }
}

/// Every module's entries for transport `T`, in collection order, as one stage, built once in
/// `prepare`: each scoped entry with the module that declared it and its index in that module's
/// `PreDispatch::entries`.
///
/// A server runs it in two sub-steps around its routing: [`run`](Self::run) runs the unscoped
/// entries before the route is known, and the matched route's [`ScopedStage`], from
/// [`scoped`](Self::scoped) in `prepare`, runs the entries whose scope matches the request path
/// after `Execution::route_to`. `ulo-http` runs HTTP's this way, and `ulo-grpc` gRPC's.
pub struct Stage<T = Http> {
    pub(crate) scoped: Vec<(ModuleRef, Arc<PreDispatch<T>>, usize)>,
    /// The scoped stages handed out so far, by the entries they hold, so equal sets share one.
    pub(crate) shared: Mutex<Vec<Arc<ScopedStage<T>>>>,
    /// The unscoped entries as they run, in order.
    run: Arc<[Runnable]>,
    /// `scoped` as it runs, each with the scopes it matches and excludes, index for index.
    covering: Vec<Covering>,
    /// Whether some route's pattern has been reached by each of each entry's scopes, `covering`
    /// index for index and scope for scope: set as `prepare` builds the route table, for a route
    /// sharing a path with the scope that the entry's exclusions do not take whole.
    reached: Vec<Vec<AtomicBool>>,
    /// Every scoped entry, each checked against the path: what a request no route matched runs.
    unrouted: ScopedStage<T>,
    /// The unscoped `Cors` values, in order, each with its exclusions.
    cors: Vec<(Cors, Vec<ScopePattern>)>,
}

/// The entries one route runs after it matched: those whose scope can match one of its paths,
/// in declaration order, each with its declaring module, and the per-request check of each one
/// whose scope or exclusions do not decide every path of the route alike. Built once per
/// distinct set in `prepare`.
pub struct ScopedStage<T = Http> {
    pub(crate) steps: Vec<(ModuleRef, Arc<PreDispatch<T>>, usize)>,
    /// `steps` index for index: `None` for an entry that runs on every request of the route, the
    /// paths it runs for otherwise.
    filters: Vec<Option<Filter>>,
    /// `steps` as they run.
    run: Arc<[Runnable]>,
}

impl<T: HttpCarried> ScopedStage<T> {
    fn empty() -> ScopedStage<T> {
        ScopedStage { steps: Vec::new(), filters: Vec::new(), run: Arc::from(Vec::new()) }
    }

    /// Whether this stage holds exactly `steps` with `filters`: the same declarations, by
    /// identity, each checked per request or not alike. An entry's filter is built from that
    /// entry alone, so its presence is all two stages can differ in.
    fn holds(&self, steps: &[(ModuleRef, Arc<PreDispatch<T>>, usize)], filters: &[Option<Filter>]) -> bool {
        self.steps.len() == steps.len()
            && self.steps.iter().zip(steps).all(|((_, held, at), (_, wanted, index))| Arc::ptr_eq(held, wanted) && at == index)
            && self.filters.iter().zip(filters).all(|(held, wanted)| held.is_some() == wanted.is_some())
    }

    /// The entries that run on every request of the route, for a check made in `prepare`.
    pub(crate) fn every_request(&self) -> impl Iterator<Item = &(ModuleRef, Arc<PreDispatch<T>>, usize)> {
        self.steps.iter().zip(&self.filters).filter(|(_, filter)| filter.is_none()).map(|(step, _)| step)
    }

    /// The entries a request on `path` runs, in order.
    fn runnable_for(&self, path: &str) -> Arc<[Runnable]> {
        if self.filters.iter().all(Option::is_none) {
            return Arc::clone(&self.run);
        }
        self.run
            .iter()
            .zip(&self.filters)
            .filter(|(_, filter)| filter.as_ref().is_none_or(|filter| filter.admits(path)))
            .map(|(runnable, _)| runnable.clone())
            .collect()
    }
}

/// The request paths a scoped entry runs for: one its scopes match and its exclusions do not.
#[derive(Clone)]
struct Filter {
    scope: Arc<[ScopePattern]>,
    exclude: Arc<[ScopePattern]>,
}

impl Filter {
    fn admits(&self, path: &str) -> bool {
        self.scope.iter().any(|scope| scope.covers_path(path)) && !self.exclude.iter().any(|scope| scope.covers_path(path))
    }
}

struct Covering {
    runnable: Runnable,
    scope: Arc<[ScopePattern]>,
    exclude: Arc<[ScopePattern]>,
}

impl Covering {
    fn filter(&self) -> Filter {
        Filter { scope: Arc::clone(&self.scope), exclude: Arc::clone(&self.exclude) }
    }
}

/// One entry as a request runs it, its tower layer composed.
#[derive(Clone)]
pub(crate) struct Runnable {
    module: ModuleRef,
    action: Action,
    /// The request paths an unscoped entry skips. A scoped entry's exclusions are applied by the
    /// stage holding it, before it runs, so it has none here.
    exclude: Vec<ScopePattern>,
}

#[derive(Clone)]
enum Action {
    ByType(ResolveMiddleware),
    Value(Arc<dyn ErasedMiddleware>),
    Layer(LayeredService),
    Adopt(Adopt),
}

impl<T: HttpCarried> Stage<T> {
    /// The stage from `mounted.module_meta::<PreDispatch<T>>()`, every scope and exclusion parsed
    /// and every value check run; every failure returned, for the server's `prepare` failure.
    pub fn build(metas: Vec<(ModuleRef, Arc<PreDispatch<T>>)>) -> Result<Stage<T>, Vec<Failure>> {
        let mut failures = Vec::new();
        let mut stage = Stage::empty();
        let mut run = Vec::new();
        for (module, meta) in metas {
            for location in &meta.stray_excludes {
                failures.push(
                    Failure::plain(format!("`exclude` at {location} follows no pre-dispatch entry, so it excludes nothing"))
                        .at(location)
                        .about(PRE_DISPATCH_ENTRY),
                );
            }
            for location in &meta.stray_supplies {
                failures.push(
                    Failure::plain(format!(
                        "`supplies` at {location} follows no pre-dispatch entry; it declares what the entry before it inserts, \
                         and a value the host keeps is copied in by the embedding with `Embedded::forward`"
                    ))
                    .at(location)
                    .about(PRE_DISPATCH_ENTRY),
                );
            }
            for location in &meta.adopt_supplies {
                failures.push(
                    Failure::plain(format!(
                        "`supplies` at {location} follows an `adopt` entry: `adopt` copies a value out of the request and \
                         inserts none; declare the `supplies` after the entry that inserts it"
                    ))
                    .at(location)
                    .about(PRE_DISPATCH_ENTRY),
                );
            }
            for (index, entry) in meta.entries.iter().enumerate() {
                if let Some(check) = &entry.check
                    && let Err(err) = (**check)()
                {
                    failures.push(
                        Failure::plain(format!("pre-dispatch entry at {}: {err}", entry.location))
                            .at(entry.location)
                            .about(PRE_DISPATCH_ENTRY),
                    );
                }
                // gRPC refuses no path before its stage: a method path is the method's name.
                let http = TypeId::of::<T>() == TypeId::of::<Http>();
                let exclude = scopes(&entry.exclude, "exclusion", http, entry.location, &mut failures);
                let action = match &entry.step {
                    Step::ByType(resolve) => Action::ByType(*resolve),
                    Step::Value(middleware) => Action::Value(Arc::clone(middleware)),
                    Step::Layer(layer) => Action::Layer(layer.layer(Service::default())),
                    Step::Adopt(copy, _) => Action::Adopt(*copy),
                };
                if !entry.scoped {
                    if let Some(cors) = &entry.cors {
                        stage.cors.push((cors.clone(), exclude.clone()));
                    }
                    run.push(Runnable { module: module.clone(), action, exclude });
                    continue;
                }
                if entry.scope.is_empty() {
                    let reason = Unreached::EmptyScope;
                    failures.push(
                        Failure::plain(format!("pre-dispatch entry at {} {reason}", entry.location))
                            .at(entry.location)
                            .about(PRE_DISPATCH_ENTRY)
                            .because(reason),
                    );
                }
                let scope = scopes(&entry.scope, "scope", http, entry.location, &mut failures);
                let scope_count = scope.len();
                stage.scoped.push((module.clone(), Arc::clone(&meta), index));
                stage.covering.push(Covering {
                    runnable: Runnable { module: module.clone(), action, exclude: Vec::new() },
                    scope: scope.into(),
                    exclude: exclude.into(),
                });
                stage.reached.push(stage_flags(scope_count));
            }
        }
        if !failures.is_empty() {
            return Err(failures);
        }
        stage.run = run.into();
        stage.unrouted = ScopedStage {
            steps: stage.scoped.clone(),
            filters: stage.covering.iter().map(|entry| Some(entry.filter())).collect(),
            run: stage.covering.iter().map(|entry| entry.runnable.clone()).collect(),
        };
        Ok(stage)
    }

    /// A stage with no entries, for a `prepare` whose own stage failed, so the route table is
    /// still built and its failures reported beside the stage's.
    pub(crate) fn empty() -> Stage<T> {
        Stage {
            scoped: Vec::new(),
            shared: Mutex::new(Vec::new()),
            run: Arc::from(Vec::new()),
            covering: Vec::new(),
            reached: Vec::new(),
            unrouted: ScopedStage::empty(),
            cors: Vec::new(),
        }
    }

    /// One refusal for each scope of a scoped entry that shares no path with a route of the table
    /// the stage was asked for, once the entry's exclusions are taken out: the entry's declaring
    /// location and the scope it wrote. `/users/me` shares one with `/users/{id}`; a route the
    /// exclusions match whole, and a scope they match whole, count for nothing. Read after every
    /// route has taken its [`scoped`](Self::scoped) stage; an entry with an empty scope is refused
    /// by [`build`](Self::build) already.
    ///
    /// Each refusal is a [`Failure`] carrying the entry's `location`, the `subject`
    /// `"pre-dispatch entry"`, the one scope in `scopes` and the reason [`Unreached::NoRoute`].
    pub fn unreached(&self) -> Vec<Failure> {
        let mut refusals = Vec::new();
        for ((covering, reached), (_, meta, index)) in self.covering.iter().zip(&self.reached).zip(&self.scoped) {
            let location = meta.entries[*index].location;
            for (scope, reached) in covering.scope.iter().zip(reached) {
                if reached.load(Ordering::Relaxed) {
                    continue;
                }
                refusals.push(unreached_scope(location, scope.raw.to_string(), Unreached::NoRoute));
            }
        }
        refusals
    }

    /// The scoped stage of `route`, a route pattern such as `/users/{id}` or a gRPC method path,
    /// the same `Arc` for routes covered by the same set; `Err` with the reason when `route` does
    /// not parse as a pattern.
    pub fn scoped(&self, route: &str) -> Result<Arc<ScopedStage<T>>, String> {
        let pattern = Pattern::parse(route).map_err(|err| err.to_string())?;
        Ok(self.scoped_for(&pattern))
    }

    /// Runs the unscoped entries, in order, then `end` with the request as they leave it. Each
    /// entry runs inside `AppHandle::catch_panic`; its `Err` or panic is answered by
    /// [`StageHost::fail`] in its place.
    pub fn run(&self, host: Arc<dyn StageHost>, req: Request, end: Rest) -> BoxFuture<'static, Response> {
        run(host, self.runnable(), 0, req, end)
    }

    /// `refused`, the answer to `req` refused before the stage runs, with the headers each `Cors`
    /// given to `apply_value` whose exclusions do not match the path adds to a response it passes,
    /// the last written first, as a response passes them on its way out. No entry runs.
    pub(crate) fn decorate_refusal(&self, req: &Request, refused: &mut Response) {
        let origin = req.headers().get(http::header::ORIGIN);
        for (cors, exclude) in self.cors.iter().rev() {
            if !exclude.iter().any(|scope| scope.covers_path(req.path())) {
                cors.decorate(origin, refused.headers_mut());
            }
        }
    }

    /// Whether the stage has no unscoped entry, so a server can skip [`run`](Self::run).
    pub fn is_empty(&self) -> bool {
        self.run.is_empty()
    }

    /// The scoped stage of the route `pattern`, the same `Arc` for routes covered by the same set.
    ///
    /// An entry is in it when one of its scopes shares a path with the route and its exclusions
    /// do not match the route whole. It runs unchecked when a scope matches every path of the
    /// route and no exclusion matches any; otherwise each request's path decides.
    pub(crate) fn scoped_for(&self, pattern: &Pattern) -> Arc<ScopedStage<T>> {
        let mut covered: Vec<(usize, Option<Filter>)> = Vec::new();
        for (index, entry) in self.covering.iter().enumerate() {
            if entry.exclude.iter().any(|exclude| exclude.covers(pattern)) {
                continue;
            }
            let mut overlaps = false;
            for (scope, reached) in entry.scope.iter().zip(&self.reached[index]) {
                if scope.overlaps(pattern) {
                    overlaps = true;
                    if !entry.exclude.iter().any(|exclude| exclude.contains(scope)) {
                        reached.store(true, Ordering::Relaxed);
                    }
                }
            }
            if !overlaps {
                continue;
            }
            let whole = entry.scope.iter().any(|scope| scope.covers(pattern))
                && !entry.exclude.iter().any(|exclude| exclude.overlaps(pattern));
            covered.push((index, (!whole).then(|| entry.filter())));
        }
        let steps: Vec<(ModuleRef, Arc<PreDispatch<T>>, usize)> = covered.iter().map(|(index, _)| self.scoped[*index].clone()).collect();
        let filters: Vec<Option<Filter>> = covered.iter().map(|(_, filter)| filter.clone()).collect();
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(stage) = shared.iter().find(|stage| stage.holds(&steps, &filters)) {
            return Arc::clone(stage);
        }
        let run = covered.iter().map(|(index, _)| self.covering[*index].runnable.clone()).collect();
        let stage = Arc::new(ScopedStage { steps, filters, run });
        shared.push(Arc::clone(&stage));
        stage
    }

    /// Whether the scoped entry at `index` of `meta` runs on every request that reaches the route
    /// `pattern`, `before` being the patterns the router tries first. One of its scopes matches
    /// every path of the route, and each path an exclusion shares with the route is one a route
    /// in `before` matches: the router answers that path there, with its handler or a 405, so no
    /// request reaching `pattern` is excluded.
    pub(crate) fn runs_on_every_request(&self, meta: &Arc<PreDispatch<T>>, index: usize, pattern: &Pattern, before: &[&Pattern]) -> bool {
        let Some(at) = self.scoped.iter().position(|(_, held, at)| Arc::ptr_eq(held, meta) && *at == index) else {
            return false;
        };
        let entry = &self.covering[at];
        entry.scope.iter().any(|scope| scope.covers(pattern))
            && entry.exclude.iter().all(|exclude| match exclude.shared_with(pattern) {
                None => true,
                Some(shared) => before.iter().any(|route| route.contains(&shared)),
            })
    }

    /// Every scoped entry, each run when its scope matches the path: what a request no route
    /// matched runs before it is answered. `ulo-grpc` runs it for a path no handler answers.
    pub fn unrouted(&self) -> &ScopedStage<T> {
        &self.unrouted
    }

    /// The unscoped entries as a request runs them.
    pub(crate) fn runnable(&self) -> Arc<[Runnable]> {
        Arc::clone(&self.run)
    }
}

impl<T: HttpCarried> ScopedStage<T> {
    /// The entries a request runs, chosen once by the path it arrives with: the path the router
    /// matched, whatever an entry among them rewrites it to.
    pub(crate) fn runnable(&self, req: &Request) -> Arc<[Runnable]> {
        self.runnable_for(req.path())
    }

    /// Runs the route's scoped entries whose scope matches `req`'s path, in order, then `end`, as
    /// [`Stage::run`] runs the unscoped ones.
    pub fn run(&self, host: Arc<dyn StageHost>, req: Request, end: Rest) -> BoxFuture<'static, Response> {
        run(host, self.runnable(&req), 0, req, end)
    }

    /// Whether no scoped entry can match a path of the route.
    pub fn is_empty(&self) -> bool {
        self.run.is_empty()
    }
}

fn stage_flags(count: usize) -> Vec<AtomicBool> {
    (0..count).map(|_| AtomicBool::new(false)).collect()
}

/// The `subject` of a [`Failure`] about a pre-dispatch entry.
const PRE_DISPATCH_ENTRY: &str = "pre-dispatch entry";

/// `patterns` parsed, each that does not parse refused. With `routed`, an HTTP scope's, each whose
/// static segment holds a `\`, raw or as `%5C`, is refused too: no request path the scoped sub-step
/// runs for holds one, so the scope matches none.
fn scopes(
    patterns: &[Cow<'static, str>],
    what: &str,
    routed: bool,
    at: &'static Location<'static>,
    failures: &mut Vec<Failure>,
) -> Vec<ScopePattern> {
    let mut refuse = |text: String, pattern: &str, reason: Option<Unreached>| {
        let failure = Failure::plain(format!("pre-dispatch entry at {at}: {text}")).at(at).about(PRE_DISPATCH_ENTRY).scoped([pattern.to_owned()]);
        failures.push(match reason {
            Some(reason) => failure.because(reason),
            None => failure,
        });
    };
    patterns
        .iter()
        .filter_map(|pattern| match ScopePattern::parse(pattern) {
            Ok(parsed) => match parsed.unreachable_segment().filter(|_| routed) {
                Some(segment) => {
                    refuse(unreachable(&format!("the {what} `{pattern}`"), segment), pattern, Some(Unreached::BackslashSegment));
                    None
                }
                None => Some(parsed),
            },
            Err(err) => {
                refuse(err.to_string(), pattern, None);
                None
            }
        })
        .collect()
}

/// The refusal of `scope`, written by the entry declared at `location`, as a scope the entry would
/// never run for: a [`Failure`] carrying the location, the `subject` `"pre-dispatch entry"`, the
/// scope and `reason`, its text written from `reason`.
pub fn unreached_scope(location: &'static Location<'static>, scope: String, reason: Unreached) -> Failure {
    Failure::plain(format!("pre-dispatch entry at {location} is scoped to `{scope}`, which {reason}"))
        .at(location)
        .about(PRE_DISPATCH_ENTRY)
        .scoped([scope])
        .because(reason)
}

/// Whether the scope `scope` matches a request path the route pattern `route` matches, both as
/// written, compared as `prepare` compares a scope with a route; `false` when either does not
/// parse. A transport that answers some paths without running a scoped entry reads it to give a
/// scope [`Stage::unreached`] refused for reaching only those paths the reason.
pub fn shares_path(scope: &str, route: &str) -> bool {
    match (ScopePattern::parse(scope), Pattern::parse(route)) {
        (Ok(scope), Ok(route)) => scope.overlaps(&route),
        _ => false,
    }
}

/// What runs after an entry: the entries after it, then routing or dispatch.
pub type Rest = Box<dyn FnOnce(Request) -> BoxFuture<'static, Response> + Send>;

/// The transport hosting one run of a sub-step: the app whose panic catch every entry runs inside,
/// the request's execution, through which a by-type entry is resolved, and the rendering of an
/// entry's failure on the transport's wire.
///
/// `fail` receives an entry's `Err` or its panic as `PanicRecovered` and answers the response in
/// the entry's place, after offering the error to the error handlers the sub-step's position
/// allows: the global ones before routing, the matched handler's tiers then the global ones
/// after. gRPC answers a status in the response's headers; HTTP a problem document.
pub trait StageHost: Send + Sync + 'static {
    /// The app, whose panic catch every entry runs inside.
    fn app(&self) -> &AppHandle;
    /// The request's execution, through which a by-type entry is resolved.
    fn exec(&self) -> &ExecutionRef;
    /// The response in place of an entry that failed with `err`, its `Err` or its panic as
    /// `PanicRecovered`, after the error handlers its position allows have been offered it.
    fn fail(&self, err: BoxError) -> BoxFuture<'_, Response>;

    /// The methods the route matching `path` declares, in declaration order, which a `Cors`
    /// preflight advertises; `None` when no route matches, or for a transport without a route
    /// table, whose preflight advertises the configured methods.
    fn route_methods(&self, path: &str) -> Option<Vec<Method>> {
        let _ = path;
        None
    }
}

/// One request's sub-step, as an entry's failure is offered to the error handlers.
pub(crate) struct StageCx {
    pub(crate) service: Arc<ServiceInner>,
    pub(crate) exec: ExecutionRef,
    /// The head as the sub-step received it, for the context the error handlers read: the
    /// request itself is the failing entry's.
    pub(crate) head: Arc<RequestHead>,
    pub(crate) conn: ConnInfo,
    /// The matched route in the scoped sub-step, whose handler's tiers see a failure before the
    /// global ones; `None` in the unscoped one, where only the global ones apply.
    pub(crate) route: Option<(Arc<RouteTarget>, PathParams)>,
}

impl StageHost for StageCx {
    fn app(&self) -> &AppHandle {
        &self.service.app
    }

    fn exec(&self) -> &ExecutionRef {
        &self.exec
    }

    fn fail(&self, err: BoxError) -> BoxFuture<'_, Response> {
        Box::pin(self.render(err))
    }

    fn route_methods(&self, path: &str) -> Option<Vec<Method>> {
        if self.head.parts.extensions.get::<crate::embed::OutsidePrefix>().is_some() {
            return None;
        }
        self.service.router.declared_methods(path).map(|methods| methods.cloned().collect())
    }
}

impl StageCx {
    async fn render(&self, err: BoxError) -> Response {
        let route = self.route.as_ref().map(|(target, params)| MatchedRoute {
            handler: target.handler.clone(),
            pattern: Arc::clone(&target.pattern),
            params: params.clone(),
            max_body: target.max_body,
        });
        let cx = self.service.context(&self.exec, Arc::clone(&self.head), self.conn.clone(), route, None);
        let handler = self.route.as_ref().map(|(target, _)| &target.handler);
        let response = match ulo::recover(handler, &self.exec, &cx, err).await {
            Ok(response) => response,
            Err(err) => render::render_error(err, &self.exec, cx.app(), &self.service.config),
        };
        merge_headers(&cx, response)
    }
}

/// Runs `steps` from `from` on, then `end`. Each entry runs inside `AppHandle::catch_panic`, and
/// its `Err`, a middleware's or a layer's, or its panic is offered to the error handlers in its
/// place; the entries after it run inside it and have each been caught already, so what reaches
/// its catch is its own.
pub(crate) fn run(at: Arc<dyn StageHost>, steps: Arc<[Runnable]>, from: usize, req: Request, end: Rest) -> BoxFuture<'static, Response> {
    let Some(index) = (from..steps.len()).find(|&index| !steps[index].skips(req.path())) else {
        return end(req);
    };
    let attempt = {
        let rest_at = Arc::clone(&at);
        let rest_steps = Arc::clone(&steps);
        let rest: Rest = Box::new(move |req| run(rest_at, rest_steps, index + 1, req, end));
        steps[index].start(&at, req, rest)
    };
    Box::pin(async move {
        match at.app().catch_panic(DispatchStage::PreDispatch, attempt).await {
            Ok(response) => response,
            Err(err) => at.fail(err).await,
        }
    })
}

impl Runnable {
    fn skips(&self, path: &str) -> bool {
        self.exclude.iter().any(|scope| scope.covers_path(path))
    }

    fn start(&self, at: &Arc<dyn StageHost>, req: Request, rest: Rest) -> BoxFuture<'static, Result<Response, BoxError>> {
        let exec = at.exec();
        match &self.action {
            Action::Value(middleware) => Box::pin(handle(Arc::clone(middleware), req, rest, Arc::clone(at))),
            Action::ByType(resolve) => {
                let resolving = resolve(self.module.with_execution(exec));
                let at = Arc::clone(at);
                Box::pin(async move {
                    let middleware = resolving.await?;
                    handle(middleware, req, rest, at).await
                })
            }
            Action::Adopt(copy) => {
                copy(&req.head, exec);
                let answer = rest(req);
                Box::pin(async move { Ok::<_, BoxError>(answer.await) })
            }
            Action::Layer(service) => {
                let service = Arc::clone(service);
                Box::pin(async move {
                    let Request { head, body, conn, upgrade } = req;
                    let mut request = http::Request::from_parts(head, body);
                    // The layered service was built once and cannot hold this request's state:
                    // `Service::call` takes the continuation back out, with what the `http`
                    // request cannot carry.
                    request.extensions_mut().insert(Continuation::new(move |request: http::Request<HttpBody>| {
                        let (head, body) = request.into_parts();
                        rest(Request { head, body, conn, upgrade })
                    }));
                    (*service)(request).await
                })
            }
        }
    }
}

async fn handle(middleware: Arc<dyn ErasedMiddleware>, req: Request, rest: Rest, at: Arc<dyn StageHost>) -> Result<Response, BoxError> {
    let next = Next::new(at, move |req| {
        let answer = rest(req);
        Box::pin(async move { Ok::<_, BoxError>(answer.await) })
    });
    ErasedMiddleware::handle(&*middleware, req, next).await
}
