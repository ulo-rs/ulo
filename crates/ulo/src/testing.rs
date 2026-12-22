//! Testing an application: [`TestApp`] wires the production module graph with some bindings or
//! modules replaced, [`TestServer`] serves it, and [`ScriptedTimer`] is a clock the test moves.
//!
//! # Overrides
//!
//! An override replaces the recipe of an existing key and keeps its origin module, its scope,
//! its visibility and its exports. The replaced binding's readiness check and lifecycle hooks, a
//! `.ready(..)`, an `.on_init(..)` or `.on_destroy(..)` and its type's own hooks, belong to the
//! implementation it replaces and are dropped with it; the bindings that implementation read stay
//! in the graph, built as before, since another binding may read them too.
//!
//! Overriding a second key of a binding, the `dyn UserRepo` of `PgUserRepo as dyn UserRepo` or of
//! `.also_as::<dyn UserRepo>(..)`, takes that key alone: readers of `dyn UserRepo` get the
//! override, and `PgUserRepo` stays bound under its own type, built by `connect`, with its
//! readiness check and hooks run. To keep `PgUserRepo` from being built, override it under its own
//! type or replace its module.
//!
//! To leave out a module's bindings, checks and imports together, replace the module with
//! [`TestApp::replace_module`].
//!
//! An override names no module unless it is scoped with `in_module*` or `everywhere`. Unscoped,
//! it must match exactly one binding in the graph: one that matches none is a wiring error,
//! which catches a stale mock after a refactor, and one that matches several is a wiring error
//! listing every match. An override cannot change a key's kind; `override_many` replaces a whole
//! collection.
//!
//! An override targets `T @ ()`. A binding written `.qualified::<Q>()` is reached by the same
//! method on the pending override, after every override kind and before any scope:
//! `.override_value::<PgPool>(fake).qualified::<Replica>().in_module::<DbModule>()`.
//!
//! # Serving
//!
//! A test that serves the app over a socket starts it with [`TestServer::start_on`], which takes
//! any [`Server`](crate::Server), an HTTP, WebSocket or gRPC one, and serves it in a task of the
//! runtime the `TestApp` was given. The core binds no socket and names no runtime: the runtime
//! crates supply `ulo_runtime_tokio::testing::start` and `ulo_runtime_smol::testing::start`, which
//! take the servers and set the runtime.
//!
//! # Time in a test
//!
//! [`ScriptedTimer`] is the clock for a test that pins a deadline: no sleep it hands out ends
//! until the test advances it. It needs no runtime and no feature, so a user's test names it with
//! `ulo` as the only dependency.
//!
//! A paused tokio clock (`tokio::time::pause`) is the wrong tool for an app that owns servers.
//! It advances on its own whenever the runtime has nothing else to do, and a server waiting on a
//! request in flight has only its own timers to run: the clock jumps to them. A request that
//! should have taken milliseconds then measures tens of seconds of clock time, the servers' drain
//! and idle timers having fired. Hand the app a scripted clock instead, advance it where the test
//! means time to pass, and read what the code under test is waiting on:
//!
//! ```
//! use std::future::Future;
//! use std::task::{Context, Poll, Waker};
//! use std::time::Duration;
//! use ulo::Timer;
//! use ulo::testing::ScriptedTimer;
//!
//! let clock = ScriptedTimer::new();
//! let grace = Duration::from_secs(30);
//! let mut sleep = clock.sleep(grace);
//! let mut cx = Context::from_waker(Waker::noop());
//!
//! // Nothing moves the clock but the test: the sleep stays pending however long it is polled.
//! assert!(sleep.as_mut().poll(&mut cx).is_pending());
//! assert_eq!(clock.live(grace), 1);
//!
//! clock.advance(Duration::from_secs(29));
//! assert!(sleep.as_mut().poll(&mut cx).is_pending());
//! assert_eq!(clock.pending_at(grace), Some(clock.elapsed()));
//!
//! clock.advance(Duration::from_secs(1));
//! assert!(sleep.as_mut().poll(&mut cx).is_ready());
//! drop(sleep);
//! assert_eq!(clock.live(grace), 0);
//! ```
//!
//! In a user's `Cargo.toml` nothing beyond the dependency every ulo application has is needed:
//!
//! ```toml
//! [dependencies]
//! ulo = "..."
//! ```

mod scripted;
mod server;
pub use scripted::ScriptedTimer;
pub use server::TestServer;

use std::any::{TypeId, type_name};
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;
use std::time::Duration;

use crate::app::{App, AppBuilder, Connected, Wired};
use crate::binding::factory::{Factory, erase_factory, erase_try_factory};
use crate::binding::{Instance, Qualifier, Recipe, instance_of};
use crate::dependency::Dependencies;
use crate::error::StartupError;
use crate::execution::trace::TraceMode;
use crate::key::Key;
use crate::module::{Module, ModuleIdentity};
use crate::runtime::Runtime;
use crate::timer::{BoxError, Timer};

/// The [`TestApp`] state in which no override is waiting to be scoped.
pub enum Settled {}

/// The [`TestApp`] state after an `override_*` call: [`qualified`](TestApp::qualified) may
/// requalify the override, and [`in_module`](TestApp::in_module) and its siblings or
/// [`everywhere`](TestApp::everywhere) may scope it.
pub enum Pending {}

/// The [`TestApp`] state after [`override_many`](TestApp::override_many), which `qualified` may
/// requalify. A collection is app-wide, so there is no module to scope it to.
pub enum PendingMany {}

/// Builds an application for a test: `TestApp::of(AppModule)`, then overrides, module
/// replacements and builder knobs, then [`wire`](Self::wire) or [`connect`](Self::connect).
///
/// It wraps the [`AppBuilder`] of the production root module, so the graph
/// under test is the one the application runs, with the replacements applied when it is wired.
/// Each override returns the builder in its [`Pending`] state, where the next call may qualify or
/// scope it; any other call settles it.
///
/// ```
/// # use std::sync::Arc;
/// # use ulo::testing::TestApp;
/// # trait UserRepo: Send + Sync {}
/// # #[derive(Default)]
/// # struct InMemoryRepo;
/// # impl UserRepo for InMemoryRepo {}
/// # struct NullAudit;
/// # type AuditLog = NullAudit;
/// # #[ulo::module]
/// # struct AppModule;
/// # #[ulo::module]
/// # struct BillingModule;
/// # #[ulo::module]
/// # struct MailModule;
/// # #[ulo::module]
/// # struct FakeMailModule;
/// # async fn f() -> Result<(), Box<dyn std::error::Error>> {
/// let app = TestApp::of(AppModule)
///     .override_value::<dyn UserRepo>(Arc::new(InMemoryRepo::default()))
///     .override_value::<AuditLog>(Arc::new(NullAudit)).in_module::<BillingModule>()
///     .replace_module(MailModule, FakeMailModule)
///     .connect()
///     .await?;
/// # Ok(())
/// # }
/// ```
pub struct TestApp<S = Settled> {
    builder: AppBuilder,
    _s: PhantomData<S>,
}

/// The overrides and replacements a `TestApp` carries into `wire()`.
#[derive(Default)]
pub(crate) struct TestPlan {
    pub(crate) overrides: Vec<Override>,
    pub(crate) collections: Vec<CollectionOverride>,
    pub(crate) replacements: Vec<Replacement>,
}

#[derive(Clone)]
pub(crate) struct Override {
    pub(crate) key: Key,
    pub(crate) recipe: Recipe,
    /// The replacement recipe's own dependencies: a factory's parameters, empty for a value.
    /// They take the place of the replaced binding's dependencies, since the replaced recipe no
    /// longer reads them.
    pub(crate) dependencies: Dependencies,
    pub(crate) target: OverrideTarget,
    pub(crate) location: &'static Location<'static>,
}

#[derive(Clone)]
pub(crate) enum OverrideTarget {
    /// Must match exactly one binding.
    Unscoped,
    /// Every instance of the module type; ambiguous over several.
    ModuleType { ty: TypeId, name: &'static str },
    ModuleKeyed { ty: TypeId, name: &'static str, qualifier: Qualifier },
    Module(ModuleIdentity),
    Everywhere,
}

#[derive(Clone)]
pub(crate) struct CollectionOverride {
    pub(crate) key: Key,
    pub(crate) items: Vec<Instance>,
    pub(crate) location: &'static Location<'static>,
}

pub(crate) struct Replacement {
    pub(crate) original: ModuleIdentity,
    pub(crate) replacement: Box<dyn Module>,
    pub(crate) location: &'static Location<'static>,
}

impl TestApp {
    /// A test builder over the module graph rooted at `root`, the application's own root module.
    pub fn of(root: impl Module) -> TestApp<Settled> {
        let mut builder = App::builder(root);
        builder.plan = Some(TestPlan::default());
        TestApp { builder, _s: PhantomData }
    }
}

impl<S> TestApp<S> {
    /// Replaces the recipe of the binding under `T` with a shared value, dropping the binding's
    /// readiness check and hooks with it. Unscoped, it must match exactly one binding when
    /// `wire()` runs.
    ///
    /// Where `T` is a second key, the `dyn Repo` of `PgRepo as dyn Repo`, only that key is
    /// replaced: `PgRepo` is still built and its check and hooks still run, unless it is overridden
    /// under its own type or its module replaced.
    ///
    /// `override_value::<dyn Timer>` is a wiring error: set it with [`timer`](Self::timer).
    /// `override_value::<dyn Runtime>` is one too: set it with [`runtime`](Self::runtime).
    #[track_caller]
    pub fn override_value<T: ?Sized + Send + Sync + 'static>(self, value: Arc<T>) -> TestApp<Pending> {
        let location = Location::caller();
        self.push_override(Override {
            key: Key::of::<T, ()>(),
            recipe: Recipe::Value(instance_of(value)),
            dependencies: Dependencies::default(),
            target: OverrideTarget::Unscoped,
            location,
        })
    }

    /// Replaces the recipe of the binding under the factory's output type with `factory`, an
    /// async closure whose parameters are injection points, dropping the binding's readiness
    /// check and hooks with it. The factory's own parameters take the place of the replaced
    /// binding's dependencies.
    #[track_caller]
    pub fn override_factory<Args, F>(self, factory: F) -> TestApp<Pending>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        let location = Location::caller();
        let mut dependencies = Dependencies::default();
        <F as Factory<Args>>::dependencies(&mut dependencies);
        self.push_override(Override {
            key: Key::of::<F::Output, ()>(),
            recipe: Recipe::Factory(erase_factory::<Args, F>(factory)),
            dependencies,
            target: OverrideTarget::Unscoped,
            location,
        })
    }

    /// [`override_factory`](Self::override_factory) for a factory answering a `Result`: the
    /// binding is the one under the `Ok` type, and an `Err` fails its construction.
    #[track_caller]
    pub fn override_try_factory<Args, F, T, E>(self, factory: F) -> TestApp<Pending>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let mut dependencies = Dependencies::default();
        <F as Factory<Args>>::dependencies(&mut dependencies);
        self.push_override(Override {
            key: Key::of::<T, ()>(),
            recipe: Recipe::Factory(erase_try_factory::<Args, F, T, E>(factory)),
            dependencies,
            target: OverrideTarget::Unscoped,
            location,
        })
    }

    /// Replaces every contribution to the collection `T` with `items`; `.qualified::<Q>()`
    /// targets the collection `T @ Q` instead.
    #[track_caller]
    pub fn override_many<T: ?Sized + Send + Sync + 'static>(
        self,
        items: impl IntoIterator<Item = Arc<T>>,
    ) -> TestApp<PendingMany> {
        let location = Location::caller();
        let mut this = self.into_state::<PendingMany>();
        this.plan().collections.push(CollectionOverride {
            key: Key::of::<T, ()>(),
            items: items.into_iter().map(instance_of).collect(),
            location,
        });
        this
    }

    /// Swaps a module by identity, removing its whole subgraph: the original's bindings, their
    /// checks and hooks, its own hooks, and every module only it imports are left out of the
    /// graph, so a test whose fake must not reach a production dependency, a mail host or a
    /// database the original's readiness check dials, replaces the module rather than overriding a
    /// binding in it. The original's `register` still runs once, into a module the wiring drops,
    /// to read what it exports: a `register` that reads the environment reads it in the test. The
    /// replacement must export a superset of the original's keys, or wiring reports what is
    /// missing. An original no module imports is a wiring error,
    /// `ReplacementUnmatched`, the same stale mock an override that matches nothing is, and a
    /// second replacement of one original is `DuplicateReplacement`, naming both calls.
    #[track_caller]
    pub fn replace_module(self, original: impl Module, replacement: impl Module) -> TestApp<Settled> {
        let location = Location::caller();
        let mut this = self.into_state::<Settled>();
        this.plan().replacements.push(Replacement {
            original: original.identity(),
            replacement: Box::new(replacement),
            location,
        });
        this
    }

    /// The one clock that times the drain, the hooks, the constructions and the readiness
    /// checks, and that services read as `Dep<dyn Timer>`. It sets only the clock, as
    /// [`AppBuilder::timer`](crate::AppBuilder::timer) does, and it wins over the runtime's in
    /// either order: `.runtime(r).timer(t)` and `.timer(t).runtime(r)` both spawn on `r` and time
    /// with `t`, a real executor under a test's clock.
    #[track_caller]
    pub fn timer(self, timer: impl Timer) -> TestApp<Settled> {
        TestApp { builder: self.builder.timer(timer), _s: PhantomData }
    }

    /// The clock and executor, as [`AppBuilder::runtime`](crate::AppBuilder::runtime) sets them:
    /// services read it as `Dep<dyn Runtime>`, and as `Dep<dyn Timer>`. Its clock is the app's only
    /// when no [`timer`](Self::timer) was given, so `.timer(t).runtime(r)` spawns on `r` and times
    /// with `t`.
    #[track_caller]
    pub fn runtime(self, runtime: impl Runtime) -> TestApp<Settled> {
        TestApp { builder: self.builder.runtime(runtime), _s: PhantomData }
    }

    /// How long the shutdown waits for in-flight executions, as
    /// [`AppBuilder::drain_timeout`](crate::AppBuilder::drain_timeout) sets it.
    pub fn drain_timeout(self, d: Duration) -> TestApp<Settled> {
        TestApp { builder: self.builder.drain_timeout(d), _s: PhantomData }
    }

    /// The cap on the whole close sequence, as
    /// [`AppBuilder::shutdown_timeout`](crate::AppBuilder::shutdown_timeout) sets it.
    pub fn shutdown_timeout(self, d: Duration) -> TestApp<Settled> {
        TestApp { builder: self.builder.shutdown_timeout(d), _s: PhantomData }
    }

    /// The default bound on a lifecycle hook, as
    /// [`AppBuilder::hook_timeout`](crate::AppBuilder::hook_timeout) sets it.
    #[track_caller]
    pub fn hook_timeout(self, d: Duration) -> TestApp<Settled> {
        TestApp { builder: self.builder.hook_timeout(d), _s: PhantomData }
    }

    /// The default bound on a construction, as
    /// [`AppBuilder::construct_timeout`](crate::AppBuilder::construct_timeout) sets it.
    #[track_caller]
    pub fn construct_timeout(self, d: Duration) -> TestApp<Settled> {
        TestApp { builder: self.builder.construct_timeout(d), _s: PhantomData }
    }

    /// Whether the app reads and writes W3C trace headers, as
    /// [`AppBuilder::trace`](crate::AppBuilder::trace) sets it.
    pub fn trace(self, mode: TraceMode) -> TestApp<Settled> {
        TestApp { builder: self.builder.trace(mode), _s: PhantomData }
    }

    /// Builds and validates the graph with the overrides and replacements applied, as
    /// [`AppBuilder::wire`](crate::AppBuilder::wire) does.
    ///
    /// # Errors
    ///
    /// `StartupError::Wiring` with every error `AppBuilder::wire` reports, and every override
    /// that matches no binding or, unscoped, several, that names a collection as a single binding
    /// or the reverse, or whose `in_module` type has several instances; every replacement whose
    /// original no module imports, that replaces an original a second time, or that leaves out a
    /// key the original exports.
    pub fn wire(self) -> Result<App<Wired>, StartupError> {
        self.builder.wire()
    }

    /// [`wire`](Self::wire), then [`App::connect`], which builds the singletons and runs the init
    /// hooks.
    ///
    /// # Errors
    ///
    /// What `wire` reports, or what `connect` reports: a failed construction, readiness check or
    /// init hook.
    pub async fn connect(self) -> Result<App<Connected>, StartupError> {
        self.builder.wire()?.connect().await
    }

    fn push_override(self, item: Override) -> TestApp<Pending> {
        let mut this = self.into_state::<Pending>();
        this.plan().overrides.push(item);
        this
    }

    fn into_state<S2>(self) -> TestApp<S2> {
        TestApp { builder: self.builder, _s: PhantomData }
    }

    fn plan(&mut self) -> &mut TestPlan {
        self.builder.plan.get_or_insert_with(TestPlan::default)
    }
}

impl TestApp<Pending> {
    /// Targets the last override at the binding `T @ Q` rather than `T @ ()`. A second call
    /// replaces the first qualifier. Inside a keyed module a binding's own key is unqualified,
    /// and `in_module_keyed::<M, Q>()` reaches it without this.
    pub fn qualified<Q: 'static>(self) -> TestApp<Pending> {
        let mut this = self;
        if let Some(last) = this.plan().overrides.last_mut() {
            last.key = last.key.requalified::<Q>();
        }
        this
    }

    /// Scopes the last override to the module of type `M`; over several instances of `M`,
    /// configured or keyed, it is itself ambiguous and fails as one.
    pub fn in_module<M: 'static>(self) -> TestApp<Settled> {
        self.scope_last(OverrideTarget::ModuleType { ty: TypeId::of::<M>(), name: type_name::<M>() })
    }

    /// Scopes the last override to the keyed instance `Q` of `M`.
    pub fn in_module_keyed<M: 'static, Q: 'static>(self) -> TestApp<Settled> {
        self.scope_last(OverrideTarget::ModuleKeyed { ty: TypeId::of::<M>(), name: type_name::<M>(), qualifier: Qualifier::of::<Q>() })
    }

    /// Scopes the last override to the module with `config`'s identity.
    pub fn in_module_of<M: Module>(self, config: &M) -> TestApp<Settled> {
        self.scope_last(OverrideTarget::Module(config.identity()))
    }

    /// Replaces every binding the last override matches.
    pub fn everywhere(self) -> TestApp<Settled> {
        self.scope_last(OverrideTarget::Everywhere)
    }

    /// `Pending` exists only after an `override_*` call pushed an override, so the last one is
    /// the one this scopes.
    fn scope_last(self, target: OverrideTarget) -> TestApp<Settled> {
        let mut this = self.into_state::<Settled>();
        if let Some(last) = this.plan().overrides.last_mut() {
            last.target = target;
        }
        this
    }
}

/// An override left unscoped is a complete state: it must match exactly one binding when `wire()`
/// runs. The server starters take `impl Into<TestApp>`, so an app whose last call was an
/// `override_*` starts as it is.
impl From<TestApp<Pending>> for TestApp<Settled> {
    fn from(app: TestApp<Pending>) -> Self {
        app.into_state()
    }
}

/// A collection override left unqualified targets the unqualified collection.
impl From<TestApp<PendingMany>> for TestApp<Settled> {
    fn from(app: TestApp<PendingMany>) -> Self {
        app.into_state()
    }
}

impl TestApp<PendingMany> {
    /// Targets the last `override_many` at the collection `T @ Q`, the one contributions written
    /// `.qualified::<Q>()` build and `Many<T, Q>` reads.
    pub fn qualified<Q: 'static>(self) -> TestApp<Settled> {
        let mut this = self.into_state::<Settled>();
        if let Some(last) = this.plan().collections.last_mut() {
            last.key = last.key.requalified::<Q>();
        }
        this
    }
}
