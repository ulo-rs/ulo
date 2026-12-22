//! Lifecycle hooks: the five traits a constructed type implements, the `Hooks<T>` registry
//! `Construct::hooks` fills, and the erased record the lifecycle runner executes.
//!
//! Each trait carries its own `TIMEOUT`, so a type implementing two hooks bounds each
//! separately. To read one on a type implementing several, write it fully qualified,
//! `<T as OnModuleInit>::TIMEOUT`; `Self::TIMEOUT` is ambiguous there.
//!
//! The `Construct<Scope: HookCapable>` supertrait makes a hook on an explicitly execution-scoped
//! or transient type a compile error.

use std::any::type_name;
use std::fmt;
use std::future::Future;
use std::panic::Location;
use std::sync::Arc;

use crate::binding::{Instance, downcast_instance};
use crate::construct::Construct;
use crate::dependency::Dependencies;
use crate::resolver::Resolver;
use crate::scope::HookCapable;
use crate::signal::Signal;
use crate::timer::{BoxError, BoxFuture, Bound};
use crate::type_name::short_type_name;

/// Runs during `connect`, once every singleton is built and its readiness check has passed:
/// open a connection pool's first session, warm a cache, register with a peer.
///
/// The init hooks of the whole graph run one at a time, in dependency order, so a hook finds
/// every singleton it reads already initialized; a module's own hooks follow its providers'. The
/// singletons of a module loaded with [`AppHandle::load`](crate::AppHandle::load) run theirs
/// during that load.
///
/// An `Err`, a panic or an overrun fails the startup as `StartupError::Connect` holding
/// `ConnectError::Hook` (`LoadError::Connect` for a load), and no later init hook runs. The
/// [`OnModuleDestroy`] hooks of everything that had initialized then run in reverse, so this
/// type's own destroy hook does not run when its init hook failed.
///
/// Implementing the trait is half of it: the type's [`Construct::hooks`] registers the hook.
/// `#[injectable]` and `#[controller]` write that registration for every hook trait the type
/// implements; a hand-written `Construct` calls the matching [`Hooks`] method or
/// [`hooks!`](crate::hooks!). Only a singleton may have one: the trait requires a
/// [`HookCapable`] scope, and an `Auto` type the wiring pass infers per-execution is refused at
/// `wire()` as `WiringError::HooksOnPerExecution`.
///
/// `TIMEOUT` bounds the hook, [`Bound::Default`] taking
/// [`AppBuilder::hook_timeout`](crate::AppBuilder::hook_timeout), 10 s unset, on an app with a
/// `Timer`. A panic in the hook is caught at its poll boundary. Expiry drops the hook's future at
/// its current await; whatever it spawned keeps running.
///
/// ```
/// use ulo::{BoxError, Dep, OnModuleInit, injectable};
///
/// # pub struct Db;
/// # #[injectable] impl Db { fn new() -> Self { Db } }
/// # impl Db { async fn ping(&self) -> Result<(), std::io::Error> { Ok(()) } }
/// #[injectable]
/// pub struct Warmup {
///     db: Dep<Db>,
/// }
///
/// impl OnModuleInit for Warmup {
///     async fn on_module_init(&self) -> Result<(), BoxError> {
///         self.db.ping().await?;
///         Ok(())
///     }
/// }
/// ```
pub trait OnModuleInit: Construct<Scope: HookCapable> {
    /// The hook's bound; see [`Bound`].
    const TIMEOUT: Bound = Bound::Default;
    /// The hook. `Err` fails the startup; its text is redacted with the app's secrets before it
    /// is reported.
    fn on_module_init(&self) -> impl Future<Output = Result<(), BoxError>> + Send;
}

/// Runs during `connect`, after every [`OnModuleInit`] hook of the graph has completed, in the
/// same order: work that needs the whole application initialized, such as starting a background
/// loop over services other modules provide.
///
/// An `Err`, a panic or an overrun fails the startup as `StartupError::Connect` holding
/// `ConnectError::Hook`; every type and module that had initialized, this one included, then
/// runs its [`OnModuleDestroy`] hooks in reverse. `connect` has not returned when this runs, so
/// no transport is bound yet. The singletons of a module loaded with
/// [`AppHandle::load`](crate::AppHandle::load) run theirs during that load, a failure answering
/// `LoadError::Connect`.
///
/// Implementing the trait is half of it: the type's [`Construct::hooks`] registers the hook.
/// `#[injectable]` and `#[controller]` write that registration for every hook trait the type
/// implements; a hand-written `Construct` calls the matching [`Hooks`] method or
/// [`hooks!`](crate::hooks!). Only a singleton may have one: the trait requires a
/// [`HookCapable`] scope, and an `Auto` type the wiring pass infers per-execution is refused at
/// `wire()` as `WiringError::HooksOnPerExecution`.
///
/// `TIMEOUT` bounds the hook, [`Bound::Default`] taking
/// [`AppBuilder::hook_timeout`](crate::AppBuilder::hook_timeout), 10 s unset, on an app with a
/// `Timer`. A panic in the hook is caught at its poll boundary. Expiry drops the hook's future at
/// its current await; whatever it spawned keeps running.
///
/// ```
/// use ulo::{BoxError, OnApplicationBootstrap, injectable};
///
/// pub struct Poller;
///
/// #[injectable]
/// impl Poller {
///     fn new() -> Self {
///         Poller
///     }
/// }
///
/// impl OnApplicationBootstrap for Poller {
///     async fn on_application_bootstrap(&self) -> Result<(), BoxError> {
///         // The whole graph is initialized here; start the background loop.
///         Ok(())
///     }
/// }
/// ```
pub trait OnApplicationBootstrap: Construct<Scope: HookCapable> {
    /// The hook's bound; see [`Bound`].
    const TIMEOUT: Bound = Bound::Default;
    /// The hook. `Err` fails the startup; its text is redacted with the app's secrets before it
    /// is reported.
    fn on_application_bootstrap(&self) -> impl Future<Output = Result<(), BoxError>> + Send;
}

/// Runs at shutdown once the drain has ended, in the reverse of the init order: flush a buffer,
/// close a pool. By then every execution still running has been cancelled, though one a transport
/// or a subtask holds may still be running, and the transports have not yet closed their sockets.
///
/// Also runs when `connect` or a [`load`](crate::AppHandle::load) fails after this type had
/// initialized: its init hook completed, or, with none, it was built and checked. What it records
/// there is in the startup error's `teardown`. A failed `listen()` runs it too, for every type that
/// had initialized, after closing the servers already bound; what it records there is in
/// `StartupError::Bind`'s `teardown` or in `ConfigureErrors::teardown`.
///
/// From the shutdown's first destroy hook on, and a failed `listen()`'s, a singleton lookup through
/// an [`AppHandle`](crate::AppHandle) or a [`ModuleRef`](crate::ModuleRef) answers
/// `LookupError::Closed`; the singletons this type
/// injected stay usable, since every destroy hook of a dependent runs before its dependency's.
/// Returns nothing: a panic or an overrun is recorded in the shutdown's outcome as
/// `ShutdownFailure::Hook`, and the sequence goes on.
///
/// Implementing the trait is half of it: the type's [`Construct::hooks`] registers the hook.
/// `#[injectable]` and `#[controller]` write that registration for every hook trait the type
/// implements; a hand-written `Construct` calls the matching [`Hooks`] method or
/// [`hooks!`](crate::hooks!). Only a singleton may have one: the trait requires a
/// [`HookCapable`] scope, and an `Auto` type the wiring pass infers per-execution is refused at
/// `wire()` as `WiringError::HooksOnPerExecution`.
///
/// `TIMEOUT` bounds the hook, [`Bound::Default`] taking
/// [`AppBuilder::hook_timeout`](crate::AppBuilder::hook_timeout), 10 s unset, on an app with a
/// `Timer`. A panic in the hook is caught at its poll boundary. Expiry drops the hook's future at
/// its current await; whatever it spawned keeps running.
/// At shutdown the hook is also cut by
/// [`AppBuilder::shutdown_timeout`](crate::AppBuilder::shutdown_timeout), and a hook not yet
/// started when it expires is skipped.
/// A shutdown whose `close` or `serve` future is dropped while the hook runs cuts it there, and
/// the `close` or `serve` that resumes the shutdown runs it again from its start.
///
/// ```
/// use ulo::{OnModuleDestroy, injectable};
///
/// pub struct Outbox;
///
/// #[injectable]
/// impl Outbox {
///     fn new() -> Self {
///         Outbox
///     }
/// }
///
/// impl OnModuleDestroy for Outbox {
///     async fn on_module_destroy(&self) {
///         // Flush what is buffered; the drain has ended, so no new call adds to it.
///     }
/// }
/// ```
pub trait OnModuleDestroy: Construct<Scope: HookCapable> {
    /// The hook's bound; see [`Bound`].
    const TIMEOUT: Bound = Bound::Default;
    /// The hook.
    fn on_module_destroy(&self) -> impl Future<Output = ()> + Send;
}

/// Runs first in the shutdown sequence, in the reverse of the init order, while the transports
/// still accept and serve: mark a readiness probe unhealthy so a load balancer stops routing
/// here before the drain begins.
///
/// `signal` is the trigger that won. Returns nothing: a panic or an overrun is recorded in the
/// shutdown's outcome as `ShutdownFailure::Hook`, and the sequence goes on.
///
/// Implementing the trait is half of it: the type's [`Construct::hooks`] registers the hook.
/// `#[injectable]` and `#[controller]` write that registration for every hook trait the type
/// implements; a hand-written `Construct` calls the matching [`Hooks`] method or
/// [`hooks!`](crate::hooks!). Only a singleton may have one: the trait requires a
/// [`HookCapable`] scope, and an `Auto` type the wiring pass infers per-execution is refused at
/// `wire()` as `WiringError::HooksOnPerExecution`.
///
/// `TIMEOUT` bounds the hook, [`Bound::Default`] taking
/// [`AppBuilder::hook_timeout`](crate::AppBuilder::hook_timeout), 10 s unset, on an app with a
/// `Timer`. A panic in the hook is caught at its poll boundary. Expiry drops the hook's future at
/// its current await; whatever it spawned keeps running.
/// The hook is also cut by
/// [`AppBuilder::shutdown_timeout`](crate::AppBuilder::shutdown_timeout), and a hook not yet
/// started when it expires is skipped.
/// A shutdown whose `close` or `serve` future is dropped while the hook runs cuts it there, and
/// the `close` or `serve` that resumes the shutdown runs it again from its start.
///
/// ```
/// use ulo::{BeforeApplicationShutdown, Signal, injectable};
///
/// pub struct Readiness;
///
/// #[injectable]
/// impl Readiness {
///     fn new() -> Self {
///         Readiness
///     }
/// }
///
/// impl BeforeApplicationShutdown for Readiness {
///     async fn before_application_shutdown(&self, _signal: &Signal) {
///         // Report unhealthy so a load balancer stops routing here before the drain.
///     }
/// }
/// ```
pub trait BeforeApplicationShutdown: Construct<Scope: HookCapable> {
    /// The hook's bound; see [`Bound`].
    const TIMEOUT: Bound = Bound::Default;
    /// The hook, handed the shutdown's signal.
    fn before_application_shutdown(&self, signal: &Signal) -> impl Future<Output = ()> + Send;
}

/// Runs last in the shutdown sequence, in the reverse of the init order, after every
/// transport's `close`: the final log line, a deregistration that must follow the last request.
///
/// `signal` is the trigger that won. Returns nothing: a panic or an overrun is recorded in the
/// shutdown's outcome as `ShutdownFailure::Hook`.
///
/// Implementing the trait is half of it: the type's [`Construct::hooks`] registers the hook.
/// `#[injectable]` and `#[controller]` write that registration for every hook trait the type
/// implements; a hand-written `Construct` calls the matching [`Hooks`] method or
/// [`hooks!`](crate::hooks!). Only a singleton may have one: the trait requires a
/// [`HookCapable`] scope, and an `Auto` type the wiring pass infers per-execution is refused at
/// `wire()` as `WiringError::HooksOnPerExecution`.
///
/// `TIMEOUT` bounds the hook, [`Bound::Default`] taking
/// [`AppBuilder::hook_timeout`](crate::AppBuilder::hook_timeout), 10 s unset, on an app with a
/// `Timer`. A panic in the hook is caught at its poll boundary. Expiry drops the hook's future at
/// its current await; whatever it spawned keeps running.
/// The hook is also cut by
/// [`AppBuilder::shutdown_timeout`](crate::AppBuilder::shutdown_timeout), and a hook not yet
/// started when it expires is skipped.
/// A shutdown whose `close` or `serve` future is dropped while the hook runs cuts it there, and
/// the `close` or `serve` that resumes the shutdown runs it again from its start.
///
/// ```
/// use ulo::{OnApplicationShutdown, Signal, injectable};
///
/// pub struct Farewell;
///
/// #[injectable]
/// impl Farewell {
///     fn new() -> Self {
///         Farewell
///     }
/// }
///
/// impl OnApplicationShutdown for Farewell {
///     async fn on_application_shutdown(&self, signal: &Signal) {
///         eprintln!("stopped by {signal}");
///     }
/// }
/// ```
pub trait OnApplicationShutdown: Construct<Scope: HookCapable> {
    /// The hook's bound; see [`Bound`].
    const TIMEOUT: Bound = Bound::Default;
    /// The hook, handed the shutdown's signal.
    fn on_application_shutdown(&self, signal: &Signal) -> impl Future<Output = ()> + Send;
}

/// Which hook a `ConnectError::Hook` or `ShutdownFailure::Hook` names. `Display` writes the trait's
/// name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HookKind {
    /// [`OnModuleInit`], or an `on_init` closure.
    OnModuleInit,
    /// [`OnApplicationBootstrap`], or an `on_bootstrap` closure.
    OnApplicationBootstrap,
    /// [`OnModuleDestroy`], or an `on_destroy` closure.
    OnModuleDestroy,
    /// [`BeforeApplicationShutdown`], or a `before_shutdown` closure.
    BeforeApplicationShutdown,
    /// [`OnApplicationShutdown`], or an `on_shutdown` closure.
    OnApplicationShutdown,
}

impl fmt::Display for HookKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HookKind::OnModuleInit => "OnModuleInit",
            HookKind::OnApplicationBootstrap => "OnApplicationBootstrap",
            HookKind::OnModuleDestroy => "OnModuleDestroy",
            HookKind::BeforeApplicationShutdown => "BeforeApplicationShutdown",
            HookKind::OnApplicationShutdown => "OnApplicationShutdown",
        })
    }
}

/// The hooks a [`Construct`] type registers, filled by [`Construct::hooks`]. Each method compiles
/// only when `T` implements the matching trait; a hand-written `Construct` impl calls the ones it
/// implemented, and [`hooks!`](crate::hooks!) probes all five. A trait implemented and never
/// registered here does not run. Calling a method twice registers the hook twice.
///
/// ```
/// use ulo::scope::Singleton;
/// use ulo::{BoxError, Construct, ConstructError, Dependencies, Hooks, OnModuleInit, Resolver};
///
/// pub struct Cache;
///
/// impl Construct for Cache {
///     type Scope = Singleton;
///
///     fn dependencies(_d: &mut Dependencies) {}
///
///     async fn construct(_r: &Resolver<'_>) -> Result<Self, ConstructError> {
///         Ok(Cache)
///     }
///
///     fn hooks(h: &mut Hooks<Self>) {
///         h.on_module_init();
///     }
/// }
///
/// impl OnModuleInit for Cache {
///     async fn on_module_init(&self) -> Result<(), BoxError> {
///         Ok(())
///     }
/// }
/// ```
pub struct Hooks<T> {
    pub(crate) slots: Vec<TraitHook<T>>,
}

impl<T> Hooks<T> {
    pub(crate) fn new() -> Self {
        Hooks { slots: Vec::new() }
    }

    /// Registers `T`'s [`OnModuleInit`] hook, bounded by its `TIMEOUT`.
    pub fn on_module_init(&mut self)
    where
        T: OnModuleInit,
    {
        self.slots.push(TraitHook {
            kind: HookKind::OnModuleInit,
            bound: <T as OnModuleInit>::TIMEOUT,
            run: TraitHookFn::Startup(Box::new(|t| Box::pin(t.on_module_init()))),
        });
    }

    /// Registers `T`'s [`OnApplicationBootstrap`] hook, bounded by its `TIMEOUT`.
    pub fn on_application_bootstrap(&mut self)
    where
        T: OnApplicationBootstrap,
    {
        self.slots.push(TraitHook {
            kind: HookKind::OnApplicationBootstrap,
            bound: <T as OnApplicationBootstrap>::TIMEOUT,
            run: TraitHookFn::Startup(Box::new(|t| Box::pin(t.on_application_bootstrap()))),
        });
    }

    /// Registers `T`'s [`OnModuleDestroy`] hook, bounded by its `TIMEOUT`.
    pub fn on_module_destroy(&mut self)
    where
        T: OnModuleDestroy,
    {
        self.slots.push(TraitHook {
            kind: HookKind::OnModuleDestroy,
            bound: <T as OnModuleDestroy>::TIMEOUT,
            run: TraitHookFn::Destroy(Box::new(|t| Box::pin(t.on_module_destroy()))),
        });
    }

    /// Registers `T`'s [`BeforeApplicationShutdown`] hook, bounded by its `TIMEOUT`.
    pub fn before_application_shutdown(&mut self)
    where
        T: BeforeApplicationShutdown,
    {
        self.slots.push(TraitHook {
            kind: HookKind::BeforeApplicationShutdown,
            bound: <T as BeforeApplicationShutdown>::TIMEOUT,
            run: TraitHookFn::Signalled(Box::new(|t, s| Box::pin(t.before_application_shutdown(s)))),
        });
    }

    /// Registers `T`'s [`OnApplicationShutdown`] hook, bounded by its `TIMEOUT`.
    pub fn on_application_shutdown(&mut self)
    where
        T: OnApplicationShutdown,
    {
        self.slots.push(TraitHook {
            kind: HookKind::OnApplicationShutdown,
            bound: <T as OnApplicationShutdown>::TIMEOUT,
            run: TraitHookFn::Signalled(Box::new(|t, s| Box::pin(t.on_application_shutdown(s)))),
        });
    }
}

pub(crate) struct TraitHook<T> {
    pub(crate) kind: HookKind,
    pub(crate) bound: Bound,
    pub(crate) run: TraitHookFn<T>,
}

type StartupFn<T> = Box<dyn for<'a> Fn(&'a T) -> BoxFuture<'a, Result<(), BoxError>> + Send + Sync>;
type DestroyFn<T> = Box<dyn for<'a> Fn(&'a T) -> BoxFuture<'a, ()> + Send + Sync>;
type SignalledFn<T> = Box<dyn for<'a> Fn(&'a T, &'a Signal) -> BoxFuture<'a, ()> + Send + Sync>;

pub(crate) enum TraitHookFn<T> {
    Startup(StartupFn<T>),
    Destroy(DestroyFn<T>),
    Signalled(SignalledFn<T>),
}

/// One hook as the lifecycle runner executes it, erased over the instance type: a trait hook
/// from `Construct::hooks`, a closure hook from a binding handle, or a module's own hook.
#[derive(Clone)]
pub(crate) struct HookRecord {
    pub(crate) kind: HookKind,
    pub(crate) bound: Bound,
    /// The `.timeout(..)` or `.unbounded()` call that wrote `bound`; `None` for a trait hook, whose
    /// `TIMEOUT` const has no call, and for a closure hook left at `Default`. A report then names
    /// `location`.
    pub(crate) bound_at: Option<&'static Location<'static>>,
    pub(crate) run: HookFn,
    /// The closure's dependencies, resolved by the wiring pass like any binding's. Empty for a
    /// trait hook.
    pub(crate) dependencies: Dependencies,
    pub(crate) location: &'static Location<'static>,
}

/// Shutdown hooks return `()`, and the erased form answers `Ok(())` for them once they ran. Its
/// `Err` from a destroy, before-shutdown or shutdown hook means the hook never ran: a closure
/// hook's dependency read failed, or the runner handed it no instance or no signal.
pub(crate) type HookFn = Arc<dyn for<'a> Fn(HookCx<'a>) -> BoxFuture<'a, Result<(), BoxError>> + Send + Sync>;

/// Fixes a closure's signature to [`HookFn`]'s higher-ranked one, which a closure only gets from
/// a bound it is passed to.
pub(crate) fn hook_fn<H>(hook: H) -> HookFn
where
    H: for<'a> Fn(HookCx<'a>) -> BoxFuture<'a, Result<(), BoxError>> + Send + Sync + 'static,
{
    Arc::new(hook)
}

pub(crate) struct HookCx<'a> {
    /// Reads with `Purpose::Lifecycle`, in the module the hook belongs to.
    pub(crate) resolver: &'a Resolver<'a>,
    /// The binding's own instance; `None` for a module hook.
    pub(crate) instance: Option<&'a Instance>,
    /// Present for `BeforeApplicationShutdown` and `OnApplicationShutdown`.
    pub(crate) signal: Option<&'a Signal>,
}

/// The trait hooks `T::hooks` registered, erased into records the binding carries.
pub(crate) fn erase_trait_hooks<T: Construct>(location: &'static Location<'static>) -> Vec<HookRecord> {
    let mut hooks = Hooks::<T>::new();
    T::hooks(&mut hooks);
    hooks
        .slots
        .into_iter()
        .map(|hook| HookRecord {
            kind: hook.kind,
            bound: hook.bound,
            bound_at: None,
            run: erase_trait_hook(hook.kind, hook.run),
            dependencies: Dependencies::default(),
            location,
        })
        .collect()
}

fn erase_trait_hook<T: Construct>(kind: HookKind, run: TraitHookFn<T>) -> HookFn {
    let run = Arc::new(run);
    hook_fn(move |cx| {
        let run = Arc::clone(&run);
        let HookCx { instance, signal, .. } = cx;
        let instance = instance.and_then(downcast_instance::<T>);
        Box::pin(async move {
            let Some(instance) = instance else {
                return Err(not_run::<T>(kind, "instance"));
            };
            match &*run {
                TraitHookFn::Startup(hook) => hook(&*instance).await,
                TraitHookFn::Destroy(hook) => {
                    hook(&*instance).await;
                    Ok(())
                }
                TraitHookFn::Signalled(hook) => {
                    let Some(signal) = signal else {
                        return Err(not_run::<T>(kind, "shutdown signal"));
                    };
                    hook(&*instance, signal).await;
                    Ok(())
                }
            }
        })
    })
}

/// The lifecycle runner always passes a trait hook its instance and a shutdown hook its signal;
/// a record run without one reports this rather than panicking.
fn not_run<T>(kind: HookKind, missing: &str) -> BoxError {
    format!("the {kind} hook of `{}` did not run: it was handed no {missing}", short_type_name(type_name::<T>())).into()
}

/// Registers every lifecycle hook trait `Self` implements, for the body of a hand-written
/// [`Construct::hooks`].
///
/// The argument is the `&mut Hooks<Self>` that method receives. Each of the five hooks registers
/// when the concrete type implements its trait and is a no-op otherwise, decided by autoref
/// probing at compile time, so a hook trait implemented later needs no edit here.
/// `#[injectable]` and `#[controller]` emit the same probes.
///
/// ```
/// # struct Cache;
/// # impl Cache {
/// fn hooks(h: &mut ulo::Hooks<Self>) { ulo::hooks!(h); }
/// # }
/// ```
#[macro_export]
macro_rules! hooks {
    ($h:expr) => {{
        #[allow(unused_imports)]
        use $crate::__private::hooks::{
            NoBootstrap as _, NoBeforeShutdown as _, NoDestroy as _, NoInit as _, NoShutdown as _,
            RegisterBootstrap as _, RegisterBeforeShutdown as _, RegisterDestroy as _,
            RegisterInit as _, RegisterShutdown as _,
        };
        let h = $h;
        (&$crate::__private::hooks::Probe::of(&*h)).__ulo_register_init(&mut *h);
        (&$crate::__private::hooks::Probe::of(&*h)).__ulo_register_bootstrap(&mut *h);
        (&$crate::__private::hooks::Probe::of(&*h)).__ulo_register_destroy(&mut *h);
        (&$crate::__private::hooks::Probe::of(&*h)).__ulo_register_before_shutdown(&mut *h);
        (&$crate::__private::hooks::Probe::of(&*h)).__ulo_register_shutdown(&mut *h);
    }};
}
