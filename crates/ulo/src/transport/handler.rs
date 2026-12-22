use std::borrow::Cow;

use crate::dependency::Dependencies;
use crate::key::KeyName;
use crate::module::{ModuleIdentity, ModuleName};
use crate::transport::Transport;
use crate::transport::enhancer::EnhancerSpec;
use crate::transport::metadata::{MetaTier, Metadata};

/// One handler of transport `T`, as a transport's attribute or a hand-written mount declares it
/// to [`Mount::handler`](crate::Mount::handler).
///
/// `H` is the transport's own handler value, which its server reads back from
/// [`MountedHandler::handler`](crate::MountedHandler::handler) when it prepares and binds:
/// `ulo_http::HttpHandler` for HTTP. The two [`EnhancerSpec`] tiers default to empty, the
/// metadata to none, the route to none, the shape to [`Shape::Unary`] and the dependencies to
/// none.
///
/// `dependencies` lists what the handler's parameters read from the container, filled from each
/// parameter's `FromCall::dependencies`. The wiring pass adds those reads to its roots as it adds
/// an enhancer closure's, so a handler reading `Dep<RequestHead>` on an RPC controller, or a
/// `Dep<Foo>` its module cannot see, fails at `wire()` rather than at the first call.
///
/// A spec written by hand, in a [`Handlers::mount`](crate::Handlers::mount) or a
/// [`ModuleDef::controller_with`](crate::ModuleDef::controller_with) closure, gives up what a
/// transport's attribute checks at compile time or fills in from the signature, and states it
/// itself where it can:
///
/// | The attribute | Written by hand |
/// | --- | --- |
/// | declares each parameter's container reads, named after the parameter | [`dependencies`](Self::dependencies), with [`Dependencies::handler_param`] or [`Dependencies::param`]; a read left out is checked at the first call |
/// | refuses two parameters that each consume the body, at compile time, naming both | a second body read fails that call |
/// | refuses a `#[meta(..)]` value of another transport, at compile time | nothing reads such a value; see [`meta`](Self::meta) |
/// | converts a returned error through `CallError` when it classifies itself | the call converts it, or it renders as an internal error |
/// | builds a controller-level `value = ..` enhancer once for every handler | the mount builds it once into an `Arc` and passes a clone to each spec |
///
/// Each transport's handler value states the checks of its own the hand path gives up.
pub struct HandlerSpec<T: Transport, H> {
    pub(crate) name: &'static str,
    pub(crate) handler: H,
    pub(crate) controller: EnhancerSpec<T>,
    pub(crate) method: EnhancerSpec<T>,
    pub(crate) meta: Metadata,
    pub(crate) route: Option<Cow<'static, str>>,
    pub(crate) shape: Shape,
    pub(crate) dependencies: Dependencies,
}

impl<T: Transport, H: Send + Sync + 'static> HandlerSpec<T, H> {
    /// A spec named `name` around the transport's handler value. `name` is the method's
    /// identifier without `r#`, as reports and [`HandlerInfo::name`] print it.
    pub fn new(name: &'static str, handler: H) -> Self {
        HandlerSpec {
            name,
            handler,
            controller: EnhancerSpec::new(),
            method: EnhancerSpec::new(),
            meta: Metadata::new(),
            route: None,
            shape: Shape::default(),
            dependencies: Dependencies::default(),
        }
    }

    /// The controller-level enhancers that apply to this handler.
    pub fn controller(mut self, spec: EnhancerSpec<T>) -> Self {
        self.controller = spec;
        self
    }

    /// The handler's own enhancers.
    pub fn method(mut self, spec: EnhancerSpec<T>) -> Self {
        self.method = spec;
        self
    }

    /// The handler's declared metadata, both tiers, as [`HandlerInfo::meta`] reads it.
    ///
    /// A transport's `#[meta(..)]` refuses, at compile time, a value whose
    /// [`TransportMetadata`](crate::TransportMetadata) names another transport than the handler's.
    /// A spec written by hand has no such check: `Metadata` holds values of any type, so another
    /// transport's value, HTTP's `Timeout` on an RPC handler, compiles and is read by nothing.
    pub fn meta(mut self, meta: Metadata) -> Self {
        self.meta = meta;
        self
    }

    /// The route, pattern, gRPC path or event this handler answers, as the transport writes it.
    /// A `Cow`, so a path can be built at runtime.
    pub fn route(mut self, route: impl Into<Cow<'static, str>>) -> Self {
        self.route = Some(route.into());
        self
    }

    /// The call shape the handler's signature declares; [`Shape::Unary`] unless set.
    pub fn shape(mut self, shape: Shape) -> Self {
        self.shape = shape;
        self
    }

    /// What the call reads from the container, for the wiring pass. A handler written by hand
    /// declares here every read its call makes, a parameter's through
    /// [`Dependencies::handler_param`] or [`Dependencies::param`], and `wire()` then checks each
    /// read as it checks a constructor's: a key no module binds, one the controller's module
    /// cannot see, an execution input its transport does not seed.
    ///
    /// A read the call makes and the spec does not declare is not refused: a handler may look
    /// anything up through its `ExecutionRef`, its controller among them. Undeclared, the
    /// missing-binding and visibility checks move from `wire()` to the first call that makes the
    /// read, which fails with the lookup's error.
    pub fn dependencies(mut self, dependencies: Dependencies) -> Self {
        self.dependencies = dependencies;
        self
    }
}

/// The call shape a handler's signature declares: a streamed request comes from an inbound-stream
/// parameter, a streamed reply from a stream return. A transport's attribute sets it, and
/// [`HandlerInfo::shape`] reports it.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Shape {
    /// One request, one reply.
    #[default]
    Unary,
    /// One request, a streamed reply.
    ServerStreaming,
    /// A streamed request, one reply.
    ClientStreaming,
    /// A streamed request and a streamed reply.
    Bidi,
}

/// A mounted handler as an enhancer and a report read it: its transport key, controller, module,
/// name, request method, route, shape and declared metadata.
///
/// `dispatch` sets it on the execution before the first guard runs, so a guard reads
/// `cx.exec().handler()`. [`App::handlers`](crate::App::handlers) lists every one once `wire()`
/// returns, with no singleton built, and [`AppHandle::handlers`](crate::AppHandle::handlers) from
/// `connect()` on, for routes dumps, permission reports and generated documentation.
pub struct HandlerInfo {
    pub(crate) transport: &'static str,
    pub(crate) controller: KeyName,
    pub(crate) name: &'static str,
    pub(crate) request_method: Option<Box<str>>,
    pub(crate) route: Option<Cow<'static, str>>,
    pub(crate) prefix: Option<Cow<'static, str>>,
    pub(crate) shape: Shape,
    pub(crate) meta: Metadata,
    pub(crate) module: ModuleIdentity,
    pub(crate) module_name: ModuleName,
}

impl HandlerInfo {
    /// The transport's key, `Transport::KEY`.
    pub fn transport(&self) -> &'static str {
        self.transport
    }

    /// The key of the handler's controller, as reports print it.
    pub fn controller(&self) -> KeyName {
        self.controller
    }

    /// The handler's method name, without `r#`.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The request method the handler answers, `GET` or `POST`, as its transport's
    /// [`Transport::request_method`] reads it; `None` on a transport that routes by a pattern, a
    /// gRPC path or an event alone. With [`route`](Self::route) and [`prefix`](Self::prefix) it
    /// names one HTTP operation.
    pub fn request_method(&self) -> Option<&str> {
        self.request_method.as_deref()
    }

    /// The identity of the module the handler's controller is registered in, which a report
    /// filtering by module compares with `ModuleIdentity::of_type::<M>()` or `of_value(&config)`.
    pub fn module(&self) -> &ModuleIdentity {
        &self.module
    }

    /// That module as errors and reports print it.
    pub fn module_name(&self) -> &ModuleName {
        &self.module_name
    }

    /// The route, pattern, gRPC path or event as the handler's attribute wrote it, without the
    /// controller's prefix.
    pub fn route(&self) -> Option<&str> {
        self.route.as_deref()
    }

    /// The prefix [`ControllerHandle::at`](crate::ControllerHandle::at) set on the controller,
    /// which a transport whose [`Transport::READS_PREFIX`] is `true` joins to the handler's route
    /// or gateway path; `None` without one.
    pub fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }

    /// The call shape the handler's signature declares.
    pub fn shape(&self) -> Shape {
        self.shape
    }

    /// Every value declared with `#[meta(..)]`, at both tiers.
    pub fn metadata(&self) -> &Metadata {
        &self.meta
    }

    /// The method's declaration of `T` if there is one, otherwise the controller's: the most
    /// specific declaration wins.
    pub fn meta<T: 'static>(&self) -> Option<&T> {
        self.meta.get::<T>()
    }

    /// Both tiers' declarations of `T`, the method's first.
    pub fn meta_all<T: 'static>(&self) -> impl Iterator<Item = &T> + '_ {
        self.meta.get_all::<T>()
    }

    /// Every declaration, as (type name, tier).
    pub fn entries(&self) -> impl Iterator<Item = (&'static str, MetaTier)> + '_ {
        self.meta.entries()
    }
}
