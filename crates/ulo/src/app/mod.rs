//! The application: the graph plus the singleton store, moving through typestates
//! [`Wired`] → [`Connected`] → [`Bound`] → serving → closed.
//!
//! Start from [`App::builder`], which answers an [`AppBuilder`] for the clock, the runtime and
//! the timing knobs. From `Connected` on the app hands out an [`AppHandle`], a
//! `Clone + Send + Sync` view of the shared state that outlives `serve`, and reports its
//! [`Phase`]. The application value is `Send`.
//!
//! [`Bound`] here is the typestate after `listen()`; the timeout enum is [`crate::Bound`].
//! `ulo_runtime_tokio::run` performs the whole chain for an application that sets no knob.

pub(crate) mod handle;
pub(crate) mod load;
pub(crate) mod shared;

use std::future::{Future, poll_fn};
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, Location, catch_unwind};
use std::ops::Deref;
use std::pin::{Pin, pin};
use std::sync::{Arc, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use crate::app::shared::AppShared;
use crate::binding::Qualifier;
use crate::dependency::Dep;
use crate::dependency::FromContainer;
use crate::error::{
    Closed, ConfigureErrors, ConnectError, LookupError, PreparePanicked, RuntimeMissing, ServeEnd, Shutdown,
    ShutdownError, ShutdownFailure, StartupError,
};
use crate::execution::trace::{TraceMode, TraceSource};
use crate::execution::{ExecOptions, Execution};
use crate::key::{BindingKind, Key};
use crate::resolver::{Purpose, Resolver};
use crate::graph::{ModuleId, wire};
use crate::lifecycle::phase::Phase as Stage;
use crate::lifecycle::run::CatchUnwind;
use crate::lifecycle::{connect, shutdown};
use crate::module::Module;
use crate::module::handle::ModuleRef;
use crate::redact::{Redacted, Redactor, SecretRegistry, redact, redact_panic};
use crate::runtime::{Clocked, Runtime};
use crate::signal::Signal;
use crate::testing::TestPlan;
use crate::timer::{BoxError, BoxFuture, Defaults, Timer};
use crate::transport::Transport;
use crate::transport::handler::HandlerInfo;
use crate::transport::server::{BoundAddr, ErasedServer, Server, unserved_controllers};
use crate::type_name::TypeName;

pub use handle::{AppHandle, Phase};

/// Typestate of an [`App`] after [`AppBuilder::wire`]: the graph is built and validated, and
/// nothing is constructed. [`App::connect`] moves on; [`App::handlers`] reads the routes without
/// building anything.
pub enum Wired {}

/// Typestate of an [`App`] after [`App::connect`]: singletons built, readiness checks passed, init
/// and bootstrap hooks run. The app answers lookups and runs standalone executions here;
/// [`App::bind`] queues a transport and [`App::listen`] binds them.
pub enum Connected {}

/// Typestate of an [`App`] after [`App::listen`]: every queued transport holds its sockets.
/// [`App::serve`] consumes this state. Not the timeout enum [`crate::Bound`].
pub enum Bound {}

/// A ulo application, in typestate `S`.
///
/// Each phase is a method that consumes the app and answers it in the next state, so a phase is
/// never skipped or run twice:
///
/// | State | Reached by | Then |
/// |---|---|---|
/// | [`Wired`] | [`AppBuilder::wire`]: the graph validated, nothing built | [`connect`](App::connect) |
/// | [`Connected`] | [`connect`](App::connect): singletons built, init hooks run | [`get`](App::get), [`execute`](App::execute), [`bind`](App::bind), [`listen`](App::listen), [`close`](App::close) |
/// | [`Bound`] | [`listen`](App::listen): every queued transport bound | [`addresses`](App::addresses), [`serve`](App::serve) |
///
/// ```no_run
/// use std::time::Duration;
/// use ulo::{App, controller, handlers, module};
/// use ulo_http_hyper::Server;
/// use ulo_runtime_tokio::{Tokio, shutdown_signal};
///
/// #[controller]
/// pub struct HelloController;
///
/// #[handlers]
/// impl HelloController {
///     #[ulo_http::get("/")]
///     fn hello(&self) -> &'static str {
///         "Hello, ulo!"
///     }
/// }
///
/// #[module(controllers = [HelloController])]
/// pub struct AppModule;
///
/// #[tokio::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let app = App::builder(AppModule)
///         .runtime(Tokio::current())
///         .drain_timeout(Duration::from_secs(5))
///         .wire()?
///         .connect()
///         .await?
///         .bind(Server::new("127.0.0.1:3000"))
///         .listen()
///         .await?;
///     println!("listening on {:?}", app.addresses());
///     let outcome = app.serve(shutdown_signal()).await?;
///     println!("stopped by {}", outcome.signal);
///     Ok(())
/// }
/// ```
///
/// # Dropping
///
/// Keep the `App`, or the future serving it, alive for as long as the app serves: an
/// [`AppHandle`] is a view, not an owner. The `App` value's drop is the end of the app, whatever
/// handles are kept.
///
/// Dropping it lets go of the bound transports' servers, as the end of the shutdown's close step
/// does. For an app that never reaches that step the drop is where they are released: one bound
/// and dropped unserved, one whose `serve` future is dropped, and one whose shutdown was abandoned
/// mid-way. Each server then drops with its last other holder, and that drop is its only shutdown:
/// its `close` does not run, and what only `close` ends, such as a task the server spawned and
/// detached, keeps running.
///
/// A drop while a `close` on a handle holds its claim, taken at the call to `close`, leaves the
/// servers to it, whether its future was polled before the drop or is first polled after it: its
/// drain and close step run over every server, each server's `close` runs, and the close step's
/// end releases them. A `close` dropped before its close step, polled or not, releases them as it
/// drops, unclosed, as this drop would have; with several claims held, the last to drop does. A
/// `close` kept and neither polled to its end nor dropped holds the servers until it resumes or
/// drops. Its future holds a claim on the servers and the app's shared state, so it is awaited
/// where it is made: stored in state the app owns, a singleton among it, it holds the app from
/// inside the app, and no drop reaches either.
///
/// The release awaits nothing and does not panic on a lock: it takes two, each held only to read
/// or change a field and never across an await, and reads either through when poisoned. A
/// server's own drop runs on the thread dropping the app, or on the one dropping the last `close`
/// claim.
///
/// A release by this drop or by the last claim's, the close step not ended, moves the app to
/// [`Phase::Closed`] and resolves [`AppHandle::draining`], so a background loop holding a handle
/// is told to stop; its `execute` then answers `Closed` and a lookup `LookupError::Closed`, as
/// after a shutdown. No hook runs.
///
/// An [`AppHandle`] kept past the drop keeps the app's shared state, its singletons among it, and
/// no server once they are released: a `close` called on it after that, the close step not
/// ended, runs none of the shutdown's steps and answers `Err` carrying
/// [`ShutdownFailure::Dropped`]. Once a shutdown has run its close
/// step, a `close` after the drop answers that shutdown's outcome.
pub struct App<S = Wired> {
    pub(crate) shared: Owner,
    /// Queued by `bind` on `Connected`, bound by `listen`.
    pub(crate) servers: Vec<Box<dyn ErasedServer>>,
    _s: PhantomData<S>,
}

/// Configures an app before `wire()`: the root module, the `Timer` or the `Runtime` that carries
/// one, the four timing knobs, the trace mode and the transports left unserved. Made by
/// [`App::builder`]; every method takes and returns it by value.
///
/// Every timing knob is timed by the `Timer`; set on a builder with none, each is refused by
/// `wire()` as `WiringError::KnobWithoutTimer`. An app with no `Runtime` can wire, connect and run
/// standalone executions, and is refused at `listen()` once it binds a transport.
pub struct AppBuilder {
    pub(crate) root: Box<dyn Module>,
    pub(crate) config: AppConfig,
    pub(crate) plan: Option<TestPlan>,
}

/// The app's timing configuration. `None` is unset.
#[derive(Clone, Default)]
pub(crate) struct AppConfig {
    /// The clock: the explicit `.timer(..)` if one was given, else the runtime's.
    pub(crate) timer: Option<Arc<dyn Timer>>,
    /// Whether `timer` came from `.timer(..)`. An explicit one survives every `.runtime(..)`; one a
    /// runtime supplied is replaced by the next.
    timer_explicit: bool,
    /// What `Dep<dyn Runtime>` resolves to: the app's wrapper around the runtime as given, timing
    /// with the explicit `.timer(..)` if one was given, else with the runtime's own clock.
    pub(crate) runtime: Option<Arc<dyn Runtime>>,
    /// The runtime as given to `.runtime(..)`, which a later `.timer(..)` takes the spawning of.
    spawner: Option<Arc<dyn Runtime>>,
    /// The calls that supplied `timer` and `runtime`, which a wiring report names as the source of
    /// the `dyn Timer` and `dyn Runtime` bindings.
    pub(crate) timer_at: Option<&'static Location<'static>>,
    pub(crate) runtime_at: Option<&'static Location<'static>>,
    /// The graph's secrets, which the app's runtime redacts a spawned task's panic with. The app
    /// sets them once a graph exists.
    pub(crate) redactor: Redactor,
    pub(crate) drain_timeout: Option<Duration>,
    pub(crate) shutdown_timeout: Option<Duration>,
    pub(crate) hook_timeout: Option<Duration>,
    pub(crate) construct_timeout: Option<Duration>,
    /// The calls that set `hook_timeout` and `construct_timeout`, for a zero `wire` refuses.
    hook_timeout_at: Option<&'static Location<'static>>,
    construct_timeout_at: Option<&'static Location<'static>>,
    pub(crate) trace: TraceMode,
    /// The transports `unserved` named, whose controllers `listen()` passes with no server.
    pub(crate) unserved: Vec<TypeName>,
}

impl AppConfig {
    pub(crate) const DEFAULT_DRAIN: Duration = Duration::from_secs(10);
    pub(crate) const DEFAULT_HOOK: Duration = Duration::from_secs(10);
    pub(crate) const DEFAULT_CONSTRUCT: Duration = Duration::from_secs(30);

    /// The defaults `Bound::Default` resolves against; `None` without a `Timer`, where an item
    /// left at `Default` runs unbounded.
    pub(crate) fn defaults(&self) -> Option<Defaults> {
        self.timer.as_ref()?;
        Some(Defaults {
            hook_timeout: self.hook_timeout.unwrap_or(Self::DEFAULT_HOOK),
            construct_timeout: self.construct_timeout.unwrap_or(Self::DEFAULT_CONSTRUCT),
        })
    }

    /// The drain window: zero without a `Timer`, which abandons live executions at once.
    pub(crate) fn drain(&self) -> Duration {
        match self.timer {
            Some(_) => self.drain_timeout.unwrap_or(Self::DEFAULT_DRAIN),
            None => Duration::ZERO,
        }
    }

    /// The default knobs set to zero, which would end every item left at `Default` before it
    /// starts, each with the call that set it. `drain_timeout` and `shutdown_timeout` are windows
    /// where zero means none, and are not listed.
    pub(crate) fn zero_defaults(&self) -> Vec<(&'static str, &'static Location<'static>)> {
        let hook = self.hook_timeout.zip(self.hook_timeout_at);
        let construct = self.construct_timeout.zip(self.construct_timeout_at);
        [("hook_timeout", hook), ("construct_timeout", construct)]
            .into_iter()
            .filter_map(|(name, set)| set.filter(|(d, _)| d.is_zero()).map(|(_, at)| (name, at)))
            .collect()
    }

    /// The names of the knobs that were set, for the environment check.
    pub(crate) fn knobs_set(&self) -> Vec<&'static str> {
        [
            ("drain_timeout", self.drain_timeout),
            ("shutdown_timeout", self.shutdown_timeout),
            ("hook_timeout", self.hook_timeout),
            ("construct_timeout", self.construct_timeout),
        ]
        .into_iter()
        .filter_map(|(name, set)| set.map(|_| name))
        .collect()
    }
}

/// The `App` value's hold on the shared state. It moves from typestate to typestate and only
/// `wire` makes one, so an app has one however many `AppHandle`s it hands out, and its drop is the
/// app's. A drop after the close step finds the list of servers empty.
pub(crate) struct Owner(Arc<AppShared>);

impl Deref for Owner {
    type Target = Arc<AppShared>;

    fn deref(&self) -> &Arc<AppShared> {
        &self.0
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        shutdown::app_dropped(&self.0);
    }
}

impl App {
    /// The builder for an app whose root module is `root`: the module whose imports, providers
    /// and controllers make up the application, and whose visibility a lookup naming no module
    /// uses. Every knob starts unset; [`AppBuilder::wire`] builds the graph.
    pub fn builder(root: impl Module) -> AppBuilder {
        AppBuilder { root: Box::new(root), config: AppConfig::default(), plan: None }
    }
}

impl AppBuilder {
    /// The app's one clock; bound for services as `Dep<dyn Timer>` in the core's global module.
    ///
    /// It sets the clock and nothing else, and it wins over the runtime's in either order:
    /// `.runtime(r).timer(t)` and `.timer(t).runtime(r)` both spawn on `r` and time with `t`, and
    /// `Dep<dyn Runtime>` then sleeps and reads the time on `t`, so the app has one clock whatever
    /// reads it. Of several `.timer(..)` calls the last wins.
    #[track_caller]
    pub fn timer(mut self, timer: impl Timer) -> Self {
        let timer: Arc<dyn Timer> = Arc::new(timer);
        self.config.runtime = self.config.spawner.as_ref().map(|spawner| {
            Arc::new(Clocked::new(Arc::clone(spawner), Arc::clone(&timer), self.config.redactor.clone())) as Arc<dyn Runtime>
        });
        self.config.timer = Some(timer);
        self.config.timer_explicit = true;
        self.config.timer_at = Some(Location::caller());
        self
    }

    /// The app's clock and executor; bound for services as `Dep<dyn Runtime>` in the core's global
    /// module, and as `Dep<dyn Timer>`, which resolves to the same object. Everything a `Timer`
    /// alone enables it enables as the clock.
    ///
    /// The object both resolve to is the app's wrapper around `runtime`: it spawns on `runtime`
    /// and times with its clock, and a task spawned through it that panics ends `Panicked` with
    /// every secret the app registered replaced in its message. The app's runtime is the core's
    /// wrapper around the one given, not that object, so code holding `Dep<dyn Runtime>` cannot
    /// reach `runtime`'s own type through it, a downcast included.
    ///
    /// It supplies the clock only when no [`timer`](Self::timer) was given: an explicit timer
    /// keeps the clock whichever call came first, `.timer(t).runtime(r)` spawning on `r` and timing
    /// with `t`. A later `.runtime(..)` replaces the runtime and, absent a timer, its clock.
    #[track_caller]
    pub fn runtime(mut self, runtime: impl Runtime) -> Self {
        let runtime: Arc<dyn Runtime> = Arc::new(runtime);
        self.config.runtime_at = Some(Location::caller());
        if !self.config.timer_explicit {
            self.config.timer_at = Some(Location::caller());
        }
        let clock = match (self.config.timer_explicit, &self.config.timer) {
            (true, Some(timer)) => Arc::clone(timer),
            _ => Arc::clone(&runtime) as Arc<dyn Timer>,
        };
        let wrapped: Arc<dyn Runtime> = Arc::new(Clocked::new(Arc::clone(&runtime), clock, self.config.redactor.clone()));
        if !self.config.timer_explicit {
            self.config.timer = Some(Arc::clone(&wrapped) as Arc<dyn Timer>);
        }
        self.config.spawner = Some(runtime);
        self.config.runtime = Some(wrapped);
        self
    }

    /// How long the shutdown waits for in-flight executions to end on their own, counted from the
    /// moment the transports stop accepting. Ten seconds unset. An app with no `Timer` drains for
    /// zero time, and `wire()` refuses this knob there as `WiringError::KnobWithoutTimer`.
    /// Executions still alive when the window ends are cancelled,
    /// and those whose answer was not committed are counted in `Shutdown::abandoned`. Zero cancels
    /// them at once. An earlier [`shutdown_timeout`](Self::shutdown_timeout) expiry ends the drain
    /// too.
    pub fn drain_timeout(mut self, d: Duration) -> Self {
        self.config.drain_timeout = Some(d);
        self
    }

    /// The cap on the whole close sequence, counted from the trigger; unset by default, which
    /// leaves each step to its own bounds. Set it a few seconds under the orchestrator's grace
    /// period. When it expires, a hook mid-run is dropped as `TimedOut { limit: ShutdownCap }`,
    /// hooks not yet started are `Skipped`, an open drain ends, and each transport's `close` gets
    /// one poll. It also caps the clean-up of a failed `connect`, `listen` or
    /// [`load`](AppHandle::load), counted from that clean-up's start. Zero is accepted and expires
    /// the cap at the trigger: every hook is `Skipped` and each `close` gets
    /// one poll. An app with no `Timer` cannot take this knob; `wire()` refuses it as
    /// `WiringError::KnobWithoutTimer`.
    pub fn shutdown_timeout(mut self, d: Duration) -> Self {
        self.config.shutdown_timeout = Some(d);
        self
    }

    /// The bound a hook left at [`Bound::Default`](crate::Bound::Default) runs under; ten seconds
    /// unset. Also bounds each transport's `close` at shutdown when no
    /// [`shutdown_timeout`](Self::shutdown_timeout) is set. Zero is refused by `wire()` as
    /// `WiringError::ZeroDefault`.
    #[track_caller]
    pub fn hook_timeout(mut self, d: Duration) -> Self {
        self.config.hook_timeout = Some(d);
        self.config.hook_timeout_at = Some(Location::caller());
        self
    }

    /// The bound a construction, and one attempt of a readiness check, left at
    /// [`Bound::Default`](crate::Bound::Default) runs under; thirty seconds unset. Zero is refused
    /// by `wire()` as `WiringError::ZeroDefault`.
    #[track_caller]
    pub fn construct_timeout(mut self, d: Duration) -> Self {
        self.config.construct_timeout = Some(d);
        self.config.construct_timeout_at = Some(Location::caller());
        self
    }

    /// Whether the app reads and writes W3C trace headers; [`TraceMode::On`] unset. Under `Off` no
    /// transport's context reaches an execution, no [`TraceSource`] is resolved or called, and
    /// `traceparent` and `tracestate` are ordinary headers to every client. Needs no `Timer`.
    pub fn trace(mut self, mode: TraceMode) -> Self {
        self.config.trace = mode;
        self
    }

    /// Declares that this binary serves no `T`: `listen()` passes the controllers of transport `T`
    /// with no server bound for them, where it otherwise refuses each as a `StartupError::Configure`
    /// entry. For one set of modules shared by two binaries, an HTTP API and a worker consuming
    /// RPC, each binary names the transports it leaves unserved:
    ///
    /// ```
    /// use ulo::{App, module};
    ///
    /// #[module]
    /// pub struct AppModule;
    ///
    /// let api = App::builder(AppModule).unserved::<ulo_rpc::Rpc>();
    /// let worker = App::builder(AppModule).unserved::<ulo_http::Http>();
    /// ```
    ///
    /// `T` is the marker a controller's refusal names. A WebSocket gateway is a `Ws` controller
    /// wherever it is served, so `unserved::<ulo_ws::Ws>()` passes gateways on the HTTP server's
    /// port and on their own alike, and `unserved::<ulo_http::Http>()` passes those on the HTTP
    /// server's port too, which no HTTP server is there to serve. A server bound for `T` still
    /// serves its controllers. An app that never calls `listen()`, or a job running
    /// `App::execute`, needs none of this. A test through `TestApp` needs none either, but one
    /// through `TestServer` or `testing::start` serves, so it does.
    pub fn unserved<T: Transport>(mut self) -> Self {
        self.config.unserved.push(TypeName::of::<T>());
        self
    }

    /// Builds the graph and validates everything, collecting every error in one pass. No
    /// instances, no I/O, no await.
    ///
    /// # Errors
    ///
    /// `StartupError::Wiring` holding every error found: a missing or ambiguous binding, a
    /// cycle, a scope violation, a duplicate module identity with differing settings, a bound or
    /// knob that needs a `Timer` the builder lacks, a zero bound, and the rest of
    /// `WiringError`'s variants.
    pub fn wire(self) -> Result<App<Wired>, StartupError> {
        let env = wire::WireEnv {
            timer: self.config.timer.clone(),
            runtime: self.config.runtime.clone(),
            timer_at: self.config.timer_at,
            runtime_at: self.config.runtime_at,
            knobs_set: self.config.knobs_set(),
            zero_defaults: self.config.zero_defaults(),
        };
        let graph = wire::wire(self.root, &env, self.plan)?;
        Ok(App::from_shared(Owner(AppShared::new(graph, self.config)), Vec::new()))
    }
}

impl<S> App<S> {
    pub(crate) fn from_shared(shared: Owner, servers: Vec<Box<dyn ErasedServer>>) -> Self {
        App { shared, servers, _s: PhantomData }
    }
}

impl App<Wired> {
    /// Every mounted handler, of every transport, as
    /// [`AppHandle::handlers`](crate::AppHandle::handlers) lists them, read from the wired graph:
    /// no singleton is built and no readiness check runs, so a routes dump or a generated API
    /// document is produced without reaching a database. `HandlerInfo::request_method`,
    /// `HandlerInfo::route` and `HandlerInfo::prefix` name an HTTP operation, and
    /// `HandlerInfo::module` the module that registers it.
    pub fn handlers(&self) -> Vec<Arc<HandlerInfo>> {
        handle::handler_infos(&self.shared)
    }

    /// Builds the singletons in dependency order, running each one's readiness check right after
    /// it, then every [`OnModuleInit`](crate::OnModuleInit) hook, then every
    /// [`OnApplicationBootstrap`](crate::OnApplicationBootstrap) hook. One at a time: no two
    /// constructions, checks or hooks run at once.
    ///
    /// Then, under `TraceMode::On`, resolves the `dyn TraceSource` the root module sees, if one is
    /// bound, for [`AppHandle::trace_source`] to answer. A source bound per execution fails the
    /// connect as `ConnectError::TraceSource`, and one whose construction fails as
    /// `ConnectError::Construct`. Two exports that both answer it are refused earlier, by `wire()`.
    ///
    /// Each construction, check and hook runs under its [`Bound`](crate::Bound) with panics caught.
    /// Dropping the returned future drops the app: the walk stops at its current await and no
    /// destroy hook runs. A [`ModuleRef`] a constructor kept then answers `LookupError::Closed` and
    /// opens no execution, and the singletons built so far drop with the last of them.
    ///
    /// # Errors
    ///
    /// `StartupError::Connect`, its `error` the first failure: `ConnectError::Construct` for a
    /// constructor that failed, panicked or overran, `ConnectError::Readiness` for a readiness
    /// check out of attempts, `ConnectError::Hook` for an init or bootstrap hook, and
    /// `ConnectError::TraceSource` for a trace source the root module cannot read.
    ///
    /// A failure runs the `OnModuleDestroy` hooks of every binding and module that had initialized,
    /// in reverse startup order, each under its bound and all under `shutdown_timeout`; a hook that
    /// fails or overruns arrives in `StartupError::Connect`'s `teardown`, beside the failure in its
    /// `error`. An owner with an init hook has initialized once that hook completed, a binding with
    /// none once it is built and checked, and a module with none once every singleton it registers
    /// has; one with no init hook also waits for every singleton its destroy hooks read, so no hook
    /// runs whose dependency was never built.
    pub async fn connect(self) -> Result<App<Connected>, StartupError> {
        let shared = self.shared;
        shared.phase.advance(Stage::Connecting);
        let graph = shared.graph();
        // `ModuleId`s are positions in collection order, the order the hooks take.
        let modules: Vec<ModuleId> = graph.modules.iter().map(|module| module.id).collect();
        if let Err(connect::TornDown { error, teardown }) = connect::connect(&shared, &graph.connect_order, &modules).await {
            return Err(StartupError::Connect { error, teardown });
        }
        if shared.config.trace == TraceMode::On {
            let resolver = Resolver::new(&shared, graph.root, None, Purpose::Lookup);
            match <Option<Dep<dyn TraceSource>> as FromContainer>::from_container(&resolver).await {
                Ok(Some(source)) => {
                    let _ = shared.trace_source.set(source.into_arc());
                }
                Ok(None) => {}
                Err(error) => {
                    let initialized = connect::hook_plan(&graph, &graph.connect_order, &modules);
                    let connect::TornDown { error, teardown } =
                        connect::torn_down(&shared, &initialized, Box::new(trace_source_failure(&graph, error))).await;
                    return Err(StartupError::Connect { error, teardown });
                }
            }
        }
        shared.phase.advance(Stage::Running);
        Ok(App::from_shared(shared, Vec::new()))
    }
}

/// A `dyn TraceSource` lookup at `connect` that answered neither a source nor `NotFound`.
fn trace_source_failure(graph: &crate::graph::Graph, error: LookupError) -> ConnectError {
    let module = graph.module(graph.root).name.clone();
    match error {
        LookupError::Construct { reason, .. } => {
            let key = Key::of::<dyn TraceSource, ()>().name(BindingKind::Single);
            ConnectError::Construct { key, module, reason: *reason }
        }
        error => ConnectError::TraceSource { module, error },
    }
}

impl App<Connected> {
    /// Queues a transport's server; [`listen`](Self::listen) prepares and binds every queued
    /// server, in the order queued. Nothing is checked or bound here.
    pub fn bind(mut self, server: impl Server) -> App<Connected> {
        self.servers.push(Box::new(server));
        self
    }

    /// Prepares every queued transport, then binds them in the order they were queued.
    ///
    /// An app a handle's `close` has already shut down is not refused: its transports bind and
    /// `listen` answers `Ok`, [`serve`](App::serve) returns that shutdown's outcome at once, and the
    /// servers drop without their `close`.
    ///
    /// # Errors
    ///
    /// 1. `prepare` on every server: route tables, duplicate checks, TLS loading, CORS
    ///    validation, endpoint parsing, inherited sockets. Every failure is collected and
    ///    reported together as `StartupError::Configure`; nothing has bound yet, so a
    ///    configuration error is always reported before a port conflict. A `prepare` that panics
    ///    is caught and reported as that server's entry, its `source` holding a
    ///    [`PreparePanicked`], and the other servers still prepare. The same report carries an
    ///    entry, ahead of the servers', for each controller no queued server serves, naming the
    ///    controller and its transport, unless [`AppBuilder::unserved`] names that transport: a
    ///    controller of a transport the app binds no server for, and a WebSocket gateway declared
    ///    `port = own` with no standalone WebSocket server queued.
    /// 2. `bind` on each server in order, as `StartupError::Bind`. A `bind` that panics is caught
    ///    and reported as that server's failure, its `source` the panic's message, which
    ///    [`is_panic`](crate::is_panic) recognises. When one fails, those already bound are closed
    ///    before the error returns, so a refused app holds no sockets: every `close` at once, each
    ///    bounded and its panic caught as at the shutdown's close step, and each one that fails,
    ///    panics or exceeds its bound recorded in `Bind`'s `teardown`.
    ///
    /// Refuses an app that binds a transport with no `Runtime` before either step, one given
    /// `.timer(..)` alone included: `StartupError::Bind` carrying `RuntimeMissing` in its `source`,
    /// naming every queued server's transport.
    ///
    /// A failed `listen` then undoes `connect`: the `OnModuleDestroy` hooks run for every binding
    /// and module that had initialized, the lazily loaded ones first, in the order the shutdown's
    /// destroy step runs them, each under its bound and all under a `shutdown_timeout` cap that
    /// starts as the clean-up does. What they record is in `Bind`'s `teardown` or in
    /// [`ConfigureErrors::teardown`](crate::ConfigureErrors::teardown). No before-shutdown or
    /// on-shutdown hook runs, the app never having served.
    ///
    /// A `close` on a handle taken earlier may meet the clean-up. The app has one shutdown, and
    /// which of the two runs the hooks depends on when the `close` is first polled:
    /// - Before the destroy step has begun, which includes while the bound servers close: the
    ///   `close` runs the whole shutdown, its before-shutdown and on-shutdown hooks included, and
    ///   its outcome reports the hooks that failed. `listen` waits for it, and `teardown` holds the
    ///   servers' `close` failures alone.
    /// - During the destroy step: the `close` waits for it, runs no hook again and answers `Ok`,
    ///   even when a destroy hook failed. That failure is in `listen`'s `teardown` alone.
    /// - Called once `listen` has returned: it answers [`ShutdownFailure::Dropped`].
    ///
    /// The singletons drop with the app's shared state, at its last handle's drop. Dropping the
    /// returned future drops the app and stops the clean-up at its current await: a `close` already
    /// called on a handle resumes the shutdown, and without one the hooks not yet run never run.
    pub async fn listen(mut self) -> Result<App<Bound>, StartupError> {
        let mut queued = std::mem::take(&mut self.servers);
        if self.shared.config.runtime.is_none()
            && let Some(server) = queued.first()
        {
            let transport = server.transport_name();
            let refusal = RuntimeMissing::of(transport, queued.iter().map(|server| server.transport_name()));
            let text = refusal.to_string();
            drop(queued);
            let teardown = shutdown::listen_failed(&self.shared, &[]).await;
            return Err(StartupError::Bind { transport, source: Redacted::from_parts(Box::new(refusal), text), teardown });
        }
        let handle = self.handle();

        let transports: Vec<TypeName> = queued.iter().map(|server| server.transport_name()).collect();
        let mut refused = unserved_controllers(&self.shared.graph(), &transports, &self.shared.config.unserved);

        // A panic in one server's `prepare` is that server's failure: the others still prepare,
        // and the panicked server drops with the rest when `listen` returns, which is where a
        // transport lets go of what its `prepare` took.
        for server in &mut queued {
            let transport = server.transport_name();
            match CatchUnwind::new(async { server.prepare(&handle).await }).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => refused.push((transport, error)),
                Err(payload) => {
                    let message = redact_panic(&self.shared.graph().secrets, payload);
                    refused.push((transport, Box::new(PreparePanicked { message })));
                }
            }
        }
        if !refused.is_empty() {
            let report = ConfigureErrors::collect(refused, &self.shared.graph().secrets);
            // The servers drop first: a transport lets go of what its `prepare` took at its drop.
            drop(queued);
            let teardown = shutdown::listen_failed(&self.shared, &[]).await;
            return Err(StartupError::Configure(report.with_teardown(teardown)));
        }

        let mut bound: Vec<Arc<dyn ErasedServer>> = Vec::with_capacity(queued.len());
        let mut queued = queued.into_iter();
        while let Some(mut server) = queued.next() {
            let transport = server.transport_name();
            let failed = match CatchUnwind::new(async { server.bind(&handle).await }).await {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(redact(&self.shared.graph().secrets, error)),
                Err(payload) => Some(redact_panic(&self.shared.graph().secrets, payload)),
            };
            if let Some(source) = failed {
                // The failed server and those not yet bound drop before the clean-up, as after a
                // refused `prepare`; a server's `bind` is all-or-nothing for its own listeners.
                drop(server);
                drop(queued);
                let teardown = shutdown::listen_failed(&self.shared, &bound).await;
                return Err(StartupError::Bind { transport, source, teardown });
            }
            bound.push(Arc::from(server));
        }
        *self.shared.servers.lock().unwrap_or_else(PoisonError::into_inner) = bound;
        Ok(App::from_shared(self.shared, Vec::new()))
    }

    /// A `Clone + Send + Sync` view of the app, for a background task or a host embedding it;
    /// see [`AppHandle`].
    pub fn handle(&self) -> AppHandle {
        AppHandle { shared: Arc::clone(&self.shared) }
    }

    /// `T` with the root module's visibility, outside any execution: a singleton, a value, or a
    /// transient built for this call. An execution-scoped binding answers
    /// `LookupError::ExecutionRequired`; read it inside [`execute`](Self::execute). From the
    /// shutdown's destroy step on, a singleton lookup answers `LookupError::Closed`.
    ///
    /// ```
    /// # use ulo::{App, injectable, module};
    /// # use ulo_runtime_tokio::Tokio;
    /// pub struct Greeter;
    ///
    /// #[injectable]
    /// impl Greeter {
    ///     fn new() -> Self {
    ///         Greeter
    ///     }
    /// }
    ///
    /// #[module(providers = [Greeter])]
    /// pub struct AppModule;
    ///
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let app = App::builder(AppModule).runtime(Tokio::current()).wire()?.connect().await?;
    /// let greeter = app.get::<Greeter>().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn get<T: ?Sized + Send + Sync + 'static>(&self) -> Result<Dep<T>, LookupError> {
        self.shared.get_root::<T>().await
    }

    /// The one module of type `M`, as a [`ModuleRef`] that resolves and executes with its
    /// visibility: `LookupError::AmbiguousModule` if several configurations of it are registered,
    /// `LookupError::NotFound` with `LookupKind::Module` if none is. `M` is the type a module's
    /// identity names, the owner type for a `DynamicModule`.
    pub fn module<M: 'static>(&self) -> Result<ModuleRef, LookupError> {
        self.shared.find_module::<M>(None)
    }

    /// The instance of `M` imported as `.keyed::<Q>()`. `LookupError::NotFound` with
    /// `LookupKind::Module` when the graph holds none.
    pub fn module_keyed<M: 'static, Q: 'static>(&self) -> Result<ModuleRef, LookupError> {
        self.shared.find_module::<M>(Some(Qualifier::of::<Q>()))
    }

    /// The module whose identity is `config`'s: one configuration of a module type registered
    /// with several, `app.module_of(&DbModule::for_root(url))`, a keyed one written
    /// `.keyed::<Q>()` as it was imported. Nothing is loaded or built: a module the graph does not
    /// hold is `LookupError::NotFound` with `LookupKind::Module`.
    pub fn module_of<M: Module>(&self, config: &M) -> Result<ModuleRef, LookupError> {
        self.shared.module_of(config)
    }

    /// A standalone execution with the root module's visibility: a job, a CLI command, a
    /// scheduled task, a test. Execution-scoped bindings are built in it, the drain waits for it,
    /// and an [`ExecOptions::deadline`] fires its cancellation. Refused from Draining on with
    /// `Closed`. `execute` drops the execution when the closure's future completes, which fires
    /// no cancellation; a subtask that outlives it takes `exec.handle()`.
    ///
    /// A stream built from the execution is consumed inside the closure: it ends when `execute`
    /// returns, and a read it makes afterwards answers `LookupError::ExecutionEnded`.
    ///
    /// ```
    /// # use ulo::{App, Dep, ExecOptions, ExecutionRef, LookupError, Module, ModuleDef, ModuleIdentity};
    /// # use ulo_runtime_tokio::Tokio;
    /// # struct Clock;
    /// # struct Root;
    /// # impl Module for Root {
    /// #     fn identity(&self) -> ModuleIdentity {
    /// #         ModuleIdentity::of_type::<Self>()
    /// #     }
    /// #     fn register(&self, m: &mut ModuleDef<'_>) {
    /// #         m.singleton(|| async { Clock });
    /// #     }
    /// # }
    /// /// A reply source reading through its execution on every item.
    /// struct Ticks(ExecutionRef);
    ///
    /// impl Ticks {
    ///     async fn next(&self) -> Result<Dep<Clock>, LookupError> {
    ///         self.0.get::<Clock>().await
    ///     }
    /// }
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let app = App::builder(Root).runtime(Tokio::current()).wire()?.connect().await?;
    /// // Consumed inside the closure: the execution is alive for every read.
    /// app.execute(ExecOptions::new(), async |exec| {
    ///     let ticks = Ticks(exec.handle());
    ///     ticks.next().await.map(|_| ())
    /// })
    /// .await??;
    ///
    /// // Returned out of it: the execution has ended, and the next read is `ExecutionEnded`.
    /// let ticks = app.execute(ExecOptions::new(), async |exec| Ticks(exec.handle())).await?;
    /// assert!(matches!(ticks.next().await, Err(LookupError::ExecutionEnded { .. })));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// An inherent `async fn`, so its future is `Send` whenever the closure's future is.
    pub async fn execute<F, R>(&self, opts: ExecOptions, f: F) -> Result<R, Closed>
    where
        F: AsyncFnOnce(&Execution) -> R,
    {
        let root = self.shared.graph().root;
        self.shared.execute(root, opts, None, f).await
    }

    /// Runs the shutdown sequence with no sockets to close: for a job, a CLI command or a test
    /// that stops after `connect()`. `signal` reaches the before-shutdown and shutdown hooks, and
    /// [`Shutdown::signal`](crate::Shutdown) reports it, unless a `close` on a handle triggered the
    /// shutdown first.
    ///
    /// # Errors
    ///
    /// `ShutdownError` when any step recorded a failure: a hook that failed, panicked, overran or
    /// was skipped past `shutdown_timeout`. Its `report` holds the same `Shutdown` an `Ok` would. Every
    /// step runs whatever the earlier ones recorded.
    ///
    /// The future owns the app, and dropping it is the `App` value's drop. Dropped before the
    /// sequence's close step has ended, with no `close` on a handle holding a claim, the hooks not
    /// yet run never run, and a `close` on a handle then answers [`ShutdownFailure::Dropped`]. An
    /// [`AppHandle::close`] future held at that moment resumes the sequence instead.
    pub async fn close(self, signal: Signal) -> Result<Shutdown, ShutdownError> {
        shutdown::close(&self.shared, signal).await
    }
}

impl App<Bound> {
    /// A `Clone + Send + Sync` view of the app that outlives `serve`: take it before `serve` to
    /// [`close`](AppHandle::close) the app from another task. See [`AppHandle`].
    pub fn handle(&self) -> AppHandle {
        AppHandle { shared: Arc::clone(&self.shared) }
    }

    /// Every address the bound transports listen on, in bind order: port 0 reports the port the
    /// OS chose. Empty once the shutdown's close step has run, whatever
    /// each server's `close` returned: a close that timed out, errored or panicked releases its
    /// server too.
    pub fn addresses(&self) -> Vec<BoundAddr> {
        let servers = self.shared.servers.lock().unwrap_or_else(PoisonError::into_inner);
        servers.iter().flat_map(|server| server.bound()).collect()
    }

    /// Serves until `signal` resolves, a `close` on any handle, or a transport's `serve` ends,
    /// whichever comes first, then runs the shutdown sequence and returns its outcome.
    ///
    /// `signal` is any future answering a [`Signal`]: `ulo_runtime_tokio::shutdown_signal()` for
    /// SIGINT and SIGTERM, or one of the caller's own. The core installs no signal handler. A panic
    /// in `signal` is not caught: it leaves `serve`, the app drops as described under
    /// [`App`]'s dropping, and no hook runs.
    ///
    /// The sequence runs the before-shutdown hooks, stops accepting and drains, cancels what is
    /// left, runs the destroy hooks, closes every transport and runs the shutdown hooks; a failing
    /// step never stops it. `Err` carries the same report as `Ok` beside every failure recorded.
    ///
    /// Dropping the returned future releases the servers without running their `close`; see
    /// [`App`].
    ///
    /// Each transport's `Server::serve` is polled from here until the shutdown's outcome, so a
    /// transport keeps serving through the before-shutdown stage and the drain. One whose `serve`
    /// ends before any other trigger, returning `Err` or returning `Ok` while the app is running,
    /// starts the same shutdown under a signal naming the transport: every server is drained and
    /// closed and every hook runs, and the outcome is `Err` with
    /// [`ShutdownFailure::Serve`] naming that transport listed
    /// first, its error redacted, which every `close` caller receives too. A `serve` that panics
    /// is caught on each poll and ends the same way, as [`ServeEnd::Panicked`] holding the
    /// redacted message; the other servers drain and close as for an `Err`. A `serve` that ends once
    /// the shutdown has begun is not a failure.
    pub async fn serve(self, signal: impl Future<Output = Signal> + Send) -> Result<Shutdown, ShutdownError> {
        let shared = self.shared;
        let servers: Vec<Arc<dyn ErasedServer>> = shared.servers.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let mut serving: Vec<Option<BoxFuture<'_, Result<(), BoxError>>>> =
            servers.iter().map(|server| Some(server.serve())).collect();

        let trigger = {
            let mut signal = pin!(signal);
            let mut triggered = shared.shutdown.triggered();
            poll_fn(|cx| {
                if let Poll::Ready(own) = signal.as_mut().poll(cx) {
                    return Poll::Ready(own);
                }
                // A `close` won; its sequence is already running, and `close` below joins it
                // whatever signal it is handed.
                if Pin::new(&mut triggered).poll(cx).is_ready() {
                    return Poll::Ready(shared.shutdown.winning_signal().unwrap_or_else(|| Signal::new("close")));
                }
                for (server, slot) in servers.iter().zip(serving.iter_mut()) {
                    let Some(fut) = slot else { continue };
                    let Poll::Ready(result) = poll_serve(fut, cx, &shared.graph().secrets) else { continue };
                    *slot = None;
                    let transport = server.transport_name();
                    let (signal, end, failed) = match result {
                        Err(panic) => {
                            let failed = format!("panicked: {panic}");
                            (Signal::new(format!("transport `{transport}` failed: {failed}")), ServeEnd::Panicked(panic), Some(failed))
                        }
                        Ok(Err(error)) => {
                            let reason = redact(&shared.graph().secrets, error);
                            let failed = reason.to_string();
                            (Signal::new(format!("transport `{transport}` failed: {failed}")), ServeEnd::Errored(reason), Some(failed))
                        }
                        Ok(Ok(())) => (Signal::new(format!("transport `{transport}` stopped serving")), ServeEnd::Returned, None),
                    };
                    // A trigger that arrived since `triggered` was polled wins, and this end is
                    // then part of that shutdown rather than its cause.
                    let won = shared.shutdown.trigger_with(signal.clone(), Some(ShutdownFailure::Serve { transport, end }));
                    if !won && let Some(failed) = failed {
                        discarded(transport, &failed);
                    }
                    return Poll::Ready(signal);
                }
                Poll::Pending
            })
            .await
        };

        let mut closing = pin!(shutdown::close(&shared, trigger));
        poll_fn(|cx| {
            for (server, slot) in servers.iter().zip(serving.iter_mut()) {
                if let Some(fut) = slot
                    && let Poll::Ready(result) = poll_serve(fut, cx, &shared.graph().secrets)
                {
                    *slot = None;
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => discarded(server.transport_name(), &redact(&shared.graph().secrets, error).to_string()),
                        Err(panic) => discarded(server.transport_name(), &format!("panicked: {panic}")),
                    }
                }
            }
            closing.as_mut().poll(cx)
        })
        .await
    }
}

/// Polls one transport's `serve` inside `catch_unwind`: a panic is that transport's failure, an
/// `Err` holding the redacted payload. The future is dropped by the caller and never polled again.
fn poll_serve(
    fut: &mut BoxFuture<'_, Result<(), BoxError>>,
    cx: &mut Context<'_>,
    secrets: &SecretRegistry,
) -> Poll<Result<Result<(), BoxError>, Redacted>> {
    match catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(cx))) {
        Ok(poll) => poll.map(Ok),
        Err(payload) => Poll::Ready(Err(redact_panic(secrets, payload))),
    }
}

/// A `serve` that failed once another trigger had arrived: the outcome reports that trigger
/// alone, so the failure reaches the log and nothing else.
fn discarded(transport: TypeName, error: &str) {
    tracing::warn!(
        transport = %transport,
        error,
        "a transport's `serve` failed after the shutdown was triggered; the outcome reports the trigger alone"
    );
}
