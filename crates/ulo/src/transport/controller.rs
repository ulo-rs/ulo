use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::collections::HashSet;
use std::panic::Location;
use std::sync::Arc;

use crate::construct::Construct;
use crate::dependency::Dependencies;
use crate::graph::{BindingId, ModuleId};
use crate::key::{Key, KeyName};
use crate::module::handle::ModuleRef;
use crate::module::{ModuleIdentity, ModuleName};
use crate::scope::ScopeKind;
use crate::transport::enhancer::{ClosureId, EnhancerSpec};
use crate::transport::handler::{HandlerInfo, HandlerSpec, Shape};
use crate::transport::inputs::Inputs;
use crate::transport::metadata::Metadata;
use crate::transport::{AnyErrorHandler, AnyGuard, AnyInterceptor, Transport};
use crate::type_name::TypeName;

/// The mark of a controller: a [`Construct`] type a transport reaches through the handlers its
/// registration mounts, one per HTTP route, message pattern, gRPC method or WebSocket event.
///
/// The trait has no methods. A registration mounts [`Handlers::mount`], or the closure passed to
/// [`ModuleDef::controller_with`](crate::ModuleDef::controller_with), and `Handlers: Controller`.
///
/// The trait is what makes a type a controller. `#[handlers]` refuses a type that does not
/// implement it, and a controller bound as a provider is refused: by `#[module]`'s `providers` at
/// compile time, and by `wire()` for a provider registration of a type the graph also registers
/// as a controller, or whose `Construct::dependencies` records it with
/// [`Dependencies::mark`](crate::Dependencies::mark)
/// ([`WiringError::ControllerProvided`](crate::WiringError::ControllerProvided)). Neither
/// `wire()` check sees a type the graph never registers as a controller when it is bound by
/// value, by a factory closure or through a `Construct` impl that does not mark it; a
/// contribution by value of an `Arc<dyn K>`, whose record names the collection's type alone; or
/// a generic type whose `Controller` impl covers some instantiations only, which the macros'
/// probe reads as unmarked where the type is generic.
///
/// `#[controller]` writes the impl. A controller written by hand implements `Construct` and this
/// trait, and calls `d.mark::<Self>()` in its `dependencies`. Its handlers are mounted by its
/// [`Handlers`] impl, which [`ModuleDef::controller`](crate::ModuleDef::controller) and
/// `#[module]`'s `controllers` require, or by the closure a module passes to
/// [`ModuleDef::controller_with`](crate::ModuleDef::controller_with), which requires none.
///
/// A controller takes part in the container like any binding. With `Auto` scope it is a
/// singleton if nothing below it needs an execution and is built per call otherwise.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a controller",
    label = "a controller is declared with `#[controller]`",
    note = "write `#[controller]` on `{Self}`, in place of `#[injectable]` where that is written: `#[injectable]` declares a \
            type the container injects into others, and a controller is reached through its transport; a controller \
            written by hand implements `ulo::Controller` as its mark and declares its handlers in `ulo::Handlers::mount`"
)]
pub trait Controller: Construct {}

/// The handlers of a controller, which [`ModuleDef::controller`](crate::ModuleDef::controller) and
/// `#[module]`'s `controllers` mount: a type registered there implements it, and through it
/// [`Controller`].
///
/// `#[handlers]` writes the impl, whose `mount` declares each handler of the impl block. A
/// controller that mounts its handlers by hand, a WebSocket gateway implementing `Gateway` among
/// them, implements it itself, `<Self as Gateway>::mount(m)` for a gateway; each handler is one
/// [`Mount::handler`] call with the transport's own handler value.
///
/// A `#[controller]` type with no `Handlers` impl compiles, and is refused where a module lists it
/// under `controllers` or passes it to `ModuleDef::controller`: registering a controller there
/// with nothing to mount is the mistake. `ModuleDef::controller_with` takes the mount as a
/// closure and needs no `Handlers` impl.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a controller with handlers",
    label = "a controller is declared with `#[controller]`, and its handlers with `#[handlers]`",
    note = "`#[handlers]` on the impl block holding `{Self}`'s handlers writes its `Handlers` impl, and `#[controller]` on \
            `{Self}`, in place of `#[injectable]` where that is written, its `Controller` mark; a controller written by \
            hand implements both, declaring its handlers in `ulo::Handlers::mount`, or a module mounts its handlers \
            with `m.controller_with::<{Self}>(|mount| ..)`"
)]
pub trait Handlers: Controller {
    /// Declares every handler of this controller on `m`. `wire()` calls it once per registration
    /// of the controller, before anything is built.
    fn mount(m: &mut Mount<'_>);
}

/// The registrar a controller declares its handlers on, handed to [`Handlers::mount`] and to a
/// [`ModuleDef::controller_with`](crate::ModuleDef::controller_with) closure.
///
/// `wire()` runs each controller's mount before it builds anything, so the wiring pass knows every
/// handler's transport, enhancers and parameter reads and checks them before the first call.
pub struct Mount<'a> {
    pub(crate) handlers: &'a mut Vec<HandlerDecl>,
    /// The `K`s [`once`](Self::once) has run for during this controller's mount.
    pub(crate) once: HashSet<TypeId>,
    /// What [`served_by`](Self::served_by) declared, by the transport of the handlers it covers,
    /// applied to those handlers once the controller's mount returns.
    pub(crate) served: Vec<(TypeName, Served)>,
}

impl<'a> Mount<'a> {
    pub(crate) fn new(handlers: &'a mut Vec<HandlerDecl>) -> Self {
        Mount { handlers, once: HashSet::new(), served: Vec::new() }
    }

    /// Declares that this controller's handlers of transport `H` belong to a `T` controller and
    /// are served by a server whose transport is `S`. A handler under a transport no declaration
    /// names is served by a server of its own transport, so a gateway that also carries an HTTP
    /// route needs the HTTP server for that route.
    ///
    /// `listen()` refuses a controller no bound server serves, and reads this declaration to
    /// decide which server that is and which transport the refusal names: `ulo-ws` declares
    /// `served_by::<Ws, Ws, Http>()` and `served_by::<WsConnect, Ws, Http>()` for a gateway on the
    /// HTTP server's port, and the same with `Ws` as the server for one declared `port = own`, so
    /// the connect handler counts as the gateway's and
    /// [`AppBuilder::unserved::<Ws>()`](crate::AppBuilder::unserved) covers both. A later call for
    /// the same `H` replaces an earlier one.
    pub fn served_by<H: Transport, T: Transport, S: Transport>(&mut self) {
        self.declare_served::<H, T, S>(None);
    }

    /// [`served_by`](Self::served_by), with `hint` as the refusal's advice in place of "bind
    /// one": what serves these handlers, named by the crate that knows it, since the refusal is
    /// written where no transport crate is named. `ulo-ws` gives a gateway declared `port = own`
    /// "serve it with a standalone WebSocket server, `ulo_ws_hyper::Server`, or drop `port = own`
    /// to serve it on the HTTP server's port".
    pub fn served_by_with_hint<H: Transport, T: Transport, S: Transport>(&mut self, hint: &'static str) {
        self.declare_served::<H, T, S>(Some(hint));
    }

    fn declare_served<H: Transport, T: Transport, S: Transport>(&mut self, hint: Option<&'static str>) {
        let under = TypeName::of::<H>();
        let served = Served { transport: TypeName::of::<T>(), server: TypeName::of::<S>(), hint };
        match self.served.iter_mut().find(|(transport, _)| *transport == under) {
            Some((_, declared)) => *declared = served,
            None => self.served.push((under, served)),
        }
    }

    /// Declares one handler of transport `T`, described by its [`HandlerSpec`]. A transport's
    /// handler attribute writes this call; a hand-written mount writes it once per handler.
    ///
    /// It records the three role keys of `T`, whose contributions `wire()` treats as enhancers,
    /// and [`Transport::inputs`], which `wire()` calls once per transport type.
    pub fn handler<T: Transport, H: Send + Sync + 'static>(&mut self, spec: HandlerSpec<T, H>) {
        let HandlerSpec { name, handler, controller, method, meta, route, shape, dependencies } = spec;
        let mut enhancer_deps = Vec::new();
        controller.deps("controller", &mut enhancer_deps);
        method.deps("method", &mut enhancer_deps);
        self.handlers.push(HandlerDecl {
            transport: TypeName::of::<T>(),
            served: None,
            key: T::KEY,
            reads_prefix: T::READS_PREFIX,
            inputs: T::inputs,
            name,
            method: T::request_method(&handler).map(Box::from),
            role_keys: [Key::of::<AnyGuard<T>, ()>(), Key::of::<AnyInterceptor<T>, ()>(), Key::of::<AnyErrorHandler<T>, ()>()],
            enhancer_deps,
            dependencies: Arc::new(dependencies),
            route,
            shape,
            meta,
            specs: Arc::new(Tiers { controller, method }),
            handler: Arc::new(handler),
        });
    }

    /// Runs `f` the first time this controller's mount calls `once::<K>`, and never again during
    /// that mount. A WebSocket gateway's message handlers each call
    /// `m.once::<Self>(|m| <Self as GatewayConfig>::mount_gateway(m))`, so the gateway's connect
    /// handler mounts once whichever message handler mounts first.
    pub fn once<K: ?Sized + 'static>(&mut self, f: impl FnOnce(&mut Mount<'_>)) {
        if self.once.insert(TypeId::of::<K>()) {
            f(self);
        }
    }
}

/// A handler as a transport receives it when it prepares and binds: its name, its controller and
/// module, its enhancer tiers, its [`HandlerInfo`] and the transport's own handler value.
pub struct MountedHandler<T: Transport> {
    pub(crate) name: &'static str,
    pub(crate) controller: KeyName,
    pub(crate) module: ModuleRef,
    pub(crate) controller_spec: EnhancerSpec<T>,
    pub(crate) method_spec: EnhancerSpec<T>,
    pub(crate) info: Arc<HandlerInfo>,
    pub(crate) handler: Arc<dyn Any + Send + Sync>,
}

impl<T: Transport> MountedHandler<T> {
    /// The handler's method name, without `r#`.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The controller's key. A handler resolves its controller with `exec.get::<C>()` on an
    /// execution routed to [`module`](Self::module).
    pub fn controller(&self) -> KeyName {
        self.controller
    }

    /// The controller's module: open the call's execution here, or route an execution opened at
    /// the root here with `Execution::route_to`, so handlers and their per-execution services see
    /// what their module sees.
    pub fn module(&self) -> &ModuleRef {
        &self.module
    }

    /// What [`dispatch`](crate::dispatch) sets on the execution: route, prefix, shape and
    /// metadata.
    pub fn info(&self) -> &Arc<HandlerInfo> {
        &self.info
    }

    /// The value passed to [`HandlerSpec::new`], by its type; `None` when `H` is not its type.
    pub fn handler<H: 'static>(&self) -> Option<&H> {
        self.handler.downcast_ref::<H>()
    }
}

/// A server receives its handlers borrowed for the length of `prepare` and `bind` and keeps
/// clones to dispatch with while it serves.
impl<T: Transport> Clone for MountedHandler<T> {
    fn clone(&self) -> Self {
        MountedHandler {
            name: self.name,
            controller: self.controller,
            module: self.module.clone(),
            controller_spec: self.controller_spec.clone(),
            method_spec: self.method_spec.clone(),
            info: Arc::clone(&self.info),
            handler: Arc::clone(&self.handler),
        }
    }
}

/// What [`ModuleDef::controller`](crate::ModuleDef::controller) returns: the controller it
/// registered, whose routes and gateway paths take a runtime prefix.
pub struct ControllerHandle<'m> {
    pub(crate) record: &'m mut ControllerRecord,
}

impl ControllerHandle<'_> {
    /// Mounts every route and gateway path of this controller under `prefix`, which may be read
    /// from configuration at registration: a GraphQL endpoint mounted where the application says.
    /// The core stores it on each handler's [`HandlerInfo`]; the transport joins it to the route by
    /// its own path rules.
    ///
    /// Only a transport whose [`Transport::READS_PREFIX`] is `true` joins it, HTTP and WebSocket
    /// among the shipped ones, so `wire()` refuses a prefix on a controller none of whose
    /// handlers belongs to one: an RPC or gRPC controller, or one with no handler. The refusal
    /// names the line that called `at`.
    #[track_caller]
    pub fn at(self, prefix: impl Into<Cow<'static, str>>) {
        self.record.prefix = Some((prefix.into(), Location::caller()));
    }
}

/// What a controller registration mounts: `<C as Handlers>::mount` for `ModuleDef::controller`,
/// the registration's closure for `ModuleDef::controller_with`.
pub(crate) type MountFn = Arc<dyn Fn(&mut Mount<'_>) + Send + Sync>;

/// A controller as its module registered it: the binding, the mount the wiring pass calls, and
/// the prefix `.at(..)` set with where it was set.
#[derive(Clone)]
pub(crate) struct ControllerRecord {
    /// Index into the module node's `bindings`.
    pub(crate) binding: usize,
    pub(crate) mount: MountFn,
    pub(crate) prefix: Option<(Cow<'static, str>, &'static Location<'static>)>,
}

/// One handler as `Mount::handler` recorded it, erased over the transport. A clone shares the
/// tiers, the handler value and the parameter reads with the original.
#[derive(Clone)]
pub(crate) struct HandlerDecl {
    pub(crate) transport: TypeName,
    /// The controller's [`Mount::served_by`] declaration for this handler's transport, set once
    /// its mount returns.
    pub(crate) served: Option<Served>,
    /// `Transport::KEY`.
    pub(crate) key: &'static str,
    /// `Transport::READS_PREFIX`.
    pub(crate) reads_prefix: bool,
    /// `Transport::inputs`, which the freeze calls the first time a handler of this transport
    /// mounts.
    pub(crate) inputs: fn(&mut Inputs),
    pub(crate) name: &'static str,
    /// `Transport::request_method` of the handler value.
    pub(crate) method: Option<Box<str>>,
    /// `AnyGuard<T>`, `AnyInterceptor<T>`, `AnyErrorHandler<T>`: contributions under these keys
    /// are enhancers for the `Auto` rule, and the pipeline reads them through `entries`.
    pub(crate) role_keys: [Key; 3],
    /// What the wiring pass resolves for this handler's enhancers, beyond its controller.
    pub(crate) enhancer_deps: Vec<EnhancerDep>,
    /// What the handler's own parameters read from the container: roots of the wiring walk, as an
    /// enhancer closure's parameters are, and of the per-handler input check.
    pub(crate) dependencies: Arc<Dependencies>,
    pub(crate) route: Option<Cow<'static, str>>,
    pub(crate) shape: Shape,
    pub(crate) meta: Metadata,
    /// The two `EnhancerSpec<T>` tiers, controller then method.
    pub(crate) specs: Arc<dyn Any + Send + Sync>,
    pub(crate) handler: Arc<dyn Any + Send + Sync>,
}

/// Which transport a handler's controller is, for the refusal and the opt-out, and the transport of
/// the server that serves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Served {
    pub(crate) transport: TypeName,
    pub(crate) server: TypeName,
    /// The refusal's advice in place of "bind one", from `Mount::served_by_with_hint`.
    pub(crate) hint: Option<&'static str>,
}

impl HandlerDecl {
    /// What serves this handler: its controller's declaration for its transport, or its own
    /// transport's server.
    pub(crate) fn served(&self) -> Served {
        self.served.unwrap_or(Served { transport: self.transport, server: self.transport, hint: None })
    }
}

#[derive(Clone)]
pub(crate) enum EnhancerDep {
    /// A by-type declaration: the enhancer's own key.
    Type(Key),
    Closure(ClosureDep),
}

/// A closure declaration as the wiring pass reads it: what its parameters read, the scope it
/// declares, and where a report finds it.
#[derive(Clone)]
pub(crate) struct ClosureDep {
    /// The key `Graph::closures` records the decided scope under.
    pub(crate) id: ClosureId,
    pub(crate) scope: ScopeKind,
    pub(crate) dependencies: Arc<Dependencies>,
    /// `guard`, `interceptor` or `error handler`.
    pub(crate) role: &'static str,
    /// `controller` or `method`.
    pub(crate) tier: &'static str,
    /// From 1, among the tier's declarations of the role, every form counted.
    pub(crate) position: usize,
    pub(crate) location: &'static Location<'static>,
}

/// A handler in the frozen graph.
#[derive(Clone)]
pub(crate) struct HandlerRecord {
    pub(crate) controller: BindingId,
    pub(crate) module: ModuleId,
    pub(crate) decl: HandlerDecl,
    /// Built at freeze from the declaration, the controller's key, its `.at(..)` prefix and its
    /// module.
    pub(crate) info: Arc<HandlerInfo>,
}

/// The module a handler's controller is registered in, as [`HandlerRecord::new`] records it.
pub(crate) struct HandlerModule {
    pub(crate) id: ModuleId,
    pub(crate) identity: ModuleIdentity,
    pub(crate) name: ModuleName,
}

impl HandlerRecord {
    /// The record of `decl`, mounted by the controller `controller` in `module` under `prefix`.
    pub(crate) fn new(
        controller: BindingId,
        controller_key: KeyName,
        module: HandlerModule,
        prefix: Option<Cow<'static, str>>,
        decl: HandlerDecl,
    ) -> Self {
        let info = Arc::new(HandlerInfo {
            transport: decl.key,
            controller: controller_key,
            name: decl.name,
            request_method: decl.method.clone(),
            route: decl.route.clone(),
            prefix,
            shape: decl.shape,
            meta: decl.meta.clone(),
            module: module.identity,
            module_name: module.name,
        });
        let module = module.id;
        HandlerRecord { controller, module, decl, info }
    }

    /// The handlers of transport `T`, typed again, for `Server::prepare` and `Server::bind`.
    pub(crate) fn mounted<T: Transport>(&self, module: ModuleRef, controller: KeyName) -> Option<MountedHandler<T>> {
        let tiers = self.decl.specs.downcast_ref::<Tiers<T>>()?;
        Some(MountedHandler {
            name: self.decl.name,
            controller,
            module,
            controller_spec: tiers.controller.clone(),
            method_spec: tiers.method.clone(),
            info: Arc::clone(&self.info),
            handler: Arc::clone(&self.decl.handler),
        })
    }
}

/// What `HandlerDecl::specs` holds. Its `TypeId` names the transport, so a downcast to another
/// transport's tiers answers `None`.
struct Tiers<T: Transport> {
    controller: EnhancerSpec<T>,
    method: EnhancerSpec<T>,
}
