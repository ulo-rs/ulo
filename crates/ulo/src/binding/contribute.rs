use std::future::{Ready, ready};
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;

use crate::binding::factory::{Factory, erase_factory, erase_try_factory};
use crate::binding::handle::{Contribution, Handle, Open, Set};
use crate::binding::{BindingRecord, Coercion, ErasedCtor, Qualifier, Recipe, coercion, erase_construct, instance_of};
use crate::construct::Construct;
use crate::dependency::{Dep, Dependencies};
use crate::hooks::erase_trait_hooks;
use crate::key::{BindingKind, Key};
use crate::module::def::{ModuleNode, ValueFailure};
use crate::scope::{Auto, PerExecution, Scope, ScopeKind, Singleton, Transient};
use crate::timer::BoxError;
use crate::type_name::TypeName;

type ContributeMarker<U, Q, M> = PhantomData<fn() -> (PhantomData<U>, Q, M)>;

/// The builder [`ModuleDef::contribute`](crate::ModuleDef::contribute) and
/// [`ModuleDef::enhancer`](crate::ModuleDef::enhancer) return: each call adds one contribution to
/// the collection `U @ Q`, read as [`Many<U, Q>`](crate::Many) or, by a transport, through
/// [`Resolver::entries`](crate::Resolver::entries).
///
/// A collection gathers every contribution from every module of the application, in collection
/// order: depth-first post-order over imports from the root, then the order written inside a
/// module. Contributions are not exports and need none: a module that contributes is read by
/// every reader of the collection, and a keyed module's contributions keep their key. A
/// collection nothing contributes to reads as empty. A single binding under the same key is
/// [`WiringError::KindMix`](crate::WiringError::KindMix), or under a role key
/// [`WiringError::SingleRoleBinding`](crate::WiringError::SingleRoleBinding).
///
/// Each contribution is built as its own type and widened to `U` by the coercion closure, written
/// `|a| a`, where `Arc<T>` unsizes to `Arc<U>`. [`provide`](Self::provide) takes a
/// [`Construct`] type with its declared scope; [`value`](Self::value) a shared instance;
/// [`with`](Self::with) a factory closure with `Auto` scope, and [`singleton`](Self::singleton),
/// [`execution`](Self::execution) and [`transient`](Self::transient) a factory with that scope.
/// Every method returns the contribution's [`Handle`], which writes its bound and, on a singleton
/// or `Auto` contribution, its readiness check and hooks; a contribution has no `also_as` or
/// `qualified` of its own.
///
/// A contribution under a role key, such as `AnyGuard<Http>`, is an enhancer, whichever builder
/// registered it, when a mounted handler's transport reads that key or when any module contributes
/// under it through `ModuleDef::enhancer`. An `Auto` enhancer is built per execution when what it
/// reads needs one, as a controller is. Any other contribution is a provider contribution, and
/// `Auto` means singleton for it.
///
/// ```
/// use std::sync::Arc;
/// use ulo::{App, Many, Module, ModuleDef, ModuleIdentity, injectable};
///
/// trait Plugin: Send + Sync {
///     fn name(&self) -> &'static str;
/// }
///
/// #[injectable]
/// struct Metrics;
/// impl Plugin for Metrics {
///     fn name(&self) -> &'static str { "metrics" }
/// }
///
/// struct Audit;
/// impl Plugin for Audit {
///     fn name(&self) -> &'static str { "audit" }
/// }
///
/// struct Tracing;
/// impl Plugin for Tracing {
///     fn name(&self) -> &'static str { "tracing" }
/// }
///
/// #[injectable]
/// struct Registry {
///     plugins: Many<dyn Plugin>,
/// }
///
/// struct AppModule;
///
/// impl Module for AppModule {
///     fn identity(&self) -> ModuleIdentity {
///         ModuleIdentity::of_type::<Self>()
///     }
///
///     fn register(&self, m: &mut ModuleDef<'_>) {
///         m.contribute::<dyn Plugin>().provide::<Metrics>(|a| a);
///         m.contribute::<dyn Plugin>().value(Arc::new(Audit));
///         m.contribute::<dyn Plugin>().singleton(|| async { Tracing }, |a| a);
///         m.provide::<Registry>();
///     }
/// }
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let app = App::builder(AppModule).wire()?.connect().await?;
/// let names: Vec<_> = app.get::<Registry>().await?.plugins.iter().map(|p| p.name()).collect();
/// assert_eq!(names, ["metrics", "audit", "tracing"]);
/// # Ok(())
/// # }
/// ```
pub struct Contribute<'m, U: ?Sized, Q = (), M = Plain> {
    node: &'m mut ModuleNode,
    /// `true` exactly when `M` is `Enhancer`: each record this builder pushes is listed in
    /// `ModuleNode::enhancers`.
    enhancer: bool,
    _u: ContributeMarker<U, Q, M>,
}

/// The mark on the [`Contribute`] builder [`ModuleDef::contribute`](crate::ModuleDef::contribute)
/// returns, which has [`qualified`](Contribute::qualified). Uninhabited: it is only a type
/// parameter.
pub enum Plain {}

/// The mark on the [`Contribute`] builder [`ModuleDef::enhancer`](crate::ModuleDef::enhancer)
/// returns. It has no `qualified`: a transport reads only a role key's unqualified collection, so
/// a qualified enhancer would be read by nothing. Uninhabited: it is only a type parameter.
pub enum Enhancer {}

impl<'m, U: ?Sized + Send + Sync + 'static, Q: 'static> Contribute<'m, U, Q, Plain> {
    pub(crate) fn new(node: &'m mut ModuleNode) -> Self {
        Contribute { node, enhancer: false, _u: PhantomData }
    }

    /// Contributes to `U @ Q2` instead of the unqualified collection, read as `Many<U, Q2>`. Under
    /// a role key `wire()` refuses it as
    /// [`WiringError::QualifiedRoleContribution`](crate::WiringError::QualifiedRoleContribution):
    /// a transport reads only the unqualified collection.
    pub fn qualified<Q2: 'static>(self) -> Contribute<'m, U, Q2, Plain> {
        Contribute { node: self.node, enhancer: self.enhancer, _u: PhantomData }
    }
}

impl<'m, U: ?Sized + Send + Sync + 'static> Contribute<'m, U, (), Enhancer> {
    /// The builder `ModuleDef::enhancer` returns, its `U` a role key.
    pub(crate) fn for_role(node: &'m mut ModuleNode) -> Self {
        Contribute { node, enhancer: true, _u: PhantomData }
    }
}

impl<'m, U: ?Sized + Send + Sync + 'static, Q: 'static, M> Contribute<'m, U, Q, M> {
    /// The record of one contribution to `U @ Q`, before what a particular recipe adds.
    fn record(
        built: TypeName,
        scope: ScopeKind,
        recipe: Recipe,
        dependencies: Dependencies,
        into_primary: Coercion,
        location: &'static Location<'static>,
    ) -> BindingRecord {
        let mut record =
            BindingRecord::new(Key::of::<U, ()>(), built, BindingKind::Collection, scope, recipe, dependencies, location);
        record.qualifier = Qualifier::of::<Q>();
        record.into_primary = Some(into_primary);
        record
    }

    fn push<T: ?Sized, K>(self, record: BindingRecord) -> Handle<'m, T, K> {
        let node = self.node;
        let index = node.bindings.len();
        node.bindings.push(record);
        if self.enhancer {
            node.enhancers.push(index);
        }
        Handle::new(&mut node.bindings[index])
    }

    /// A factory contribution: a plain factory runs no trait hooks.
    fn push_factory<T: Send + Sync + 'static, S: Scope, Args, F: Factory<Args>, K>(
        self,
        ctor: ErasedCtor,
        coerce: impl Fn(Arc<T>) -> Arc<U> + Send + Sync + 'static,
        location: &'static Location<'static>,
    ) -> Handle<'m, T, K> {
        let mut dependencies = Dependencies::default();
        <F as Factory<Args>>::dependencies(&mut dependencies);
        let into_primary = coercion::<T, U, _>(coerce);
        let record = Self::record(TypeName::of::<T>(), S::KIND, Recipe::Factory(ctor), dependencies, into_primary, location);
        self.push(record)
    }

    /// Contributes a [`Construct`] type, built by `T::construct` with its declared scope, its
    /// `CONSTRUCT_TIMEOUT` as the construction bound and its trait hooks. `T` is built for the
    /// collection alone: a binding of `T` registered with [`ModuleDef::provide`](crate::ModuleDef::provide)
    /// is a second instance. A `T` marked as a controller is refused at `wire()` as
    /// [`WiringError::ControllerProvided`](crate::WiringError::ControllerProvided).
    #[track_caller]
    pub fn provide<T: Construct>(
        self,
        coerce: impl Fn(Arc<T>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, T, Contribution<T::Scope, Set>> {
        let location = Location::caller();
        let mut dependencies = Dependencies::default();
        T::dependencies(&mut dependencies);
        let mut record = Self::record(
            TypeName::of::<T>(),
            <T::Scope as Scope>::KIND,
            Recipe::Construct(erase_construct::<T>()),
            dependencies,
            coercion::<T, U, _>(coerce),
            location,
        );
        record.construct_bound = T::CONSTRUCT_TIMEOUT;
        record.hooks = erase_trait_hooks::<T>(location);
        record.constructs = true;
        record.controller_type = crate::construct::marked_controller::<T>().then(TypeName::of::<T>);
        self.push(record)
    }

    /// The binding `T` the same module provides, contributed as that binding's instance: a factory
    /// reading `Dep<T>` in `T`'s declared scope, so the collection's item is the instance a direct
    /// read in the same scope returns, and `T`'s hooks run on its own binding alone. Written by
    /// `#[module]` for an `into` item naming a type its `providers` list also binds.
    #[doc(hidden)]
    #[track_caller]
    pub fn reuse<T: Construct>(
        self,
        coerce: impl Fn(Arc<T>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, Dep<T>, Contribution<T::Scope, Open>> {
        type Read<T> = fn(Dep<T>) -> Ready<Dep<T>>;
        let ctor = erase_factory::<(Dep<T>,), Read<T>>(ready);
        let coerce = move |dep: Arc<Dep<T>>| coerce(Arc::clone(dep.arc()));
        self.push_factory::<Dep<T>, T::Scope, (Dep<T>,), Read<T>, _>(ctor, coerce, Location::caller())
    }

    /// Contributes a value already built. It is a singleton, and its bound is
    /// [`Set`] since nothing is constructed.
    #[track_caller]
    pub fn value(self, value: Arc<U>) -> Handle<'m, U, Contribution<Singleton, Set>> {
        let location = Location::caller();
        let record = Self::record(
            TypeName::of::<U>(),
            ScopeKind::Singleton,
            Recipe::Value(instance_of(value)),
            Dependencies::default(),
            coercion::<U, U, _>(|a| a),
            location,
        );
        self.push(record)
    }

    /// Contributes the `Ok` value as [`value`](Self::value) does. An `Err` is recorded and
    /// `register` carries on: `wire()` reports it, redacted, as
    /// [`WiringError::ValueFailed`](crate::WiringError::ValueFailed) naming the module and the
    /// collection, beside every other wiring error. `#[module]` writes it for `value = expr?` in
    /// an `into` list.
    #[track_caller]
    pub fn try_value<E: Into<BoxError>>(self, value: Result<Arc<U>, E>) -> Handle<'m, U, Contribution<Singleton, Set>> {
        let location = Location::caller();
        let recipe = match value {
            Ok(value) => Recipe::Value(instance_of(value)),
            Err(error) => {
                self.node.failures.push(ValueFailure { error: error.into(), location });
                Recipe::Failed
            }
        };
        let record = Self::record(
            TypeName::of::<U>(),
            ScopeKind::Singleton,
            recipe,
            Dependencies::default(),
            coercion::<U, U, _>(|a| a),
            location,
        );
        self.push(record)
    }

    /// Contributes what `factory` builds, with `Auto` scope. `factory` is a closure whose
    /// parameters are injection points, returning a future of the instance ([`Factory`]).
    /// `#[module]` writes it for `with = closure` in an `into` list.
    ///
    /// As a provider contribution it is a singleton, and `wire()` refuses it as
    /// [`WiringError::ScopeViolation`](crate::WiringError::ScopeViolation) if it reads execution
    /// data. As an enhancer it is built once when nothing it reads needs an execution, and per
    /// execution otherwise. Inference reads the closure's parameters, not its body: a closure that
    /// creates per-call state while reading nothing per call is written with
    /// [`execution`](Self::execution).
    ///
    /// The handle's hooks and readiness check run as a singleton's. On an enhancer the wiring pass
    /// infers per-execution, `wire()` refuses them as
    /// [`WiringError::HooksOnPerExecution`](crate::WiringError::HooksOnPerExecution): a binding
    /// built per call never reaches `connect`.
    #[track_caller]
    pub fn with<Args, F>(
        self,
        factory: F,
        coerce: impl Fn(Arc<F::Output>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, F::Output, Contribution<Auto, Open>>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        let ctor = erase_factory::<Args, F>(factory);
        self.push_factory::<F::Output, Auto, Args, F, _>(ctor, coerce, Location::caller())
    }

    /// [`with`](Self::with) for a factory returning a `Result`: the `Ok` value is contributed and
    /// an `Err` fails the construction as `FailureReason::Errored`, redacted.
    #[track_caller]
    pub fn try_with<Args, F, T, E>(
        self,
        factory: F,
        coerce: impl Fn(Arc<T>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, T, Contribution<Auto, Open>>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        let ctor = erase_try_factory::<Args, F, T, E>(factory);
        self.push_factory::<T, Auto, Args, F, _>(ctor, coerce, Location::caller())
    }

    /// Contributes what `factory` builds, once, during `connect`, shared by every reader. A
    /// factory reading execution data is refused at `wire()` as
    /// [`WiringError::ScopeViolation`](crate::WiringError::ScopeViolation).
    #[track_caller]
    pub fn singleton<Args, F>(
        self,
        factory: F,
        coerce: impl Fn(Arc<F::Output>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, F::Output, Contribution<Singleton, Open>>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        let ctor = erase_factory::<Args, F>(factory);
        self.push_factory::<F::Output, Singleton, Args, F, _>(ctor, coerce, Location::caller())
    }

    /// [`singleton`](Self::singleton) for a factory returning a `Result`. An `Err` fails `connect`
    /// as [`ConnectError::Construct`](crate::ConnectError::Construct) with
    /// `FailureReason::Errored`, redacted.
    #[track_caller]
    pub fn try_singleton<Args, F, T, E>(
        self,
        factory: F,
        coerce: impl Fn(Arc<T>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, T, Contribution<Singleton, Open>>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        let ctor = erase_try_factory::<Args, F, T, E>(factory);
        self.push_factory::<T, Singleton, Args, F, _>(ctor, coerce, Location::caller())
    }

    /// Contributes what `factory` builds once per execution, shared by every reader inside it.
    /// Reading the collection outside an execution fails with `LookupError::ExecutionRequired`.
    /// The handle has no hooks or readiness check.
    #[track_caller]
    pub fn execution<Args, F>(
        self,
        factory: F,
        coerce: impl Fn(Arc<F::Output>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, F::Output, Contribution<PerExecution, Open>>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        let ctor = erase_factory::<Args, F>(factory);
        self.push_factory::<F::Output, PerExecution, Args, F, _>(ctor, coerce, Location::caller())
    }

    /// [`execution`](Self::execution) for a factory returning a `Result`. An `Err` fails the read
    /// inside the execution as `LookupError::Construct` with `FailureReason::Errored`, and every
    /// later read in that execution receives the same error.
    #[track_caller]
    pub fn try_execution<Args, F, T, E>(
        self,
        factory: F,
        coerce: impl Fn(Arc<T>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, T, Contribution<PerExecution, Open>>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        let ctor = erase_try_factory::<Args, F, T, E>(factory);
        self.push_factory::<T, PerExecution, Args, F, _>(ctor, coerce, Location::caller())
    }

    /// Contributes what `factory` builds, built anew for every read of the collection. A
    /// transient reading execution data passes that need to whatever reads it. The handle has no
    /// hooks or readiness check.
    #[track_caller]
    pub fn transient<Args, F>(
        self,
        factory: F,
        coerce: impl Fn(Arc<F::Output>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, F::Output, Contribution<Transient, Open>>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        let ctor = erase_factory::<Args, F>(factory);
        self.push_factory::<F::Output, Transient, Args, F, _>(ctor, coerce, Location::caller())
    }

    /// [`transient`](Self::transient) for a factory returning a `Result`. An `Err` fails that read
    /// as `LookupError::Construct` with `FailureReason::Errored`.
    #[track_caller]
    pub fn try_transient<Args, F, T, E>(
        self,
        factory: F,
        coerce: impl Fn(Arc<T>) -> Arc<U> + Send + Sync + 'static,
    ) -> Handle<'m, T, Contribution<Transient, Open>>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        let ctor = erase_try_factory::<Args, F, T, E>(factory);
        self.push_factory::<T, Transient, Args, F, _>(ctor, coerce, Location::caller())
    }
}
