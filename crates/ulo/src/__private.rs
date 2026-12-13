//! Support for the code `ulo-macros` generates and for the workspace's integration crates. Not
//! part of the public API: names and shapes here change with the macros and those crates.

pub use std::sync::Arc;

pub use ulo_macros::{__enhancer_specs, __handler};

use std::marker::PhantomData;

use crate::construct::ConstructError;
use crate::dependency::{Dependencies, DependencyLabel, FromContainer};
use crate::scope::{AllowedIn, Scope};
use crate::timer::BoxError;
use crate::transport::Transport;
use crate::transport::metadata::TransportMetadata;

/// One injection point of type `S` in a construct of scope `Sc`, as the code `#[injectable]`
/// generates declares it. The generated `dependencies` calls `__ulo_field` or `__ulo_param` on
/// `(&Site::<S, Sc>::new())` with [`Declare`] and [`Declined`] in scope, which method resolution
/// settles on whether `S: FromContainer`.
///
/// Every probe method in this module, and in each transport crate's `__private`, carries the
/// `__ulo_` prefix. The probe call is method syntax in the user's module, where a user trait in
/// scope with a method of the same name, implemented for every type, is a candidate at the same
/// autoref step as the probe's arm: the call is then ambiguous (E0034), or, where the arm's bounds
/// do not hold, resolves to the user's method.
///
/// A type that is not `FromContainer` takes the `Declined` arm and declares nothing. The refusal
/// for it is the read in `construct`, which names `FromContainer` itself; declaring a second time
/// would report the same missing impl once per function, and the scope check below would add an
/// error about a scope the field's type never reached. The read is bounded in the same impl as
/// the declaration, so a type that takes the `Declined` arm does not compile and never runs.
pub struct Site<S, Sc>(PhantomData<fn() -> (S, Sc)>);

impl<S, Sc> Site<S, Sc> {
    /// The probe the generated `dependencies` builds for one injection point.
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Site(PhantomData)
    }
}

/// The arm for a `FromContainer` type. Its scope bound is on the method, so it is checked, and
/// reported at the field, only for a type that got this far: an `Ext` in an explicit singleton.
pub trait Declare<S, Sc: Scope> {
    fn __ulo_field(&self, d: &mut Dependencies, name: &'static str)
    where
        S: AllowedIn<Sc>;

    fn __ulo_param(&self, d: &mut Dependencies, name: &'static str)
    where
        S: AllowedIn<Sc>;
}

impl<S: FromContainer, Sc: Scope> Declare<S, Sc> for Site<S, Sc> {
    fn __ulo_field(&self, d: &mut Dependencies, name: &'static str)
    where
        S: AllowedIn<Sc>,
    {
        d.field::<S>(name);
    }

    fn __ulo_param(&self, d: &mut Dependencies, name: &'static str)
    where
        S: AllowedIn<Sc>,
    {
        d.param::<S>(name);
    }
}

/// The arm for a type that is not `FromContainer`; reached through one more autoref than
/// [`Declare`], so it applies only when that one does not.
pub trait Declined<S, Sc> {
    fn __ulo_field(&self, _d: &mut Dependencies, _name: &'static str) {}

    fn __ulo_param(&self, _d: &mut Dependencies, _name: &'static str) {}
}

impl<S, Sc> Declined<S, Sc> for &Site<S, Sc> {}

/// [`Dependencies::handler_param`] for a handler parameter written as a destructuring pattern,
/// which has no identifier: everything `declare` adds is labelled by `index`, the parameter's
/// position among those after the receiver, from 0, which a wiring report prints from 1 as
/// `param #n`. A transport's handler attribute calls the public method for a named parameter and
/// this for a pattern; a hand-written mount always has a name to give.
pub fn handler_param_at(d: &mut Dependencies, index: usize, declare: impl FnOnce(&mut Dependencies)) {
    d.relabel(DependencyLabel::Position(index), declare);
}

/// The settings `#[module(identity = type)]` writes for a struct with fields: none recorded, and
/// the module marked as one whose fields are not its identity, so a second registration of its
/// type is refused as `WiringError::RegisteredTwice`.
pub fn unshared_settings() -> crate::ModuleSettings {
    crate::ModuleSettings::new().mark_unshared()
}

/// Whether `key` is one of `keys`, byte for byte: the assertion `#[handlers]` emits, through
/// `ulo-handler-codegen`, for each controller-level transport-scoped enhancer key against the
/// `__ULO_KEY_<name>` constants its handlers' transport attributes emit, so a key naming no
/// transport of the impl's handlers (`htpp = ..`) fails to compile. A loop over bytes, since a
/// trait method such as `PartialEq::eq` is not callable in a `const fn` on stable.
pub const fn key_in(key: &str, keys: &[&str]) -> bool {
    let mut i = 0;
    while i < keys.len() {
        if bytes_eq(key.as_bytes(), keys[i].as_bytes()) {
            return true;
        }
        i += 1;
    }
    false
}

const fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// The impl-level `value` entries of one `#[handlers]` impl, each built once by the generated
/// `Handlers::mount` into an `Arc` and handed to every handler's mount function, which
/// `ulo-handler-codegen` writes. `T` is a tuple `(Arc<V0>, Arc<V1>, ..)`, one element per `value` entry in the
/// order written across the impl's three enhancer attributes, entries scoped to other transports
/// included; `()` when the impl has none.
///
/// A handler's mount function takes `&Shared<(Arc<V0>, ..)>` with one type parameter per entry,
/// bounding by its transport's role only the entries that apply to it, and registers each with
/// `EnhancerSpec::{guard,interceptor,error_handler}_arc(Arc::clone(&shared.0.N))`.
pub struct Shared<T>(pub T);

/// The `#[meta]` transport probe every transport's handler attribute emits, through
/// `ulo-handler-codegen`, once per metadata value, at either tier, spanned at the value and under
/// its gates:
///
/// ```text
/// let (): () = (&&&::ulo::__private::MetaProbe::<::ulo_http::Http, _>::new(&value)).__ulo_check();
/// ```
///
/// with `MetaSame`, `MetaOther` and `MetaAny` imported anonymously. Three arms, each one reference
/// deeper than the priority reads, since method lookup tries the impl on `&&MetaProbe` first,
/// then `&MetaProbe`, then the bare type, and the first whose impl where-clauses hold wins:
///
/// - a value whose [`TransportMetadata::Transport`](crate::TransportMetadata) is `T`, on
///   `&&MetaProbe`, answers `()`;
/// - a value naming another transport `U`, on `&MetaProbe`, answers [`MetaMismatch<T, U>`], which
///   the `let (): ()` refuses with E0308 at the value, both transports in the message;
/// - a value implementing no `TransportMetadata`, on `MetaProbe`, answers `()`.
///
/// The handler's transport is a parameter of the probe type rather than of the method, since
/// lookup checks an impl's where-clauses and never a method's.
pub struct MetaProbe<T, V: ?Sized> {
    _t: PhantomData<fn() -> T>,
    _v: PhantomData<fn() -> *const V>,
}

impl<T, V: ?Sized> MetaProbe<T, V> {
    /// The probe for `value`, whose type the arms read.
    pub fn new(_value: &V) -> Self {
        MetaProbe { _t: PhantomData, _v: PhantomData }
    }
}

/// What the probe answers for a metadata value of transport `U` written on a handler of
/// transport `T`. It is never built: the `let (): ()` the probe sits in refuses the type, and the
/// type's name is the diagnostic, `expected (), found MetaMismatch<Http, Rpc>`.
pub struct MetaMismatch<T, U> {
    _t: PhantomData<fn() -> (T, U)>,
}

/// The first arm: the value's transport is the handler's.
pub trait MetaSame {
    fn __ulo_check(&self);
}

impl<T: Transport, V: TransportMetadata<Transport = T>> MetaSame for &&MetaProbe<T, V> {
    fn __ulo_check(&self) {}
}

/// The second arm: the value names another transport.
pub trait MetaOther<T, U> {
    fn __ulo_check(&self) -> MetaMismatch<T, U>;
}

impl<T: Transport, V: TransportMetadata> MetaOther<T, V::Transport> for &MetaProbe<T, V> {
    fn __ulo_check(&self) -> MetaMismatch<T, V::Transport> {
        MetaMismatch { _t: PhantomData }
    }
}

/// The third arm: the value names no transport and is valid on every one.
pub trait MetaAny {
    fn __ulo_check(&self);
}

impl<T, V: ?Sized> MetaAny for MetaProbe<T, V> {
    fn __ulo_check(&self) {}
}

/// What a constructor returns, `Self` or `Result<Self, E>`, decided by type rather than by the
/// spelling of the return type, so an alias for a `Result` is read as one. Called by the
/// `Construct` impl `#[injectable]` and `#[controller]` write for an impl block's constructor.
#[diagnostic::on_unimplemented(
    message = "a constructor returns `{T}` or `Result<{T}, E>`, not `{Self}`",
    label = "returned by this constructor",
    note = "the error type `E` must convert into `BoxError`, as any `std::error::Error + Send + Sync` does"
)]
pub trait IntoConstructed<T> {
    fn into_constructed(self) -> Result<T, ConstructError>;
}

impl<T> IntoConstructed<T> for T {
    fn into_constructed(self) -> Result<T, ConstructError> {
        Ok(self)
    }
}

impl<T, E: Into<BoxError>> IntoConstructed<T> for Result<T, E> {
    fn into_constructed(self) -> Result<T, ConstructError> {
        self.map_err(ConstructError::failed)
    }
}

/// The autoref probes behind `hooks!` and `#[injectable]`'s generated `Construct::hooks`:
/// `(&Probe::of(h)).__ulo_register_init(h)` reaches `RegisterInit` when the concrete type
/// implements `OnModuleInit` and falls back, one autoref further, to the no-op `NoInit` otherwise.
pub mod hooks {
    use std::marker::PhantomData;

    use crate::hooks::{
        BeforeApplicationShutdown, Hooks, OnApplicationBootstrap, OnApplicationShutdown, OnModuleDestroy,
        OnModuleInit,
    };

    /// The probe for one `Hooks<T>`; each `Register*` trait below is the arm for a type that
    /// implements that hook's trait, and its `No*` twin the no-op arm for one that does not.
    pub struct Probe<T>(PhantomData<fn() -> T>);

    impl<T> Probe<T> {
        /// The probe for `hooks`, whose `T` the arms read.
        pub fn of(_hooks: &Hooks<T>) -> Self {
            Probe(PhantomData)
        }
    }

    /// Registers `OnModuleInit` for a `T` that implements it.
    pub trait RegisterInit<T> {
        fn __ulo_register_init(&self, h: &mut Hooks<T>);
    }
    impl<T: OnModuleInit> RegisterInit<T> for Probe<T> {
        fn __ulo_register_init(&self, h: &mut Hooks<T>) {
            h.on_module_init();
        }
    }
    /// The no-op arm for a `T` without `OnModuleInit`.
    pub trait NoInit<T> {
        fn __ulo_register_init(&self, _h: &mut Hooks<T>) {}
    }
    impl<T> NoInit<T> for &Probe<T> {}

    /// Registers `OnApplicationBootstrap` for a `T` that implements it.
    pub trait RegisterBootstrap<T> {
        fn __ulo_register_bootstrap(&self, h: &mut Hooks<T>);
    }
    impl<T: OnApplicationBootstrap> RegisterBootstrap<T> for Probe<T> {
        fn __ulo_register_bootstrap(&self, h: &mut Hooks<T>) {
            h.on_application_bootstrap();
        }
    }
    /// The no-op arm for a `T` without `OnApplicationBootstrap`.
    pub trait NoBootstrap<T> {
        fn __ulo_register_bootstrap(&self, _h: &mut Hooks<T>) {}
    }
    impl<T> NoBootstrap<T> for &Probe<T> {}

    /// Registers `OnModuleDestroy` for a `T` that implements it.
    pub trait RegisterDestroy<T> {
        fn __ulo_register_destroy(&self, h: &mut Hooks<T>);
    }
    impl<T: OnModuleDestroy> RegisterDestroy<T> for Probe<T> {
        fn __ulo_register_destroy(&self, h: &mut Hooks<T>) {
            h.on_module_destroy();
        }
    }
    /// The no-op arm for a `T` without `OnModuleDestroy`.
    pub trait NoDestroy<T> {
        fn __ulo_register_destroy(&self, _h: &mut Hooks<T>) {}
    }
    impl<T> NoDestroy<T> for &Probe<T> {}

    /// Registers `BeforeApplicationShutdown` for a `T` that implements it.
    pub trait RegisterBeforeShutdown<T> {
        fn __ulo_register_before_shutdown(&self, h: &mut Hooks<T>);
    }
    impl<T: BeforeApplicationShutdown> RegisterBeforeShutdown<T> for Probe<T> {
        fn __ulo_register_before_shutdown(&self, h: &mut Hooks<T>) {
            h.before_application_shutdown();
        }
    }
    /// The no-op arm for a `T` without `BeforeApplicationShutdown`.
    pub trait NoBeforeShutdown<T> {
        fn __ulo_register_before_shutdown(&self, _h: &mut Hooks<T>) {}
    }
    impl<T> NoBeforeShutdown<T> for &Probe<T> {}

    /// Registers `OnApplicationShutdown` for a `T` that implements it.
    pub trait RegisterShutdown<T> {
        fn __ulo_register_shutdown(&self, h: &mut Hooks<T>);
    }
    impl<T: OnApplicationShutdown> RegisterShutdown<T> for Probe<T> {
        fn __ulo_register_shutdown(&self, h: &mut Hooks<T>) {
            h.on_application_shutdown();
        }
    }
    /// The no-op arm for a `T` without `OnApplicationShutdown`.
    pub trait NoShutdown<T> {
        fn __ulo_register_shutdown(&self, _h: &mut Hooks<T>) {}
    }
    impl<T> NoShutdown<T> for &Probe<T> {}
}

/// The autoref probe `#[module]` writes at a factory's call site, for a closure entry of a
/// providers list and for a `with` entry of an `into` list: a closure whose future outputs a
/// `Result` reaches the `try_` registration, any other the plain one. The value API keeps two methods
/// because one method cannot serve both outputs.
///
/// `Args` is a parameter of `Probe` rather than of the methods: method probing checks an impl's
/// where-clauses, which is what lets the ranking fall through, and it never checks a method's.
pub mod factory {
    use std::cell::Cell;
    use std::marker::PhantomData;
    use std::sync::Arc;

    use crate::binding::contribute::Contribute;
    use crate::binding::factory::Factory;
    use crate::module::def::ModuleDef;
    use crate::scope::{Auto, PerExecution, Singleton, Transient};
    use crate::timer::BoxError;

    /// The factory sits in a `Cell` because the probe methods take `&self`, which the autoref
    /// ranking needs, and registration moves the factory into the binding.
    pub struct Probe<F, Args> {
        factory: Cell<Option<F>>,
        _a: PhantomData<fn() -> Args>,
    }

    impl<F, Args> Probe<F, Args> {
        /// The probe for one factory closure, which the chosen arm moves into the binding.
        pub fn new(factory: F) -> Self {
            Probe { factory: Cell::new(Some(factory)), _a: PhantomData }
        }
    }

    /// The providers arm: a single binding declared by closure, `with = ..`, `with(<scope>) = ..`
    /// or a bare closure, in the scope `S` (`Auto` for the first and the last). `__ulo_bind_as` is
    /// the key-first form `K: with = ..`, which also binds the output under `K` through the
    /// coercion closure written at the expansion, where `Arc<Built>` and `Arc<K>` are concrete.
    ///
    /// `#[track_caller]` on every method carries the providers entry's location through to the
    /// binding record, which the wiring errors print.
    pub trait FallibleBinding {
        type Built: Send + Sync + 'static;

        #[track_caller]
        fn __ulo_bind<S: ProviderScope>(&self, m: &mut ModuleDef<'_>);

        #[track_caller]
        fn __ulo_bind_as<K, S, C>(&self, m: &mut ModuleDef<'_>, coerce: C)
        where
            K: ?Sized + Send + Sync + 'static,
            S: ProviderScope,
            C: Fn(Arc<Self::Built>) -> Arc<K> + Send + Sync + 'static;
    }
    impl<F, Args, T, E> FallibleBinding for Probe<F, Args>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        type Built = T;

        #[track_caller]
        fn __ulo_bind<S: ProviderScope>(&self, m: &mut ModuleDef<'_>) {
            if let Some(factory) = self.factory.take() {
                S::try_bind::<Args, F, T, E>(m, factory);
            }
        }

        #[track_caller]
        fn __ulo_bind_as<K, S, C>(&self, m: &mut ModuleDef<'_>, coerce: C)
        where
            K: ?Sized + Send + Sync + 'static,
            S: ProviderScope,
            C: Fn(Arc<Self::Built>) -> Arc<K> + Send + Sync + 'static,
        {
            if let Some(factory) = self.factory.take() {
                S::try_bind_as::<K, Args, F, T, E, C>(m, factory, coerce);
            }
        }
    }

    /// The providers arm one autoref further: a closure whose future's output is not a
    /// `Result`, registered with the plain method.
    pub trait PlainBinding {
        type Built: Send + Sync + 'static;

        #[track_caller]
        fn __ulo_bind<S: ProviderScope>(&self, m: &mut ModuleDef<'_>);

        #[track_caller]
        fn __ulo_bind_as<K, S, C>(&self, m: &mut ModuleDef<'_>, coerce: C)
        where
            K: ?Sized + Send + Sync + 'static,
            S: ProviderScope,
            C: Fn(Arc<Self::Built>) -> Arc<K> + Send + Sync + 'static;
    }
    impl<F, Args> PlainBinding for &Probe<F, Args>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        type Built = <F as Factory<Args>>::Output;

        #[track_caller]
        fn __ulo_bind<S: ProviderScope>(&self, m: &mut ModuleDef<'_>) {
            if let Some(factory) = self.factory.take() {
                S::bind::<Args, F>(m, factory);
            }
        }

        #[track_caller]
        fn __ulo_bind_as<K, S, C>(&self, m: &mut ModuleDef<'_>, coerce: C)
        where
            K: ?Sized + Send + Sync + 'static,
            S: ProviderScope,
            C: Fn(Arc<Self::Built>) -> Arc<K> + Send + Sync + 'static,
        {
            if let Some(factory) = self.factory.take() {
                S::bind_as::<K, Args, F, C>(m, factory, coerce);
            }
        }
    }

    /// A scope marker as a providers entry's `with` names it, mapped to the `ModuleDef` method
    /// that registers a closure in that scope: `Auto` to `with`, `Singleton` to `singleton`,
    /// `PerExecution` to `execution`, `Transient` to `transient`, each with its `try_` twin.
    pub trait ProviderScope {
        #[track_caller]
        fn bind<Args, F>(m: &mut ModuleDef<'_>, factory: F)
        where
            F: Factory<Args>,
            F::Output: Send + Sync + 'static;

        #[track_caller]
        fn try_bind<Args, F, T, E>(m: &mut ModuleDef<'_>, factory: F)
        where
            F: Factory<Args, Output = Result<T, E>>,
            T: Send + Sync + 'static,
            E: Into<BoxError> + Send + 'static;

        #[track_caller]
        fn bind_as<K, Args, F, C>(m: &mut ModuleDef<'_>, factory: F, coerce: C)
        where
            K: ?Sized + Send + Sync + 'static,
            F: Factory<Args>,
            F::Output: Send + Sync + 'static,
            C: Fn(Arc<F::Output>) -> Arc<K> + Send + Sync + 'static;

        #[track_caller]
        fn try_bind_as<K, Args, F, T, E, C>(m: &mut ModuleDef<'_>, factory: F, coerce: C)
        where
            K: ?Sized + Send + Sync + 'static,
            F: Factory<Args, Output = Result<T, E>>,
            T: Send + Sync + 'static,
            E: Into<BoxError> + Send + 'static,
            C: Fn(Arc<T>) -> Arc<K> + Send + Sync + 'static;
    }

    macro_rules! provider_scope {
        ($($marker:ty => $plain:ident, $fallible:ident;)*) => {$(
            impl ProviderScope for $marker {
                #[track_caller]
                fn bind<Args, F>(m: &mut ModuleDef<'_>, factory: F)
                where
                    F: Factory<Args>,
                    F::Output: Send + Sync + 'static,
                {
                    m.$plain::<Args, F>(factory);
                }

                #[track_caller]
                fn try_bind<Args, F, T, E>(m: &mut ModuleDef<'_>, factory: F)
                where
                    F: Factory<Args, Output = Result<T, E>>,
                    T: Send + Sync + 'static,
                    E: Into<BoxError> + Send + 'static,
                {
                    m.$fallible::<Args, F, T, E>(factory);
                }

                #[track_caller]
                fn bind_as<K, Args, F, C>(m: &mut ModuleDef<'_>, factory: F, coerce: C)
                where
                    K: ?Sized + Send + Sync + 'static,
                    F: Factory<Args>,
                    F::Output: Send + Sync + 'static,
                    C: Fn(Arc<F::Output>) -> Arc<K> + Send + Sync + 'static,
                {
                    m.$plain::<Args, F>(factory).also_as::<K>(coerce);
                }

                #[track_caller]
                fn try_bind_as<K, Args, F, T, E, C>(m: &mut ModuleDef<'_>, factory: F, coerce: C)
                where
                    K: ?Sized + Send + Sync + 'static,
                    F: Factory<Args, Output = Result<T, E>>,
                    T: Send + Sync + 'static,
                    E: Into<BoxError> + Send + 'static,
                    C: Fn(Arc<T>) -> Arc<K> + Send + Sync + 'static,
                {
                    m.$fallible::<Args, F, T, E>(factory).also_as::<K>(coerce);
                }
            }
        )*};
    }

    provider_scope! {
        Auto => with, try_with;
        Singleton => singleton, try_singleton;
        PerExecution => execution, try_execution;
        Transient => transient, try_transient;
    }

    /// The `into` arm: a contribution to `U` declared by closure, in the scope `S`, which is
    /// `Auto` for `with = ..` and the written marker for `with(<scope>) = ..`. The coercion
    /// closure has to be written in the expansion, where `Arc<Built>` and `Arc<U>` are concrete
    /// types and the one unsizes to the other; a generic body cannot unsize. The expansion cannot
    /// name the built type, so `Built` is an associated type, resolved once the ranking has
    /// picked the arm.
    pub trait FallibleContribution {
        type Built: Send + Sync + 'static;

        #[track_caller]
        fn __ulo_contribute_with<U, S, C>(&self, m: &mut ModuleDef<'_>, coerce: C)
        where
            U: ?Sized + Send + Sync + 'static,
            S: ContributionScope,
            C: Fn(Arc<Self::Built>) -> Arc<U> + Send + Sync + 'static;
    }
    impl<F, Args, T, E> FallibleContribution for Probe<F, Args>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        type Built = T;

        #[track_caller]
        fn __ulo_contribute_with<U, S, C>(&self, m: &mut ModuleDef<'_>, coerce: C)
        where
            U: ?Sized + Send + Sync + 'static,
            S: ContributionScope,
            C: Fn(Arc<Self::Built>) -> Arc<U> + Send + Sync + 'static,
        {
            if let Some(factory) = self.factory.take() {
                S::try_contribute::<U, Args, F, T, E, C>(m.contribute::<U>(), factory, coerce);
            }
        }
    }

    /// The `into` arm one autoref further: a closure whose future's output is not a `Result`.
    pub trait PlainContribution {
        type Built: Send + Sync + 'static;

        #[track_caller]
        fn __ulo_contribute_with<U, S, C>(&self, m: &mut ModuleDef<'_>, coerce: C)
        where
            U: ?Sized + Send + Sync + 'static,
            S: ContributionScope,
            C: Fn(Arc<Self::Built>) -> Arc<U> + Send + Sync + 'static;
    }
    impl<F, Args> PlainContribution for &Probe<F, Args>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        type Built = <F as Factory<Args>>::Output;

        #[track_caller]
        fn __ulo_contribute_with<U, S, C>(&self, m: &mut ModuleDef<'_>, coerce: C)
        where
            U: ?Sized + Send + Sync + 'static,
            S: ContributionScope,
            C: Fn(Arc<Self::Built>) -> Arc<U> + Send + Sync + 'static,
        {
            if let Some(factory) = self.factory.take() {
                S::contribute::<U, Args, F, C>(m.contribute::<U>(), factory, coerce);
            }
        }
    }

    /// A scope marker as an `into` entry's `with` names it, mapped to the `Contribute` method
    /// that registers a closure in that scope: `Auto` to `with`, `Singleton` to `singleton`,
    /// `PerExecution` to `execution`, `Transient` to `transient`, each with its `try_` twin.
    pub trait ContributionScope {
        #[track_caller]
        fn contribute<U, Args, F, C>(into: Contribute<'_, U>, factory: F, coerce: C)
        where
            U: ?Sized + Send + Sync + 'static,
            F: Factory<Args>,
            F::Output: Send + Sync + 'static,
            C: Fn(Arc<F::Output>) -> Arc<U> + Send + Sync + 'static;

        #[track_caller]
        fn try_contribute<U, Args, F, T, E, C>(into: Contribute<'_, U>, factory: F, coerce: C)
        where
            U: ?Sized + Send + Sync + 'static,
            F: Factory<Args, Output = Result<T, E>>,
            T: Send + Sync + 'static,
            E: Into<BoxError> + Send + 'static,
            C: Fn(Arc<T>) -> Arc<U> + Send + Sync + 'static;
    }

    macro_rules! contribution_scope {
        ($($marker:ty => $plain:ident, $fallible:ident;)*) => {$(
            impl ContributionScope for $marker {
                #[track_caller]
                fn contribute<U, Args, F, C>(into: Contribute<'_, U>, factory: F, coerce: C)
                where
                    U: ?Sized + Send + Sync + 'static,
                    F: Factory<Args>,
                    F::Output: Send + Sync + 'static,
                    C: Fn(Arc<F::Output>) -> Arc<U> + Send + Sync + 'static,
                {
                    into.$plain::<Args, F>(factory, coerce);
                }

                #[track_caller]
                fn try_contribute<U, Args, F, T, E, C>(into: Contribute<'_, U>, factory: F, coerce: C)
                where
                    U: ?Sized + Send + Sync + 'static,
                    F: Factory<Args, Output = Result<T, E>>,
                    T: Send + Sync + 'static,
                    E: Into<BoxError> + Send + 'static,
                    C: Fn(Arc<T>) -> Arc<U> + Send + Sync + 'static,
                {
                    into.$fallible::<Args, F, T, E>(factory, coerce);
                }
            }
        )*};
    }

    contribution_scope! {
        Auto => with, try_with;
        Singleton => singleton, try_singleton;
        PerExecution => execution, try_execution;
        Transient => transient, try_transient;
    }
}

/// The check `#[module]` writes before an `into K: [..]` list: a `K` that implements
/// [`Meta`](crate::Meta) is module metadata, which a transport reads through `m.meta::<K>()`, and
/// a contribution to it would sit in a collection nothing reads. The `Meta` arm is ranked first
/// by autoref and carries a method-level bound no type satisfies, so the refusal is a compile
/// error naming `K`; any other key takes the empty arm.
pub mod contribution_key {
    use std::marker::PhantomData;

    use crate::module::meta::Meta;

    /// The probe for one `into K` list.
    pub struct Probe<K: ?Sized>(PhantomData<fn() -> *const K>);

    impl<K: ?Sized> Probe<K> {
        /// The probe for `K`.
        pub fn new() -> Self {
            Probe(PhantomData)
        }
    }

    impl<K: ?Sized> Default for Probe<K> {
        fn default() -> Self {
            Self::new()
        }
    }

    #[diagnostic::on_unimplemented(
        message = "`{Self}` is module metadata, not a contribution key",
        label = "`into` contributes to a collection; `{Self}` is read with `m.meta::<{Self}>()`",
        note = "write this module with `ModuleDef` and configure `{Self}` through `m.meta::<{Self}>()`"
    )]
    /// Implemented by no type: the bound that turns the metadata arm into a compile error.
    pub trait ModuleMetadataNotAKey {}

    /// The arm for a `K: Meta`, which refuses it.
    pub trait MetadataArm<K: ?Sized> {
        fn __ulo_check_contribution_key(&self)
        where
            K: ModuleMetadataNotAKey;
    }
    impl<K: Meta> MetadataArm<K> for Probe<K> {
        fn __ulo_check_contribution_key(&self)
        where
            K: ModuleMetadataNotAKey,
        {
        }
    }

    /// The arm for any other key, which accepts it.
    pub trait KeyArm<K: ?Sized> {
        fn __ulo_check_contribution_key(&self) {}
    }
    impl<K: ?Sized> KeyArm<K> for &Probe<K> {}
}

/// The probe `#[module]` writes for every field of a configured module, so a field's secrets are
/// registered by its type rather than by how its type is spelled:
///
/// ```text
/// (&::ulo::__private::secret_field::Probe(&self.field)).__ulo_register_secret(m);
/// ```
///
/// with `SecretArm` and `PlainArm` imported anonymously. A field whose type implements
/// [`HoldsSecrets`](secret_field::HoldsSecrets) takes the first arm, on `Probe`, whatever alias
/// or path names the type; any other takes the no-op arm one autoref further, and carries no
/// bound. A held secret's inner type is required to be `Display` by the first arm's method, so a
/// `Secret<T>` whose `T` is not fails to compile at the field rather than going unregistered:
/// lookup checks an impl's where-clauses and never a method's.
///
/// A secret inside another type, a user struct holding a `Secret<_>` field among them, is not
/// reached: that type implements no `HoldsSecrets`.
pub mod secret_field {
    use std::collections::{BTreeMap, HashMap};
    use std::fmt::Display;

    use crate::module::def::ModuleDef;
    use crate::redact::Secret;

    /// The probe for one field of a configured module.
    pub struct Probe<'a, F: ?Sized>(pub &'a F);

    /// A field type whose secrets `#[module]` registers: `Secret<T>`, and an `Option`, a `Vec`, a
    /// `BTreeMap`'s or a `HashMap`'s values over one that does.
    pub trait HoldsSecrets {
        /// The type each held secret wraps, which `m.secret` writes through `Display`.
        type Text: ?Sized;

        fn __ulo_register_secrets(&self, m: &mut ModuleDef<'_>)
        where
            Self::Text: Display;
    }

    impl<T> HoldsSecrets for Secret<T> {
        type Text = T;

        fn __ulo_register_secrets(&self, m: &mut ModuleDef<'_>)
        where
            Self::Text: Display,
        {
            m.secret(self);
        }
    }

    impl<S: HoldsSecrets> HoldsSecrets for Option<S> {
        type Text = S::Text;

        fn __ulo_register_secrets(&self, m: &mut ModuleDef<'_>)
        where
            Self::Text: Display,
        {
            if let Some(held) = self {
                held.__ulo_register_secrets(m);
            }
        }
    }

    impl<S: HoldsSecrets> HoldsSecrets for Vec<S> {
        type Text = S::Text;

        fn __ulo_register_secrets(&self, m: &mut ModuleDef<'_>)
        where
            Self::Text: Display,
        {
            for held in self {
                held.__ulo_register_secrets(m);
            }
        }
    }

    impl<K, S: HoldsSecrets> HoldsSecrets for BTreeMap<K, S> {
        type Text = S::Text;

        fn __ulo_register_secrets(&self, m: &mut ModuleDef<'_>)
        where
            Self::Text: Display,
        {
            for held in self.values() {
                held.__ulo_register_secrets(m);
            }
        }
    }

    impl<K, S: HoldsSecrets, H> HoldsSecrets for HashMap<K, S, H> {
        type Text = S::Text;

        fn __ulo_register_secrets(&self, m: &mut ModuleDef<'_>)
        where
            Self::Text: Display,
        {
            for held in self.values() {
                held.__ulo_register_secrets(m);
            }
        }
    }

    /// The first arm: the field holds secrets.
    pub trait SecretArm {
        type Text: ?Sized;

        fn __ulo_register_secret(&self, m: &mut ModuleDef<'_>)
        where
            Self::Text: Display;
    }

    impl<F: HoldsSecrets + ?Sized> SecretArm for Probe<'_, F> {
        type Text = F::Text;

        fn __ulo_register_secret(&self, m: &mut ModuleDef<'_>)
        where
            Self::Text: Display,
        {
            self.0.__ulo_register_secrets(m);
        }
    }

    /// The second arm: any other field, which registers nothing.
    pub trait PlainArm {
        fn __ulo_register_secret(&self, _m: &mut ModuleDef<'_>) {}
    }

    impl<F: ?Sized> PlainArm for &Probe<'_, F> {}
}

/// The probes that read [`Controller`](crate::Controller), the mark of a controller, where the
/// type is concrete. A controller is reached through its transport and injected by no binding
/// but another controller, so a module lists it under `controllers` and nowhere else.
///
/// A type entry under `#[module]`'s `providers`, `T`, `T as dyn K`, `T @ Q` or an `into K: [T]`
/// item, calls `__ulo_check_provider` on `(&Probe::<T>::new())` with both check arms in scope:
/// the controller arm is ranked first by autoref and carries a method-level bound no type
/// satisfies, so a `T: Controller` is a compile error naming it, and any other type takes the
/// empty arm. A value entry checks its value's type the same way, through
/// [`Probe::of`](controller_entry::Probe::of) or [`Probe::of_handle`](controller_entry::Probe::of_handle).
///
/// The `Construct::dependencies` that `#[injectable]` and `#[controller]` write calls
/// `__ulo_mark_controller(d)` on `(&Probe::<Self>::new())` with both mark arms in scope, which
/// calls `d.mark::<Self>()` when `Self: Controller`. `ModuleDef::provide`, its `_with` forms and
/// `Contribute::provide` read the mark, and `wire()` refuses a type registered through them that
/// it names, as `WiringError::ControllerProvided`. A `Construct` impl written by hand marks its
/// type by calling `Dependencies::mark` itself.
pub mod controller_entry {
    use std::marker::PhantomData;

    use crate::Controller;
    use crate::dependency::Dependencies;

    /// The probe for one type `T`.
    pub struct Probe<T: ?Sized>(PhantomData<fn() -> *const T>);

    impl<T: ?Sized> Probe<T> {
        /// The probe for `T`, named by the expansion.
        pub fn new() -> Self {
            Probe(PhantomData)
        }
    }

    impl<T> Probe<T> {
        /// The probe for the type of a value an `into` item binds.
        pub fn of(_: &T) -> Self {
            Probe(PhantomData)
        }
    }

    impl<T: ?Sized + Send + Sync + 'static> Probe<T> {
        /// The probe for the type a value entry's `m.value(..)` or `m.try_value(..)` bound.
        pub fn of_handle<K, C>(_: &crate::Handle<'_, T, K, C>) -> Self {
            Probe(PhantomData)
        }
    }

    impl<T: ?Sized> Default for Probe<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    #[diagnostic::on_unimplemented(
        message = "`{Self}` is a controller, listed under `providers`",
        label = "a controller goes under `controllers`",
        note = "a controller is reached through its transport, and only another controller injects it; a type to \
                inject is declared with `#[injectable]`"
    )]
    /// Implemented by no type: the bound that turns the controller arm into a compile error.
    pub trait ControllerNotAProvider {}

    /// The providers check's arm for a `T: Controller`, which refuses it.
    pub trait ControllerArm<T: ?Sized> {
        fn __ulo_check_provider(&self)
        where
            T: ControllerNotAProvider;
    }
    impl<T: Controller> ControllerArm<T> for Probe<T> {
        fn __ulo_check_provider(&self)
        where
            T: ControllerNotAProvider,
        {
        }
    }

    /// The providers check's arm for any other type, which accepts it.
    pub trait ProviderArm<T: ?Sized> {
        fn __ulo_check_provider(&self) {}
    }
    impl<T: ?Sized> ProviderArm<T> for &Probe<T> {}

    /// The mark's arm for a `T: Controller`, which marks it.
    pub trait MarkArm<T: ?Sized> {
        fn __ulo_mark_controller(&self, d: &mut Dependencies);
    }
    impl<T: Controller> MarkArm<T> for Probe<T> {
        fn __ulo_mark_controller(&self, d: &mut Dependencies) {
            d.mark::<T>();
        }
    }

    /// The mark's arm for any other type, which marks nothing.
    pub trait UnmarkedArm<T: ?Sized> {
        fn __ulo_mark_controller(&self, _: &mut Dependencies) {}
    }
    impl<T: ?Sized> UnmarkedArm<T> for &Probe<T> {}
}

/// The first `E` on an error's chain, through a `Redacted`'s original and the core's own error
/// types, to the depth bound `is_panic` and `is_permanent` use. `held` reads a transport crate's
/// own error type that holds a `Redacted` its `source()` does not hand out: it returns that
/// `Redacted` for such an error and `None` for any other, and the walk continues from it as from
/// a `Redacted` it meets directly. Called by `ulo_transport::CallError::find`.
pub fn find_error<E: std::error::Error + 'static>(
    error: &BoxError,
    held: for<'a> fn(&'a (dyn std::error::Error + 'static)) -> Option<&'a crate::Redacted>,
) -> Option<&E> {
    crate::error::find_in(&**error, held, 0)
}
