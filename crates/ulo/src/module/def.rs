use std::any::Any;
use std::fmt;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;
use std::time::Duration;

use crate::binding::alias::{Alias, Input};
use crate::binding::contribute::{Contribute, Enhancer};
use crate::binding::factory::{
    Factory, ShutdownFactory, erase_destroy_hook, erase_factory, erase_init_hook, erase_signalled_hook,
    erase_try_factory,
};
use crate::binding::handle::{Binding, Handle, Open, Set};
use crate::binding::{BindingRecord, Qualifier, Recipe, erase_construct, instance_of};
use crate::construct::Construct;
use crate::dependency::Dependencies;
use crate::graph::register::Site;
use crate::hooks::{HookFn, HookKind, HookRecord, erase_trait_hooks};
use crate::key::{BindingKind, Key};
use crate::module::Module;
use crate::module::{ModuleIdentity, ModuleSettings};
use crate::module::meta::{Meta, MetaMap};
use crate::redact::Secret;
use crate::scope::{Auto, PerExecution, Scope, ScopeKind, Singleton, Transient};
use crate::timer::{BoxError, Bound};
use crate::transport::Role;
use crate::transport::controller::{Controller, ControllerHandle, ControllerRecord, Handlers, Mount, MountFn};
use crate::type_name::TypeName;

/// What [`Module::register`] writes into: imports, bindings, contributions, controllers, exports,
/// inputs, module hooks, secrets and typed metadata. Registration is synchronous and free of
/// I/O; nothing is built until `connect`, or until an execution reads a per-execution binding.
///
/// The methods fall into groups:
///
/// - Bindings under their own type's key: [`provide`](Self::provide) for a [`Construct`] type,
///   [`value`](Self::value) for an instance, and a factory closure through [`with`](Self::with)
///   (`Auto` scope), [`singleton`](Self::singleton), [`execution`](Self::execution) or
///   [`transient`](Self::transient), each with a `try_` form for a fallible factory. Each returns
///   a [`Handle`] that adds keys, a qualifier, a bound, a readiness check and hooks.
/// - Collections: [`contribute`](Self::contribute), and [`enhancer`](Self::enhancer) for a
///   global guard, interceptor or error handler.
/// - Other keys: [`alias`](Self::alias) and [`input`](Self::input).
/// - Controllers: [`controller`](Self::controller) and [`controller_with`](Self::controller_with).
/// - Visibility: [`import`](Self::import), [`export`](Self::export),
///   [`reexport`](Self::reexport) and [`global`](Self::global).
/// - The module's own hooks: [`on_init`](Self::on_init), [`on_bootstrap`](Self::on_bootstrap),
///   [`before_shutdown`](Self::before_shutdown), [`on_destroy`](Self::on_destroy) and
///   [`on_shutdown`](Self::on_shutdown). Hooks of one kind run in the order written at startup and
///   in the reverse at shutdown.
/// - [`secret`](Self::secret), [`meta`](Self::meta) and [`qualifier`](Self::qualifier).
///
/// Each binding, import, export, controller and hook records the source location of the call that
/// wrote it, which the wiring errors print. Mistakes are not reported here: `wire()` collects
/// every one across all modules into one [`WiringErrors`](crate::WiringErrors). [`Module`] shows a module written by hand.
pub struct ModuleDef<'a> {
    pub(crate) node: &'a mut ModuleNode,
}

impl<'a> ModuleDef<'a> {
    pub(crate) fn new(node: &'a mut ModuleNode) -> Self {
        ModuleDef { node }
    }

    /// Imports `module`: this module sees its exports. An export under a key this module binds
    /// itself does not yield to the module's own binding: the key then has two sources, and a
    /// read of it is [`WiringError::Ambiguous`](crate::WiringError::Ambiguous), as is such a key in
    /// the root module whether or not anything reads it. Imports are registered after this
    /// module's `register` returns, in the order written, which is part of collection order.
    ///
    /// Two imports of an equal identity, from anywhere in the graph, are one module, and must
    /// carry equal [`settings`](Module::settings). Modules may import one another, directly or
    /// through others; a module importing itself is refused as
    /// [`WiringError::ImportCycle`](crate::WiringError::ImportCycle).
    #[track_caller]
    pub fn import<M: Module>(&mut self, module: M) {
        self.node.imports.push(ImportRecord { module: Box::new(module), at: Location::caller() });
    }

    /// Makes this module's exports visible to every module, importer or not. Its bindings that
    /// are not exported stay private. A lazily loaded module that is global and exports anything
    /// is refused with `LoadRefusal::GlobalExport`.
    pub fn global(&mut self) {
        self.node.global = true;
    }

    /// Exports the binding `T @ ()` to this module's importers. An export is the only way a binding
    /// leaves its module; a module importing this one, directly, sees the key, and its own
    /// importers do not unless it re-exports it. The key may be one an `also_as` or an alias
    /// added.
    ///
    /// The module must bind `T` itself, or `wire()` reports
    /// [`WiringError::ExportNotBound`](crate::WiringError::ExportNotBound); a key an import
    /// provides leaves through [`reexport`](Self::reexport). Inside a [`Keyed`](crate::Keyed)
    /// module the key leaves as `T @ Q`.
    #[track_caller]
    pub fn export<T: ?Sized + 'static>(&mut self) {
        self.push_export(Key::of::<T, ()>(), false, Location::caller());
    }

    /// Exports the binding `T @ Q`, written with [`Handle::qualified`]. Refused as
    /// [`export`](Self::export) is when the module does not bind it.
    #[track_caller]
    pub fn export_qualified<T: ?Sized + 'static, Q: 'static>(&mut self) {
        self.push_export(Key::of::<T, Q>(), false, Location::caller());
    }

    /// Re-exports `T @ ()`, which one of this module's imports or a global exports, to this
    /// module's importers. A key this module does not see is refused at `wire()` as
    /// [`WiringError::ReexportNotVisible`](crate::WiringError::ReexportNotVisible), one two
    /// sources export as [`WiringError::ReexportAmbiguous`](crate::WiringError::ReexportAmbiguous).
    #[track_caller]
    pub fn reexport<T: ?Sized + 'static>(&mut self) {
        self.push_export(Key::of::<T, ()>(), true, Location::caller());
    }

    /// Re-exports `T @ Q`, as [`reexport`](Self::reexport) re-exports `T @ ()`.
    #[track_caller]
    pub fn reexport_qualified<T: ?Sized + 'static, Q: 'static>(&mut self) {
        self.push_export(Key::of::<T, Q>(), true, Location::caller());
    }

    /// Registers a secret this module holds, so its text is replaced in every error this app's
    /// graph reports, the wiring report included. Registration is per graph: no other app's
    /// errors replace it. The process also records it, for the panic hook
    /// [`install_redacting_hook`](crate::panic::install_redacting_hook) installs. A secret shorter
    /// than four characters is registered but never replaced, and an empty one is ignored.
    ///
    /// [`value`](Self::value) registers a `Secret<String>` or `Secret<&'static str>` bound by
    /// value on its own; every other secret, a field of a configuration struct among them, is
    /// registered here.
    pub fn secret<T: fmt::Display>(&mut self, secret: &Secret<T>) {
        self.node.secrets.push(secret.expose().to_string());
    }

    /// The module's metadata of type `T`, built from `Default` on the first call and configured in
    /// place by every call. Transports read it per module, such as `ulo-http`'s pre-dispatch
    /// middleware: `m.meta::<PreDispatch>().apply::<RequestLogger>()`.
    ///
    /// What the value's [`Meta::dependencies`] declares is checked at `wire()` against this
    /// module's visibility. A lazily loaded module that writes metadata is refused with
    /// `LoadRefusal::Middleware`.
    pub fn meta<T: Meta + Default>(&mut self) -> &mut T {
        self.meta_with(T::default)
    }

    /// [`meta`](Self::meta) for a type with no `Default`: `init` builds the value when this
    /// module has written none of type `T`, and is not called otherwise.
    pub fn meta_with<T: Meta>(&mut self, init: impl FnOnce() -> T) -> &mut T {
        self.node.meta.get_or_insert_with(init)
    }

    /// Adds the module's own init hook: a closure whose parameters are injection points, read with
    /// this module's visibility, returning a future of `Result<(), E>`. `connect` runs it after
    /// the init hooks of this module's singletons. An `Err`, a failed read or a timeout fails
    /// `connect` as [`ConnectError::Hook`](crate::ConnectError::Hook).
    ///
    /// Bounded by the builder's `hook_timeout`, ten seconds unset, when the app has a
    /// [`Timer`](crate::Timer), or by the [`ModuleHook`] the call returns. The hook runs outside any execution; one reading
    /// execution data is refused at `wire()`.
    #[track_caller]
    pub fn on_init<Args, F, E>(&mut self, hook: F) -> ModuleHook<'_>
    where
        F: Factory<Args, Output = Result<(), E>>,
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        self.push_hook(HookKind::OnModuleInit, erase_init_hook::<Args, F, E>(hook), dependencies, location)
    }

    /// Adds the module's own bootstrap hook: a closure whose parameters are injection points, read
    /// with this module's visibility, returning a future of `Result<(), E>`. `connect` runs it
    /// after every init hook of the graph, this module's own [`on_init`](Self::on_init) among
    /// them, and after the bootstrap hooks of this module's singletons. An `Err`, a failed read or
    /// a timeout fails `connect` as [`ConnectError::Hook`](crate::ConnectError::Hook) naming
    /// [`HookKind::OnApplicationBootstrap`], and everything that initialized is destroyed.
    ///
    /// Bounded as [`on_init`](Self::on_init) is.
    #[track_caller]
    pub fn on_bootstrap<Args, F, E>(&mut self, hook: F) -> ModuleHook<'_>
    where
        F: Factory<Args, Output = Result<(), E>>,
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        self.push_hook(HookKind::OnApplicationBootstrap, erase_init_hook::<Args, F, E>(hook), dependencies, location)
    }

    /// Adds the module's own destroy hook, a closure of injection points returning a future of
    /// `()`. It runs at shutdown after in-flight executions have drained, before the destroy hooks
    /// of this module's singletons, and on a `connect` that fails once the module has
    /// initialized. Bounded as [`on_init`](Self::on_init) is; a failed read of a parameter, a panic
    /// or a timeout is recorded in the shutdown's outcome and the remaining hooks still run.
    #[track_caller]
    pub fn on_destroy<Args, F>(&mut self, hook: F) -> ModuleHook<'_>
    where
        F: Factory<Args, Output = ()>,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        self.push_hook(HookKind::OnModuleDestroy, erase_destroy_hook::<Args, F>(hook), dependencies, location)
    }

    /// Adds the module's own hook run at the start of shutdown, while the app still serves. The
    /// closure takes the shutdown's [`Signal`](crate::Signal) first, then injection points:
    /// `|signal: Signal, pool: Dep<PgPool>| async move { .. }`. Bounded as
    /// [`on_init`](Self::on_init) is, a failure recorded as [`on_destroy`](Self::on_destroy)'s is.
    #[track_caller]
    pub fn before_shutdown<Args, F>(&mut self, hook: F) -> ModuleHook<'_>
    where
        F: ShutdownFactory<Args>,
    {
        let location = Location::caller();
        let dependencies = shutdown_dependencies::<Args, F>();
        self.push_hook(HookKind::BeforeApplicationShutdown, erase_signalled_hook::<Args, F>(hook), dependencies, location)
    }

    /// Adds the module's own hook run last in the shutdown sequence, after the destroy hooks and
    /// after the transports have closed their sockets. The closure takes the shutdown's
    /// [`Signal`](crate::Signal) first, as [`before_shutdown`](Self::before_shutdown)'s does.
    /// Bounded as [`on_init`](Self::on_init) is, a failure recorded as
    /// [`on_destroy`](Self::on_destroy)'s is.
    #[track_caller]
    pub fn on_shutdown<Args, F>(&mut self, hook: F) -> ModuleHook<'_>
    where
        F: ShutdownFactory<Args>,
    {
        let location = Location::caller();
        let dependencies = shutdown_dependencies::<Args, F>();
        self.push_hook(HookKind::OnApplicationShutdown, erase_signalled_hook::<Args, F>(hook), dependencies, location)
    }

    /// Binds a [`Construct`] type under its own key, built by `T::construct` with its declared
    /// scope, `CONSTRUCT_TIMEOUT` and trait hooks. `#[module]` writes it for a type in `providers`.
    /// The trait const writes the construction's bound, so the handle starts `Set`.
    ///
    /// A controller goes in [`controller`](Self::controller). `wire()` refuses one registered
    /// here, or through `provide_with`, `try_provide_with` or `Contribute::provide`, as
    /// `WiringError::ControllerProvided`, when the graph also registers the type as a controller,
    /// or when its `Construct::dependencies` marks it: the impl `#[injectable]` and `#[controller]`
    /// write marks a controller, and a hand-written one marks it with [`Dependencies::mark`]. A
    /// type that is neither is registered here as written.
    #[track_caller]
    pub fn provide<T: Construct>(&mut self) -> Handle<'_, T, Binding<T::Scope, Set>> {
        let location = Location::caller();
        let mut dependencies = Dependencies::default();
        T::dependencies(&mut dependencies);
        let mut record = construct_record::<T>(Recipe::Construct(erase_construct::<T>()), dependencies, location);
        record.construct_bound = T::CONSTRUCT_TIMEOUT;
        Handle::new(self.push(record))
    }

    /// Binds a [`Construct`] type built by `factory` instead of `T::construct`: keyed by `T`, with
    /// `T::Scope` and `T::hooks`, which a plain factory never runs. The factory's parameters are
    /// the binding's dependencies; `T::dependencies` describes a constructor that does not run.
    /// `CONSTRUCT_TIMEOUT` is not read, so the handle starts `Open`.
    #[track_caller]
    pub fn provide_with<T: Construct, Args>(
        &mut self,
        factory: impl Factory<Args, Output = T>,
    ) -> Handle<'_, T, Binding<T::Scope, Open>> {
        let location = Location::caller();
        let dependencies = dependencies_of::<Args, _>(&factory);
        let record = construct_record::<T>(Recipe::Factory(erase_factory::<Args, _>(factory)), dependencies, location);
        Handle::new(self.push(record))
    }

    /// [`provide_with`](Self::provide_with) for a factory returning a `Result`: an `Err` fails the
    /// construction as `FailureReason::Errored`, redacted.
    #[track_caller]
    pub fn try_provide_with<T: Construct, Args, E>(
        &mut self,
        factory: impl Factory<Args, Output = Result<T, E>>,
    ) -> Handle<'_, T, Binding<T::Scope, Open>>
    where
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let dependencies = dependencies_of::<Args, _>(&factory);
        let ctor = erase_try_factory::<Args, _, T, E>(factory);
        let record = construct_record::<T>(Recipe::Factory(ctor), dependencies, location);
        Handle::new(self.push(record))
    }

    /// Binds `value` under the key of its own type as a singleton that exists from `wire()` on.
    /// A `Result` is a value like any other here, bound as itself; [`try_value`](Self::try_value)
    /// unwraps one. Nothing is constructed, so the handle starts `Set`; a readiness check and
    /// hooks still run at `connect`.
    ///
    /// A `Secret<String>` or a `Secret<&'static str>` bound here is registered for redaction. Any
    /// other `Secret<T>` needs `m.secret(&s)` beside it, or its text stays visible in reports.
    #[track_caller]
    pub fn value<T: Send + Sync + 'static>(&mut self, value: T) -> Handle<'_, T, Binding<Singleton, Set>> {
        let location = Location::caller();
        self.register_secret(&value);
        let record = value_record::<T>(Recipe::Value(instance_of(Arc::new(value))), location);
        Handle::new(self.push(record))
    }

    /// Binds the `Ok` value as [`value`](Self::value) does. An `Err` is recorded and `register`
    /// carries on: `wire()` reports it, redacted, as
    /// [`WiringError::ValueFailed`](crate::WiringError::ValueFailed) naming the module and the key,
    /// beside every other wiring error. `#[module]` writes it for `expr?` in `providers`.
    #[track_caller]
    pub fn try_value<T, E>(&mut self, value: Result<T, E>) -> Handle<'_, T, Binding<Singleton, Set>>
    where
        T: Send + Sync + 'static,
        E: Into<BoxError>,
    {
        let location = Location::caller();
        let recipe = match value {
            Ok(value) => {
                self.register_secret(&value);
                Recipe::Value(instance_of(Arc::new(value)))
            }
            Err(error) => {
                self.node.failures.push(ValueFailure { error: error.into(), location });
                Recipe::Failed
            }
        };
        Handle::new(self.push(value_record::<T>(recipe, location)))
    }

    /// Binds what `factory` builds, with `Auto` scope. `factory` is a closure whose parameters are
    /// injection points ([`Factory`]), and the output of its future is the key. `#[module]` writes
    /// it for `with = closure`, and for a bare closure, in `providers`.
    ///
    /// For a provider `Auto` behaves as a singleton, so what it builds is what
    /// [`singleton`](Self::singleton) builds. What differs is the report: one that reads execution
    /// data is refused as [`WiringError::ScopeViolation`](crate::WiringError::ScopeViolation)
    /// with a hint naming `with(execution)`.
    #[track_caller]
    pub fn with<Args, F>(&mut self, factory: F) -> Handle<'_, F::Output, Binding<Auto, Open>>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        let ctor = erase_factory::<Args, F>(factory);
        Handle::new(self.push(factory_record::<Auto, F::Output>(ctor, dependencies, location)))
    }

    /// [`with`](Self::with) for a factory returning a `Result`; the `Ok` type is the key and an
    /// `Err` fails the construction as [`try_singleton`](Self::try_singleton)'s does.
    #[track_caller]
    pub fn try_with<Args, F, T, E>(&mut self, factory: F) -> Handle<'_, T, Binding<Auto, Open>>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        let ctor = erase_try_factory::<Args, F, T, E>(factory);
        Handle::new(self.push(factory_record::<Auto, T>(ctor, dependencies, location)))
    }

    /// Binds a singleton built by `factory`, a closure whose parameters are injection points
    /// ([`Factory`]); the output of its future is the key. Built once during `connect`, after
    /// everything it reads. A factory reading execution data is refused at `wire()` as
    /// [`WiringError::ScopeViolation`](crate::WiringError::ScopeViolation).
    #[track_caller]
    pub fn singleton<Args, F>(&mut self, factory: F) -> Handle<'_, F::Output, Binding<Singleton, Open>>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        let ctor = erase_factory::<Args, F>(factory);
        Handle::new(self.push(factory_record::<Singleton, F::Output>(ctor, dependencies, location)))
    }

    /// Binds a singleton whose factory returns a `Result`; the `Ok` type is the key and an `Err`
    /// fails `connect` as [`ConnectError::Construct`](crate::ConnectError::Construct) with
    /// `FailureReason::Errored`, the error redacted.
    #[track_caller]
    pub fn try_singleton<Args, F, T, E>(&mut self, factory: F) -> Handle<'_, T, Binding<Singleton, Open>>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        let ctor = erase_try_factory::<Args, F, T, E>(factory);
        Handle::new(self.push(factory_record::<Singleton, T>(ctor, dependencies, location)))
    }

    /// Binds what `factory` builds once per execution, shared by every reader inside that
    /// execution. A read outside an execution fails with `LookupError::ExecutionRequired`, and
    /// a singleton reading it is refused at `wire()`. The handle has no hooks or readiness check.
    #[track_caller]
    pub fn execution<Args, F>(&mut self, factory: F) -> Handle<'_, F::Output, Binding<PerExecution, Open>>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        let ctor = erase_factory::<Args, F>(factory);
        Handle::new(self.push(factory_record::<PerExecution, F::Output>(ctor, dependencies, location)))
    }

    /// Binds an execution-scoped binding whose factory returns a `Result`. An `Err` fails the read
    /// as `LookupError::Construct` with `FailureReason::Errored`, and every later read in that
    /// execution receives the same error without a second build.
    #[track_caller]
    pub fn try_execution<Args, F, T, E>(&mut self, factory: F) -> Handle<'_, T, Binding<PerExecution, Open>>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        let ctor = erase_try_factory::<Args, F, T, E>(factory);
        Handle::new(self.push(factory_record::<PerExecution, T>(ctor, dependencies, location)))
    }

    /// Binds what `factory` builds anew for every injection point that reads it. A transient that
    /// reads execution data passes that need to its readers. The handle has no hooks or readiness
    /// check.
    #[track_caller]
    pub fn transient<Args, F>(&mut self, factory: F) -> Handle<'_, F::Output, Binding<Transient, Open>>
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        let ctor = erase_factory::<Args, F>(factory);
        Handle::new(self.push(factory_record::<Transient, F::Output>(ctor, dependencies, location)))
    }

    /// [`transient`](Self::transient) for a factory returning a `Result`. An `Err` fails that read
    /// as `LookupError::Construct` with `FailureReason::Errored`.
    #[track_caller]
    pub fn try_transient<Args, F, T, E>(&mut self, factory: F) -> Handle<'_, T, Binding<Transient, Open>>
    where
        F: Factory<Args, Output = Result<T, E>>,
        T: Send + Sync + 'static,
        E: Into<BoxError> + Send + 'static,
    {
        let location = Location::caller();
        let dependencies = factory_dependencies::<Args, F>();
        let ctor = erase_try_factory::<Args, F, T, E>(factory);
        Handle::new(self.push(factory_record::<Transient, T>(ctor, dependencies, location)))
    }

    /// A builder adding contributions to the collection `U`, which gathers them from every module
    /// and is read as [`Many<U>`](crate::Many). Under a role key a mounted handler's transport
    /// reads, or one any module contributes to through [`enhancer`](Self::enhancer), each is an
    /// enhancer; otherwise each is a provider contribution, `Auto` meaning singleton. See
    /// [`Contribute`].
    pub fn contribute<U: ?Sized + Send + Sync + 'static>(&mut self) -> Contribute<'_, U> {
        Contribute::new(&mut *self.node)
    }

    /// Global enhancers: contributions to the role key `R`, such as `AnyGuard<Http>`, through the
    /// builder [`contribute`](Self::contribute) returns, marked so that it has no `qualified`.
    /// Every handler of `R`'s transport runs them. Global guards and interceptors run before the
    /// controller's and the method's, in collection order. Global error handlers are offered an
    /// error after the method's and the controller's, the last contributed first. An `Auto`
    /// enhancer is a singleton when nothing below it needs an execution and is built per call
    /// otherwise.
    ///
    /// A contribution through `contribute` under a role key a mounted handler's transport reads
    /// is an enhancer too. This entry is what marks a role key no mounted handler reads: through
    /// `contribute` its contributions stay providers, and an `Auto` one that needs an execution is
    /// refused as a singleton.
    ///
    /// ```
    /// # use std::sync::Arc;
    /// # use ulo::{injectable, AnyGuard, AnyInterceptor, BoxError, Guard, Interceptor, ModuleDef, Next, Transport};
    /// # use ulo_http::{Http, HttpCx};
    /// # use ulo_rpc::{Rpc, RpcCx};
    /// # #[injectable] struct AuthGuard;
    /// # impl Guard<Http> for AuthGuard { async fn can_activate(&self, _: &HttpCx) -> Result<bool, BoxError> { Ok(true) } }
    /// # #[derive(Default)] struct Tracing;
    /// # impl Interceptor<Rpc> for Tracing {
    /// #     async fn intercept(&self, _: &RpcCx, next: Next<'_, Rpc>) -> Result<<Rpc as Transport>::Reply, BoxError> { next.run().await }
    /// # }
    /// # fn f(m: &mut ModuleDef<'_>) {
    /// m.enhancer::<AnyGuard<Http>>().provide::<AuthGuard>(|a| a);
    /// m.enhancer::<AnyInterceptor<Rpc>>().value(Arc::new(Tracing::default()));
    /// # }
    /// ```
    pub fn enhancer<R: Role + ?Sized>(&mut self) -> Contribute<'_, R, (), Enhancer> {
        Contribute::for_role(&mut *self.node)
    }

    /// A builder for the key `T @ Q` as a second name for an existing binding of `T`, whose
    /// qualifier [`Alias::of`] names. See [`Alias`].
    pub fn alias<T: ?Sized + Send + Sync + 'static, Q: 'static>(&mut self) -> Alias<'_, T, Q> {
        Alias::new(&mut *self.node)
    }

    /// A builder declaring `T` as an execution input, a value a transport seeds on each of its
    /// executions; [`Input::seeded_by`] names the transport. See [`Input`].
    pub fn input<T: Send + Sync + 'static>(&mut self) -> Input<'_, T> {
        Input::new(&mut *self.node)
    }

    /// A controller: a `Construct` type whose handlers `<C as Handlers>::mount` declares, written
    /// with `#[controller]` and a `#[handlers]` impl or by hand, implementing `Controller` and
    /// `Handlers` either way. With `Auto` scope it is built per call when anything below it needs
    /// an execution. `#[module]`'s `controllers` lowers to this, so a `#[controller]` type with no
    /// `#[handlers]` impl is refused at its entry there, the `C: Handlers` bound unmet.
    ///
    /// A type registered here and also as a provider anywhere in the graph, by `provide`, a
    /// factory, [`value`](Self::value) or a contribution that builds it, is refused by `wire()` as
    /// `WiringError::ControllerProvided`, naming both registrations. A
    /// [`Contribute::value`] holding one is not detected: it is already an `Arc` of the
    /// collection's type.
    ///
    /// The handle sets a runtime prefix for every route and gateway path of the controller,
    /// `m.controller::<GraphqlEndpoint>().at(config.path.clone())`; dropped, the controller has
    /// none.
    #[track_caller]
    pub fn controller<C: Handlers>(&mut self) -> ControllerHandle<'_> {
        self.push_controller::<C>(Arc::new(<C as Handlers>::mount), Location::caller())
    }

    /// A controller whose handlers `mount` declares in place of a `Handlers` impl, so they can
    /// read the module's own configuration: a route path, a pattern or a set of routes taken from
    /// the module value. `C` is any controller, a `#[controller]` type with or without a
    /// `#[handlers]` impl or a hand-written `Controller`, and a `Handlers` impl it has is not
    /// called for this registration.
    ///
    /// ```
    /// # use ulo::scope::Auto;
    /// # use ulo::{BoxError, Construct, ConstructError, Controller, Dependencies, HandlerSpec, ModuleDef, Resolver};
    /// # use ulo_http::{Http, HttpCx, HttpHandler, IntoReply, Method, Response};
    /// # struct Version;
    /// # impl Construct for Version {
    /// #     type Scope = Auto;
    /// #     fn dependencies(d: &mut Dependencies) { d.mark::<Self>(); }
    /// #     async fn construct(_: &Resolver<'_>) -> Result<Self, ConstructError> { Ok(Version) }
    /// # }
    /// # impl Controller for Version {}
    /// # async fn version(cx: HttpCx) -> Result<Response, BoxError> { Ok("1.4.0".into_reply(&cx)?) }
    /// # fn f(m: &mut ModuleDef<'_>, path: String) {
    /// m.controller_with::<Version>(move |mount| {
    ///     let handler = HttpHandler::new(Method::GET, version);
    ///     mount.handler(HandlerSpec::<Http, _>::new("version", handler).route(path.clone()));
    /// });
    /// # }
    /// ```
    ///
    /// The closure runs when the graph is wired, not here, and is `Fn` so the core can run it
    /// again; it reads only what it captured. Two registrations of one controller type, in two
    /// modules, may mount different handlers, and the reports and each handler's
    /// [`HandlerInfo`](crate::HandlerInfo) name the registration's module beside the controller
    /// type. A closure that mounts nothing registers a controller with no handler. The handle and
    /// the provider refusal are those of [`controller`](Self::controller).
    #[track_caller]
    pub fn controller_with<C: Controller>(
        &mut self,
        mount: impl Fn(&mut Mount<'_>) + Send + Sync + 'static,
    ) -> ControllerHandle<'_> {
        self.push_controller::<C>(Arc::new(mount), Location::caller())
    }

    fn push_controller<C: Controller>(&mut self, mount: MountFn, location: &'static Location<'static>) -> ControllerHandle<'_> {
        let mut dependencies = Dependencies::default();
        C::dependencies(&mut dependencies);
        let mut record = construct_record::<C>(Recipe::Construct(erase_construct::<C>()), dependencies, location);
        record.construct_bound = C::CONSTRUCT_TIMEOUT;
        record.controller = true;
        let binding = self.node.bindings.len();
        self.node.bindings.push(record);
        self.node.controllers.push(ControllerRecord { binding, mount, prefix: None });
        let index = self.node.controllers.len() - 1;
        ControllerHandle { record: &mut self.node.controllers[index] }
    }

    /// Marks this module as the inner module of a `Keyed<Q, M>`. A `Keyed` around another calls
    /// this from the outside in, so a second call is a nested key: the first call's qualifier is
    /// the one the identity carries, and the last one's the one the exports leave under.
    pub(crate) fn keyed_by(&mut self, qualifier: Qualifier) {
        if let Some(earlier) = self.node.keyed {
            let outer = self.node.nested_keyed.map_or(earlier, |(outer, _)| outer);
            self.node.nested_keyed = Some((outer, qualifier));
        }
        self.node.keyed = Some(qualifier);
    }

    /// The qualifier of the nearest keyed module on the path from this one upward: this module's
    /// own `Module::keyed::<Q>()` when it is keyed, else the nearest keyed ancestor that imports
    /// it, directly or through others. `None` when neither is keyed. A store inside an application
    /// module keyed `Primary` reads `Primary`, and a store keyed on its own reads its own key before
    /// any ancestor's.
    ///
    /// The name is a [`TypeName`]: `{}` prints it short and `{:#}` in full, and
    /// [`TypeName::colliding`] over every qualifier a report prints decides which are written in
    /// full. The qualifier is set before this module's `register` runs, so a module can name what
    /// it contributes after its instance, as a store's health check does.
    ///
    /// A module reached by several importers is registered once, under the path that reached it
    /// first, so the ancestor it reads is that path's. Two importers keyed differently importing
    /// an equal module give one instance, not two. The modules of an import cycle are each other's
    /// importers and follow the same rule: the member the walk enters first reads the path into the
    /// cycle, and a member reached through a keyed member reads that member's key. A member reads
    /// its qualifier before its imports are known, so the rule cannot take the rest of the cycle
    /// into account.
    ///
    /// The path of a module given to [`AppHandle::load`](crate::AppHandle::load) starts at that
    /// module: it has no importer and reads only its own key, and the modules it brings read the
    /// nearest keyed one from it down.
    pub fn qualifier(&self) -> Option<TypeName> {
        self.node.keyed.or(self.node.inherited_keyed).map(|qualifier| TypeName::from_parts(qualifier.id, qualifier.name))
    }

    fn push(&mut self, record: BindingRecord) -> &mut BindingRecord {
        let index = self.node.bindings.len();
        self.node.bindings.push(record);
        &mut self.node.bindings[index]
    }

    fn push_export(&mut self, key: Key, reexport: bool, location: &'static Location<'static>) {
        self.node.exports.push(ExportRecord { key, reexport, location });
    }

    fn push_hook(
        &mut self,
        kind: HookKind,
        run: HookFn,
        dependencies: Dependencies,
        location: &'static Location<'static>,
    ) -> ModuleHook<'_> {
        self.node.hooks.push(HookRecord { kind, bound: Bound::Default, bound_at: None, run, dependencies, location });
        ModuleHook::new(&mut *self.node)
    }

    /// A generic value is recognized as a secret only by a downcast to a type named here, a
    /// `Secret<String>` or a `Secret<&'static str>`; any other `Secret<T>` bound by value is
    /// registered with `m.secret(..)`.
    fn register_secret(&mut self, value: &dyn Any) {
        if let Some(secret) = value.downcast_ref::<Secret<String>>() {
            self.node.secrets.push(secret.expose().clone());
        } else if let Some(secret) = value.downcast_ref::<Secret<&'static str>>() {
            self.node.secrets.push((*secret.expose()).to_owned());
        }
    }
}

/// A binding built by `T::construct` or by a factory standing in for it: `T::Scope` and
/// `T::hooks` either way.
fn construct_record<T: Construct>(recipe: Recipe, dependencies: Dependencies, location: &'static Location<'static>) -> BindingRecord {
    let kind = <T::Scope as Scope>::KIND;
    let mut record = BindingRecord::new(Key::of::<T, ()>(), TypeName::of::<T>(), BindingKind::Single, kind, recipe, dependencies, location);
    record.hooks = erase_trait_hooks::<T>(location);
    record.constructs = true;
    record.controller_type = crate::construct::marked_controller::<T>().then(TypeName::of::<T>);
    record
}

fn factory_record<S: Scope, T: 'static>(
    ctor: crate::binding::ErasedCtor,
    dependencies: Dependencies,
    location: &'static Location<'static>,
) -> BindingRecord {
    BindingRecord::new(Key::of::<T, ()>(), TypeName::of::<T>(), BindingKind::Single, S::KIND, Recipe::Factory(ctor), dependencies, location)
}

fn value_record<T: 'static>(recipe: Recipe, location: &'static Location<'static>) -> BindingRecord {
    BindingRecord::new(
        Key::of::<T, ()>(),
        TypeName::of::<T>(),
        BindingKind::Single,
        ScopeKind::Singleton,
        recipe,
        Dependencies::default(),
        location,
    )
}

fn factory_dependencies<Args, F: Factory<Args>>() -> Dependencies {
    let mut dependencies = Dependencies::default();
    <F as Factory<Args>>::dependencies(&mut dependencies);
    dependencies
}

fn dependencies_of<Args, F: Factory<Args>>(_factory: &F) -> Dependencies {
    factory_dependencies::<Args, F>()
}

fn shutdown_dependencies<Args, F: ShutdownFactory<Args>>() -> Dependencies {
    let mut dependencies = Dependencies::default();
    <F as ShutdownFactory<Args>>::dependencies(&mut dependencies);
    dependencies
}

/// What [`ModuleDef::on_init`] and the other module hooks return: the hook's bound, written once
/// with [`timeout`](Self::timeout) or [`unbounded`](Self::unbounded), or left at `Default`
/// when the handle is dropped: the builder's `hook_timeout` on an app with a [`Timer`](crate::Timer),
/// no bound on one without. `B` is [`Open`] until a bound is written and
/// [`Set`] after, where neither method exists.
pub struct ModuleHook<'m, B = Open> {
    node: &'m mut ModuleNode,
    _b: PhantomData<B>,
}

impl<'m> ModuleHook<'m, Open> {
    pub(crate) fn new(node: &'m mut ModuleNode) -> Self {
        ModuleHook { node, _b: PhantomData }
    }

    /// Bounds the hook to `d`. Needs a [`Timer`](crate::Timer): on an app with none, `wire()`
    /// refuses it as [`WiringError::BoundWithoutTimer`](crate::WiringError::BoundWithoutTimer)
    /// naming this call. A zero duration is refused as
    /// [`WiringError::ZeroBound`](crate::WiringError::ZeroBound).
    #[track_caller]
    pub fn timeout(self, d: Duration) -> ModuleHook<'m, Set> {
        self.write(Bound::After(d), Location::caller())
    }

    /// Removes the hook's bound, the builder's default included. A shutdown-side hook left
    /// unbounded is still cut off by the builder's `shutdown_timeout` when one is set.
    #[track_caller]
    pub fn unbounded(self) -> ModuleHook<'m, Set> {
        self.write(Bound::Unbounded, Location::caller())
    }

    fn write(self, bound: Bound, at: &'static Location<'static>) -> ModuleHook<'m, Set> {
        if let Some(hook) = self.node.hooks.last_mut() {
            hook.bound = bound;
            hook.bound_at = Some(at);
        }
        ModuleHook { node: self.node, _b: PhantomData }
    }
}

/// One module as `register` left it: everything the graph needs to deduplicate, order, check
/// and freeze it.
pub(crate) struct ModuleNode {
    pub(crate) identity: ModuleIdentity,
    pub(crate) global: bool,
    /// Set inside `Keyed<Q, M>`: unqualified exports leave the boundary as `T @ Q`.
    pub(crate) keyed: Option<Qualifier>,
    /// `(outer, inner)` for a `Keyed` around another `Keyed`, which `wire()` refuses: the identity
    /// carries `outer` and the exports `inner`.
    pub(crate) nested_keyed: Option<(Qualifier, Qualifier)>,
    /// The nearest keyed ancestor on the import path that first reached this module, for
    /// `ModuleDef::qualifier`. It changes no export.
    pub(crate) inherited_keyed: Option<Qualifier>,
    /// Queued by `import` and registered by the graph after `register` returns, in the order
    /// written; the order is part of collection order.
    pub(crate) imports: Vec<ImportRecord>,
    /// Declaration order is the tie-break inside a module.
    pub(crate) bindings: Vec<BindingRecord>,
    /// Indices into `bindings` of the contributions written through `ModuleDef::enhancer`, in
    /// ascending order. Freezing gives them `Role::Enhancer`, and their key's type marks every
    /// contribution under it as an enhancer.
    pub(crate) enhancers: Vec<usize>,
    pub(crate) exports: Vec<ExportRecord>,
    pub(crate) controllers: Vec<ControllerRecord>,
    pub(crate) inputs: Vec<InputRecord>,
    /// The module's own hooks, run after those of its providers.
    pub(crate) hooks: Vec<HookRecord>,
    pub(crate) meta: MetaMap,
    pub(crate) secrets: Vec<String>,
    /// `try_value` errors, redacted when `wire()` reports them.
    pub(crate) failures: Vec<ValueFailure>,
    /// `Module::settings` of the registration that claimed the identity.
    pub(crate) settings: ModuleSettings,
    /// Where that registration was reached.
    pub(crate) site: Site,
}

impl ModuleNode {
    pub(crate) fn new(identity: ModuleIdentity) -> Self {
        ModuleNode {
            identity,
            global: false,
            keyed: None,
            nested_keyed: None,
            inherited_keyed: None,
            imports: Vec::new(),
            bindings: Vec::new(),
            enhancers: Vec::new(),
            exports: Vec::new(),
            controllers: Vec::new(),
            inputs: Vec::new(),
            hooks: Vec::new(),
            meta: MetaMap::default(),
            secrets: Vec::new(),
            failures: Vec::new(),
            settings: ModuleSettings::new(),
            site: Site::Root,
        }
    }
}

pub(crate) struct ImportRecord {
    pub(crate) module: Box<dyn Module>,
    pub(crate) at: &'static Location<'static>,
}

pub(crate) struct ExportRecord {
    /// As written inside the module; a keyed module requalifies an unqualified key at freeze.
    pub(crate) key: Key,
    pub(crate) reexport: bool,
    pub(crate) location: &'static Location<'static>,
}

pub(crate) struct InputRecord {
    pub(crate) key: Key,
    pub(crate) seeder: TypeName,
    pub(crate) location: &'static Location<'static>,
}

pub(crate) struct ValueFailure {
    pub(crate) error: BoxError,
    pub(crate) location: &'static Location<'static>,
}
