//! The binding handle: one type whose state parameters name the item written last, whether its
//! bound is written, and the state of the binding item itself.
//!
//! `Handle<'m, T, K, C>`:
//! - `K` is the item written last: the binding ([`Binding`] or [`Contribution`]), a readiness
//!   check ([`ReadyItem`]) or a closure hook ([`HookItem`]), each with its bound state.
//! - `C` is the binding item's state, carried across the other items so `also_as` and
//!   `qualified` return to the binding as it was left, and so the construction's bound is written
//!   once wherever the handle is on the binding. `C` also carries the scope, which decides
//!   whether hooks and a readiness check exist at all.
//!
//! `.timeout(..)` and `.unbounded()` write the bound of the item `K` names and move it to a state
//! that has neither, so a second bound on one item is E0599 at the second call. `.retries` and
//! `.backoff` exist on the readiness item in every state and are last-write-wins.
//!
//! Every state type is uninhabited: it exists only as a type parameter, and no value of it is
//! built.

use std::convert::Infallible;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;
use std::time::Duration;

use crate::binding::factory::{
    Factory, ShutdownFactory, erase_check, erase_destroy_hook, erase_init_hook, erase_signalled_hook,
};
use crate::binding::{AlsoAs, BindingRecord, Qualifier, ReadyRecord, coercion};
use crate::dependency::Dependencies;
use crate::hooks::{HookFn, HookKind, HookRecord};
use crate::key::Key;
use crate::scope::HookCapable;
use crate::timer::{BoxError, Bound};

/// The bound state of an item whose bound is not written yet: [`Handle::timeout`] and
/// [`Handle::unbounded`] exist on it.
pub enum Open {}

/// The bound state of an item whose bound is written: neither [`Handle::timeout`] nor
/// [`Handle::unbounded`] exists on it, so a second bound fails to compile.
pub enum Set {}

/// A [`Handle`] state: the single binding is the item written last. `S` is its scope
/// ([`Singleton`](crate::scope::Singleton), [`Auto`](crate::scope::Auto), ...), `B` its
/// construction bound, [`Open`] or [`Set`].
pub struct Binding<S, B>(Infallible, PhantomData<(S, B)>);

/// A [`Handle`] state: a collection contribution is the item written last, with scope `S` and
/// construction bound `B`. A contribution has no `also_as` or `qualified`: it is reached through
/// its collection, never under a key of its own.
pub struct Contribution<S, B>(Infallible, PhantomData<(S, B)>);

/// A [`Handle`] state: a readiness check is the item written last. `W` is the bound of the whole
/// check, retries and backoff included, `A` the bound of one attempt, each [`Open`] or [`Set`].
pub struct ReadyItem<W, A>(Infallible, PhantomData<(W, A)>);

/// A [`Handle`] state: a closure hook is the item written last, with its bound `B`.
pub struct HookItem<B>(Infallible, PhantomData<B>);

mod sealed {
    use std::panic::Location;

    use crate::binding::BindingRecord;
    use crate::timer::Bound;

    /// Which field of the record a state's bound methods write, and the call that wrote it, which
    /// a wiring report on the bound names. The item a state names is in the record whenever the
    /// handle is in that state: the readiness item only follows `.ready(..)`, and the hook item
    /// only follows the push of its hook.
    ///
    /// Sealed: its methods cannot be named outside the crate, so the crate-private record they
    /// write is not reachable through them.
    #[allow(private_interfaces)]
    pub trait State {
        fn write(record: &mut BindingRecord, bound: Bound, at: &'static Location<'static>);

        fn write_unbounded(record: &mut BindingRecord, at: &'static Location<'static>) {
            Self::write(record, Bound::Unbounded, at);
        }
    }
}

#[allow(private_interfaces)]
impl<S, B> sealed::State for Binding<S, B> {
    fn write(record: &mut BindingRecord, bound: Bound, at: &'static Location<'static>) {
        record.construct_bound = bound;
        record.construct_bound_at = Some(at);
    }
}

#[allow(private_interfaces)]
impl<S, B> sealed::State for Contribution<S, B> {
    fn write(record: &mut BindingRecord, bound: Bound, at: &'static Location<'static>) {
        record.construct_bound = bound;
        record.construct_bound_at = Some(at);
    }
}

#[allow(private_interfaces)]
impl<W, A> sealed::State for ReadyItem<W, A> {
    /// The whole-check bound. Writing it opts the attempt out of its `construct_timeout`
    /// default, so an attempt bound not yet written becomes `Unbounded`; a later
    /// `.attempt_timeout(..)` still writes it.
    fn write(record: &mut BindingRecord, bound: Bound, at: &'static Location<'static>) {
        if let Some(ready) = record.ready.as_mut() {
            ready.whole = bound;
            ready.whole_at = Some(at);
            if ready.attempt == Bound::Default {
                ready.attempt = Bound::Unbounded;
            }
        }
    }

    /// `.unbounded()` on a readiness check stands in for both bounds.
    fn write_unbounded(record: &mut BindingRecord, at: &'static Location<'static>) {
        if let Some(ready) = record.ready.as_mut() {
            ready.whole = Bound::Unbounded;
            ready.attempt = Bound::Unbounded;
            ready.whole_at = Some(at);
            ready.attempt_at = Some(at);
        }
    }
}

#[allow(private_interfaces)]
impl<B> sealed::State for HookItem<B> {
    fn write(record: &mut BindingRecord, bound: Bound, at: &'static Location<'static>) {
        if let Some(hook) = record.hooks.last_mut() {
            hook.bound = bound;
            hook.bound_at = Some(at);
        }
    }
}

/// The [`Handle`] states [`Handle::timeout`] exists in: an item whose bound is [`Open`]. On a
/// readiness check it is the whole-check bound that must be open. Sealed; implemented by the
/// state types only.
pub trait Timeout<C>: sealed::State {
    /// The item's state once its bound is written.
    type Next;
    /// The binding item's state afterwards: `Set` when the item is the binding itself, `C`
    /// unchanged otherwise.
    type Construction;
}

impl<S> Timeout<Binding<S, Open>> for Binding<S, Open> {
    type Next = Binding<S, Set>;
    type Construction = Binding<S, Set>;
}

impl<S> Timeout<Contribution<S, Open>> for Contribution<S, Open> {
    type Next = Contribution<S, Set>;
    type Construction = Contribution<S, Set>;
}

impl<C> Timeout<C> for HookItem<Open> {
    type Next = HookItem<Set>;
    type Construction = C;
}

impl<A, C> Timeout<C> for ReadyItem<Open, A> {
    type Next = ReadyItem<Set, A>;
    type Construction = C;
}

/// The [`Handle`] states [`Handle::unbounded`] exists in: an item whose bound is [`Open`]. On a
/// readiness check it exists only while both of its bounds are open, and it closes both. Sealed;
/// implemented by the state types only.
pub trait Unbounded<C>: sealed::State {
    /// The item's state once its bound is written.
    type Next;
    /// The binding item's state afterwards: `Set` when the item is the binding itself, `C`
    /// unchanged otherwise.
    type Construction;
}

impl<S> Unbounded<Binding<S, Open>> for Binding<S, Open> {
    type Next = Binding<S, Set>;
    type Construction = Binding<S, Set>;
}

impl<S> Unbounded<Contribution<S, Open>> for Contribution<S, Open> {
    type Next = Contribution<S, Set>;
    type Construction = Contribution<S, Set>;
}

impl<C> Unbounded<C> for HookItem<Open> {
    type Next = HookItem<Set>;
    type Construction = C;
}

impl<C> Unbounded<C> for ReadyItem<Open, Open> {
    type Next = ReadyItem<Set, Set>;
    type Construction = C;
}

/// The [`Handle`] states [`Handle::attempt_timeout`] exists in: a readiness check whose
/// one-attempt bound is [`Open`]. Sealed; implemented by the state types only.
pub trait AttemptTimeout: sealed::State {
    /// The readiness item's state once its attempt bound is written.
    type Next;
}

impl<W> AttemptTimeout for ReadyItem<W, Open> {
    type Next = ReadyItem<W, Set>;
}

/// The binding states in which [`Handle::also_as`] and [`Handle::qualified`] exist: a single
/// binding, never a contribution. Sealed; implemented by [`Binding`] only.
pub trait SingleBinding: sealed::State {}

impl<S, B> SingleBinding for Binding<S, B> {}

/// The binding states whose handle carries closure hooks and a readiness check: a
/// [`Singleton`](crate::scope::Singleton) or an [`Auto`](crate::scope::Auto) binding, a
/// contribution registered through [`Contribute::with`](crate::Contribute::with) included. An
/// execution-scoped or transient handle has no `ready` or `on_*` method, which fails to compile.
/// Hooks or a check on an `Auto` binding that the wiring pass infers per-execution, an enhancer
/// that reads execution data, are refused at `wire()` as
/// [`WiringError::HooksOnPerExecution`](crate::WiringError::HooksOnPerExecution). Sealed.
#[diagnostic::on_unimplemented(
    message = "closure hooks and readiness checks exist on singleton and `Auto` handles only",
    label = "this binding is execution-scoped or transient",
    note = "register the factory with `singleton(..)`, or move the hook to a singleton"
)]
pub trait HookHost: sealed::State {}

impl<S: HookCapable, B> HookHost for Binding<S, B> {}
impl<S: HookCapable, B> HookHost for Contribution<S, B> {}

type HandleMarker<T, K, C> = PhantomData<fn() -> (PhantomData<T>, K, C)>;

/// The handle on the binding a [`ModuleDef`](crate::ModuleDef) method or a
/// [`Contribute`](crate::Contribute) builder registered, returned by that call, through which its
/// second keys, qualifier, construction bound, readiness check and closure hooks are written.
///
/// Every method consumes the handle and returns it in its next state, so the calls chain. A
/// handle dropped without further calls leaves the binding as registered. Which methods exist
/// depends on the state parameters, all from the [`handle`](crate::handle) module:
///
/// - `T` is the type the binding builds.
/// - `K` is the item the last call wrote: the binding ([`Binding`] or [`Contribution`]), a
///   readiness check ([`ReadyItem`]) or a closure hook ([`HookItem`]). `.timeout(..)` and
///   `.unbounded()` bound that item.
/// - `C` is the binding's own state, carrying its scope and whether its construction bound is
///   written. `also_as` and `qualified` exist on a single binding only; `ready` and the `on_*`
///   hooks on a singleton or `Auto` binding only ([`HookHost`]).
///
/// A bound written twice on one item fails to compile at the second call, and a readiness check
/// or hook on an execution-scoped or transient binding fails at its own call. Everything else is
/// checked at `wire()`: a `.timeout(..)` with no [`Timer`](crate::Timer) configured, a zero
/// duration, and a second `.ready(..)` on one binding each produce a
/// [`WiringError`](crate::WiringError) naming the call.
///
/// ```
/// use std::time::Duration;
/// use ulo::{App, Dep, Module, ModuleDef, ModuleIdentity};
/// use ulo_runtime_tokio::Tokio;
///
/// trait Cache: Send + Sync {
///     fn get(&self, key: &str) -> Option<String>;
/// }
///
/// struct MemoryCache;
///
/// impl MemoryCache {
///     async fn ping(&self) -> Result<(), std::io::Error> {
///         Ok(())
///     }
/// }
///
/// impl Cache for MemoryCache {
///     fn get(&self, _: &str) -> Option<String> {
///         None
///     }
/// }
///
/// struct CacheModule;
///
/// impl Module for CacheModule {
///     fn identity(&self) -> ModuleIdentity {
///         ModuleIdentity::of_type::<Self>()
///     }
///
///     fn register(&self, m: &mut ModuleDef<'_>) {
///         m.singleton(|| async { MemoryCache })
///             .timeout(Duration::from_secs(5))
///             .also_as::<dyn Cache>(|cache| cache)
///             .ready(|cache: Dep<MemoryCache>| async move { cache.ping().await })
///             .retries(3)
///             .backoff(Duration::from_millis(200))
///             .on_destroy(|| async { println!("cache closed") });
///         m.export::<dyn Cache>();
///     }
/// }
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let app = App::builder(CacheModule).runtime(Tokio::current()).wire()?.connect().await?;
/// assert_eq!(app.get::<dyn Cache>().await?.get("user:1"), None);
/// # Ok(())
/// # }
/// ```
pub struct Handle<'m, T: ?Sized, K, C = K> {
    record: &'m mut BindingRecord,
    _s: HandleMarker<T, K, C>,
}

impl<'m, T: ?Sized, K, C> Handle<'m, T, K, C> {
    pub(crate) fn new(record: &'m mut BindingRecord) -> Self {
        Handle { record, _s: PhantomData }
    }

    fn to<K2, C2>(self) -> Handle<'m, T, K2, C2> {
        Handle { record: self.record, _s: PhantomData }
    }

    fn push_hook<K2>(
        self,
        kind: HookKind,
        run: HookFn,
        dependencies: Dependencies,
        location: &'static Location<'static>,
    ) -> Handle<'m, T, K2, C> {
        self.record.hooks.push(HookRecord { kind, bound: Bound::Default, bound_at: None, run, dependencies, location });
        self.to()
    }
}

impl<'m, T: ?Sized + Send + Sync + 'static, K, C: SingleBinding> Handle<'m, T, K, C> {
    /// Adds the key `U` for the same object: `.also_as::<dyn Cache>(|a| a)`. A read of `Dep<U>`
    /// gets the instance `T`'s key gets, built once in the binding's scope.
    ///
    /// The closure is where `Arc<T>` unsizes to `Arc<U>`; a `T` that does not implement the trait
    /// fails to compile there. Each call adds one key, and the qualifier [`qualified`](Self::qualified)
    /// writes applies to every key. A second key collides with other bindings as the first does:
    /// two bindings in one module answering to one key are
    /// [`WiringError::DuplicateBinding`](crate::WiringError::DuplicateBinding).
    ///
    /// The key leaves the module only through an export naming it, `m.export::<dyn Cache>()`.
    #[track_caller]
    pub fn also_as<U: ?Sized + Send + Sync + 'static>(
        self,
        coerce: impl Fn(Arc<T>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, T, C, C> {
        let location = Location::caller();
        self.record.also.push(AlsoAs { key: Key::of::<U, ()>(), coerce: coercion::<T, U, _>(coerce), location });
        self.to()
    }

    /// Qualifies every key of the binding, its `also_as` keys included, with `Q`: the binding is
    /// read as `Dep<T, Q>` and exported with
    /// [`export_qualified::<T, Q>`](crate::ModuleDef::export_qualified). A second call replaces the
    /// first qualifier.
    pub fn qualified<Q: 'static>(self) -> Handle<'m, T, C, C> {
        self.record.qualifier = Qualifier::of::<Q>();
        self.to()
    }
}

impl<'m, T: ?Sized, K, C: HookHost> Handle<'m, T, K, C> {
    /// Adds a readiness check: a closure whose parameters are injection points, returning a
    /// future of `Result<(), E>`. `connect` runs it right after the binding is built and before
    /// anything that reads the binding is built, and an `Err` or a timeout on the last attempt
    /// fails `connect` naming the binding.
    ///
    /// The check may read the binding it checks, `|pool: Dep<PgPool>| async move { .. }`, and any
    /// other binding the module sees. It runs outside any execution: a check reading execution
    /// data is refused at `wire()` as
    /// [`WiringError::ClosureNeedsExecution`](crate::WiringError::ClosureNeedsExecution).
    ///
    /// One attempt by default, with no wait. A panic, or an error that is or wraps a
    /// [`Permanent`](crate::Permanent), ends the check whatever attempts are left.
    /// [`retries`](Self::retries) adds attempts after the
    /// first, [`backoff`](Self::backoff) waits between them, [`timeout`](Self::timeout) bounds the
    /// whole check and [`attempt_timeout`](Self::attempt_timeout) one attempt. A check that writes
    /// no bound takes the builder's `construct_timeout`, thirty seconds unset, as its attempt bound
    /// when the app has a [`Timer`](crate::Timer), and runs unbounded without one. Writing either bound, or
    /// `.unbounded()`, drops that default.
    ///
    /// One check per binding: a second `.ready(..)` replaces the first and `wire()` refuses the
    /// binding as [`WiringError::DuplicateReadiness`](crate::WiringError::DuplicateReadiness).
    #[track_caller]
    pub fn ready<Args, F, E>(self, check: F) -> Handle<'m, T, ReadyItem<Open, Open>, C>
    where
        F: Factory<Args, Output = Result<(), E>>,
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let mut dependencies = Dependencies::default();
        <F as Factory<Args>>::dependencies(&mut dependencies);
        let ready = ReadyRecord {
            check: erase_check::<Args, F, E>(check),
            dependencies,
            retries: 0,
            backoff: Duration::ZERO,
            backoff_location: None,
            whole: Bound::Default,
            whole_at: None,
            attempt: Bound::Default,
            attempt_at: None,
            location,
        };
        if let Some(replaced) = self.record.ready.replace(ready) {
            self.record.replaced_ready.push(replaced.location);
        }
        self.to()
    }

    /// Adds an init hook: a closure whose parameters are injection points, returning a future of
    /// `Result<(), E>`. `connect` runs it once every singleton is built and checked, in the order
    /// the singletons were built, after the binding's trait hooks. An `Err`, a failed read of a
    /// parameter, or a timeout fails `connect` as
    /// [`ConnectError::Hook`](crate::ConnectError::Hook).
    ///
    /// The hook is bounded by the builder's `hook_timeout`, ten seconds unset, when the app has a
    /// [`Timer`](crate::Timer), or by its own [`timeout`](Self::timeout) written next. It runs
    /// outside any execution; one reading execution data is refused at `wire()`.
    #[track_caller]
    pub fn on_init<Args, F, E>(self, hook: F) -> Handle<'m, T, HookItem<Open>, C>
    where
        F: Factory<Args, Output = Result<(), E>>,
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let mut dependencies = Dependencies::default();
        <F as Factory<Args>>::dependencies(&mut dependencies);
        self.push_hook(HookKind::OnModuleInit, erase_init_hook::<Args, F, E>(hook), dependencies, location)
    }

    /// Adds a bootstrap hook: a closure whose parameters are injection points, returning a future
    /// of `Result<(), E>`. `connect` runs it after every init hook has run, in the order the
    /// singletons were built, as it runs a type's
    /// [`OnApplicationBootstrap`](crate::OnApplicationBootstrap). An `Err`, a failed read of a
    /// parameter, or a timeout fails `connect` as
    /// [`ConnectError::Hook`](crate::ConnectError::Hook) naming
    /// [`HookKind::OnApplicationBootstrap`], and every binding that initialized is destroyed.
    ///
    /// Bounded as [`on_init`](Self::on_init) is.
    #[track_caller]
    pub fn on_bootstrap<Args, F, E>(self, hook: F) -> Handle<'m, T, HookItem<Open>, C>
    where
        F: Factory<Args, Output = Result<(), E>>,
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let mut dependencies = Dependencies::default();
        <F as Factory<Args>>::dependencies(&mut dependencies);
        self.push_hook(HookKind::OnApplicationBootstrap, erase_init_hook::<Args, F, E>(hook), dependencies, location)
    }

    /// Adds a destroy hook, a closure of injection points returning a future of `()`. It runs at
    /// shutdown after in-flight executions have drained, in the reverse of the order the
    /// singletons were built, and on a `connect` that fails once the binding has initialized.
    ///
    /// Bounded as [`on_init`](Self::on_init) is. A failed read of a parameter, a panic or a timeout
    /// is recorded in the shutdown's outcome, and the remaining hooks still run.
    #[track_caller]
    pub fn on_destroy<Args, F>(self, hook: F) -> Handle<'m, T, HookItem<Open>, C>
    where
        F: Factory<Args, Output = ()>,
    {
        let location = Location::caller();
        let mut dependencies = Dependencies::default();
        <F as Factory<Args>>::dependencies(&mut dependencies);
        self.push_hook(HookKind::OnModuleDestroy, erase_destroy_hook::<Args, F>(hook), dependencies, location)
    }

    /// Adds a hook run at the start of shutdown, while the app still serves and before the
    /// transports stop accepting. The closure takes the shutdown's [`Signal`](crate::Signal) first,
    /// then injection points, and returns a future of `()`:
    /// `|signal: Signal, pool: Dep<PgPool>| async move { .. }`. These hooks run in the reverse of
    /// the order the singletons were built.
    ///
    /// Bounded as [`on_init`](Self::on_init) is, a failure recorded as
    /// [`on_destroy`](Self::on_destroy)'s is.
    #[track_caller]
    pub fn before_shutdown<Args, F>(self, hook: F) -> Handle<'m, T, HookItem<Open>, C>
    where
        F: ShutdownFactory<Args>,
    {
        let location = Location::caller();
        let mut dependencies = Dependencies::default();
        <F as ShutdownFactory<Args>>::dependencies(&mut dependencies);
        self.push_hook(HookKind::BeforeApplicationShutdown, erase_signalled_hook::<Args, F>(hook), dependencies, location)
    }

    /// Adds a hook run last in the shutdown sequence, after the transports have closed their
    /// sockets and the destroy hooks have run. The closure takes the shutdown's
    /// [`Signal`](crate::Signal) first, then injection points, as
    /// [`before_shutdown`](Self::before_shutdown)'s does.
    ///
    /// Bounded as [`on_init`](Self::on_init) is, a failure recorded as
    /// [`on_destroy`](Self::on_destroy)'s is.
    #[track_caller]
    pub fn on_shutdown<Args, F>(self, hook: F) -> Handle<'m, T, HookItem<Open>, C>
    where
        F: ShutdownFactory<Args>,
    {
        let location = Location::caller();
        let mut dependencies = Dependencies::default();
        <F as ShutdownFactory<Args>>::dependencies(&mut dependencies);
        self.push_hook(HookKind::OnApplicationShutdown, erase_signalled_hook::<Args, F>(hook), dependencies, location)
    }
}

impl<'m, T: ?Sized, K: Timeout<C>, C> Handle<'m, T, K, C> {
    /// Bounds the item written last: the construction directly after the binding is registered,
    /// the whole check after `.ready(..)`, the hook after an `on_*`. Exists once per item.
    ///
    /// The bound needs a [`Timer`](crate::Timer): on an app with none, `wire()` refuses it as
    /// [`WiringError::BoundWithoutTimer`](crate::WiringError::BoundWithoutTimer) naming this call.
    /// A zero duration is refused as [`WiringError::ZeroBound`](crate::WiringError::ZeroBound);
    /// write [`unbounded`](Self::unbounded) for no bound. An item that overruns is reported with
    /// `FailureReason::TimedOut`.
    #[track_caller]
    pub fn timeout(self, d: Duration) -> Handle<'m, T, K::Next, K::Construction> {
        <K as sealed::State>::write(&mut *self.record, Bound::After(d), Location::caller());
        self.to()
    }
}

impl<'m, T: ?Sized, K: Unbounded<C>, C> Handle<'m, T, K, C> {
    /// Removes the bound on the item written last, including the builder's default, and needs no
    /// [`Timer`](crate::Timer). A shutdown-side hook left unbounded is still cut off by the
    /// builder's `shutdown_timeout` when one is set. On a readiness check it exists only while
    /// neither bound is written, and it removes both.
    #[track_caller]
    pub fn unbounded(self) -> Handle<'m, T, K::Next, K::Construction> {
        <K as sealed::State>::write_unbounded(&mut *self.record, Location::caller());
        self.to()
    }
}

impl<'m, T: ?Sized, K: AttemptTimeout, C> Handle<'m, T, K, C> {
    /// Bounds one attempt of the readiness check; an attempt that times out with retries left
    /// is retried like one that returned `Err`. Needs a [`Timer`](crate::Timer) and refuses zero,
    /// as [`timeout`](Self::timeout) does.
    #[track_caller]
    pub fn attempt_timeout(self, d: Duration) -> Handle<'m, T, K::Next, C> {
        let location = Location::caller();
        if let Some(ready) = self.record.ready.as_mut() {
            ready.attempt = Bound::After(d);
            ready.attempt_at = Some(location);
        }
        self.to()
    }
}

impl<'m, T: ?Sized, W, A, C> Handle<'m, T, ReadyItem<W, A>, C> {
    /// The number of attempts after the first: `.retries(5)` allows six. Zero unless written; the
    /// last call wins. An attempt is retried after an `Err` or its own timeout, and not after a
    /// panic or a [`Permanent`](crate::Permanent) error.
    pub fn retries(self, n: u32) -> Self {
        if let Some(ready) = self.record.ready.as_mut() {
            ready.retries = n;
        }
        self
    }

    /// The wait between one attempt's end and the next, timed by the [`Timer`](crate::Timer).
    /// Zero unless written; the last call wins. A nonzero wait on an app with no `Timer` is
    /// refused at `wire()` as
    /// [`WiringError::BackoffWithoutTimer`](crate::WiringError::BackoffWithoutTimer).
    #[track_caller]
    pub fn backoff(self, d: Duration) -> Self {
        let location = Location::caller();
        if let Some(ready) = self.record.ready.as_mut() {
            ready.backoff = d;
            ready.backoff_location = Some(location);
        }
        self
    }
}
