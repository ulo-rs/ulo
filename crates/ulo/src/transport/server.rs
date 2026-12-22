use std::any::TypeId;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::app::{App, AppHandle, Connected};
use crate::error::{PrepareEntry, PrepareError, RuntimeMissing};
use crate::graph::scopes::input_reads;
use crate::graph::{BindingId, Graph};
use crate::key::{BindingKind, Key};
use crate::module::handle::ModuleRef;
use crate::module::meta::Meta;
use crate::runtime::Runtime;
use crate::timer::{BoxError, BoxFuture, Timer};
use crate::transport::Transport;
use crate::transport::controller::{MountedHandler, Served};
use crate::type_name::TypeName;

/// A transport's server: handed to [`App::bind`], prepared and bound by `listen()`, driven by
/// `serve`, then drained and closed by the shutdown sequence.
///
/// A transport crate implements it; an application constructs one, `ulo_http_hyper::Server::new(addr)`,
/// and passes it to `bind` or to a runtime crate's `run`. `listen()` calls
/// [`prepare`](Self::prepare) on every server before it calls [`bind`](Self::bind) on any, so a
/// configuration error is always reported before a port conflict. Every implementation receives
/// the [`DrainToken`], a transport written outside this workspace included.
///
/// A server receives its transport's handlers in `prepare` and `bind` through [`Mounted`], and
/// runs each call through [`dispatch`](crate::dispatch) inside an [`Execution`](crate::Execution)
/// opened in the handler's module. A transport that answers in-process, with no socket:
///
/// ```
/// use std::sync::{Arc, Mutex};
///
/// use ulo::{
///     App, BoxError, BoxFuture, DrainToken, ExecOptions, Execution, ExecutionRef, HandlerSpec, Handlers, Mount, Mounted,
///     MountedHandler, Server, Transport, controller, dispatch, module,
/// };
/// use ulo_runtime_tokio::Tokio;
///
/// /// A transport whose calls are function calls naming a handler.
/// pub struct Local;
///
/// #[derive(Clone)]
/// pub struct LocalCx {
///     pub exec: ExecutionRef,
/// }
///
/// impl Transport for Local {
///     const KEY: &'static str = "local";
///     type Cx = LocalCx;
///     type Reply = String;
/// }
///
/// /// The handler value a `Local` handler mounts: its call.
/// type Call = Arc<dyn Fn(LocalCx) -> BoxFuture<'static, Result<String, BoxError>> + Send + Sync>;
///
/// /// Serves no socket; [`call`](LocalServer::call) runs one handler through the pipeline.
/// #[derive(Clone, Default)]
/// pub struct LocalServer {
///     handlers: Arc<Mutex<Vec<MountedHandler<Local>>>>,
/// }
///
/// impl Server for LocalServer {
///     type Transport = Local;
///
///     async fn bind(&mut self, mounted: Mounted<'_, Local>) -> Result<(), BoxError> {
///         *self.handlers.lock().unwrap() = mounted.handlers().to_vec();
///         Ok(())
///     }
///
///     async fn serve(&self) -> Result<(), BoxError> {
///         std::future::pending().await
///     }
///
///     async fn drain(&self, _token: DrainToken) {}
///
///     async fn close(&self) -> Result<(), BoxError> {
///         Ok(())
///     }
/// }
///
/// impl LocalServer {
///     pub async fn call(&self, name: &str) -> Result<String, BoxError> {
///         let handler = self.handlers.lock().unwrap().iter().find(|h| h.name() == name).cloned().ok_or("no such handler")?;
///         let exec = Execution::open(handler.module(), ExecOptions::new())?;
///         let cx = LocalCx { exec: exec.handle() };
///         let call = handler.handler::<Call>().expect("every `Local` handler mounts a `Call`").clone();
///         dispatch(&handler, &exec.handle(), &cx, move |cx| call(cx)).await
///     }
/// }
///
/// #[controller]
/// pub struct Greeter;
///
/// impl Handlers for Greeter {
///     fn mount(m: &mut Mount<'_>) {
///         let call: Call = Arc::new(|cx: LocalCx| {
///             Box::pin(async move {
///                 let _greeter = cx.exec.get::<Greeter>().await?;
///                 Ok("hello".to_owned())
///             })
///         });
///         m.handler(HandlerSpec::<Local, _>::new("greet", call));
///     }
/// }
///
/// #[module(controllers = [Greeter])]
/// pub struct AppModule;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// let server = LocalServer::default();
/// let app = App::builder(AppModule).runtime(Tokio::current()).wire().unwrap().connect().await.unwrap();
/// let _bound = app.bind(server.clone()).listen().await.unwrap();
/// assert_eq!(server.call("greet").await.unwrap(), "hello");
/// # }
/// ```
pub trait Server: Send + Sync + 'static {
    /// The transport whose handlers this server serves.
    type Transport: Transport;

    /// Builds everything that can fail without a socket: the route table and its duplicate
    /// checks, TLS loading and key/certificate matching, CORS validation, endpoint parsing, the
    /// check that inherited sockets exist, the backend's limits. Answers one error listing every
    /// failure this server found; `listen()` collects every server's into
    /// `StartupError::Configure`, redacted. Nothing may bind here. A `prepare` that panics is
    /// caught and reported the same way, as [`PreparePanicked`](crate::PreparePanicked), and the
    /// server is dropped with the others when `listen()` returns: what it holds from a `prepare`
    /// cut short is released by its drop.
    fn prepare(&mut self, mounted: Mounted<'_, Self::Transport>) -> impl Future<Output = Result<(), BoxError>> + Send {
        let _ = mounted;
        async { Ok(()) }
    }

    /// Acquires the sockets and mounts `mounted`'s handlers. All-or-nothing for this server's own
    /// listeners: one that fails closes every listener it opened before returning `Err`. An
    /// error fails `listen()` as `StartupError::Bind`, redacted, as does a panic, caught with its
    /// message as the `source`, and `listen()` closes the servers already bound. The failing
    /// server is dropped without its `close`.
    fn bind(&mut self, mounted: Mounted<'_, Self::Transport>) -> impl Future<Output = Result<(), BoxError>> + Send;

    /// Accepts and serves until drained. Each call opens an [`Execution`](crate::Execution), at
    /// the root routed to its handler's module or in that module directly. Ending before any other
    /// shutdown trigger, with `Err` or with `Ok`, starts the shutdown, and the outcome reports
    /// [`ShutdownFailure::Serve`](crate::ShutdownFailure::Serve): a `serve` with nothing left to
    /// accept keeps its future pending until the drain.
    fn serve(&self) -> impl Future<Output = Result<(), BoxError>> + Send;

    /// Stops accepting, the protocol's way: HTTP/2 and gRPC send GOAWAY, HTTP/1 closes idle
    /// keep-alive connections, WebSocket closes idle connections with 1001 at once while a busy
    /// connection stops reading, finishes its messages and then closes with 1001. A connection's
    /// cleanup opens with [`Execution::open_terminal(&token, ..)`](crate::Execution::open_terminal);
    /// clone the token into each connection task.
    ///
    /// The drain window lasts until this future and every other server's have completed and no
    /// execution is live, and drops the future at the window's deadline. A server answering what
    /// arrives during the drain without opening an execution, a refusal, waits here for those
    /// answers to be sent, since the wait for live executions does not cover them.
    ///
    /// Called once per shutdown, and again, with a clone of the same token, when the shutdown's
    /// runner was dropped before this future completed and another `close` or `serve` resumes it.
    fn drain(&self, token: DrainToken) -> impl Future<Output = ()> + Send;

    /// Closes the sockets. An error is recorded as `ShutdownFailure::Close` with reason
    /// `Errored`, redacted, and a panic is recorded there as `Panicked`.
    ///
    /// The servers close at once, each first polled in reverse bind order, so a `close` cannot
    /// assume another server has closed. Each is bounded by what is left of `shutdown_timeout`, or
    /// by `hook_timeout` when no cap is set. A `close` that exceeds its bound is dropped and
    /// recorded with reason `TimedOut`, and once the cap has expired, so is one that does not
    /// finish on its first poll.
    ///
    /// Called once per shutdown, and again when the shutdown's runner was dropped before this
    /// future ended and another `close` or `serve` resumes it. A failed `listen()` calls it on each
    /// server whose `bind` had completed, under the same bound, before it returns.
    fn close(&self) -> impl Future<Output = Result<(), BoxError>> + Send;

    /// The addresses this server listens on once bound: port 0 reports the port the OS
    /// chose. `App<Bound>::addresses()` gathers every server's. A transport with no socket of its
    /// own, a broker link, reports none, which is the default.
    fn bound(&self) -> Vec<BoundAddr> {
        Vec::new()
    }
}

/// One [`Server`], or a tuple of two to eight, as a runtime crate's `run` takes them:
/// `ulo_runtime_tokio::run(AppModule, server)` or `run(AppModule, (http, rpc))`.
/// [`bind_to`](Self::bind_to) queues each on the app in the order written, as a chain of
/// [`App::bind`] calls queues them. A type implementing `Server` is a `Servers` with nothing more
/// written; more than eight servers are bound with that chain.
///
/// The trait is sealed: it is implemented for every `Server` and for tuples of two to eight, and
/// for nothing else. `run` calls `bind_to`; an application never writes it.
///
/// ```compile_fail,E0277
/// struct Mine;
///
/// impl ulo::Servers for Mine {
///     fn bind_to(self, app: ulo::App<ulo::Connected>) -> ulo::App<ulo::Connected> {
///         app
///     }
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a server or a tuple of two to eight servers",
    label = "one `ulo::Server`, or a tuple of two to eight, is expected here",
    note = "each element of a tuple implements `ulo::Server`; more than eight are bound with the chain, one `bind` each"
)]
pub trait Servers: sealed::Sealed {
    /// Queues every server on `app`, in the order written.
    fn bind_to(self, app: App<Connected>) -> App<Connected>;
}

mod sealed {
    use super::Server;

    /// What [`Servers`](super::Servers) is implemented for, and the only types it can be.
    pub trait Sealed {}

    impl<S: Server> Sealed for S {}
}

impl<S: Server> Servers for S {
    fn bind_to(self, app: App<Connected>) -> App<Connected> {
        app.bind(self)
    }
}

macro_rules! servers_tuple {
    ($($server:ident),+) => {
        impl<$($server: Server),+> sealed::Sealed for ($($server,)+) {}

        impl<$($server: Server),+> Servers for ($($server,)+) {
            #[allow(non_snake_case, reason = "each binding is named for its type parameter")]
            fn bind_to(self, app: App<Connected>) -> App<Connected> {
                let ($($server,)+) = self;
                app$(.bind($server))+
            }
        }
    };
}

servers_tuple!(A, B);
servers_tuple!(A, B, C);
servers_tuple!(A, B, C, D);
servers_tuple!(A, B, C, D, E);
servers_tuple!(A, B, C, D, E, F);
servers_tuple!(A, B, C, D, E, F, G);
servers_tuple!(A, B, C, D, E, F, G, H);

/// What a server receives when it prepares and binds: its transport's handlers, the app, and
/// the app's clock and runtime. Borrowed for the length of the call; a server keeps clones of
/// the handlers to dispatch with while it serves.
pub struct Mounted<'a, T: Transport> {
    pub(crate) handlers: &'a [MountedHandler<T>],
    pub(crate) app: AppHandle,
    pub(crate) timer: Arc<dyn Timer>,
    pub(crate) runtime: Arc<dyn Runtime>,
}

impl<T: Transport> Mounted<'_, T> {
    /// Every handler of transport `T` the graph mounted, in mount order.
    pub fn handlers(&self) -> &[MountedHandler<T>] {
        self.handlers
    }

    /// The mounted handlers of another marker `U`, for a server whose transport mounts
    /// handlers under two markers: `ulo_ws::GatewayTable::own_port` reads the message handlers
    /// through [`handlers`](Self::handlers) and the connect handlers `ulo-ws` mounts under
    /// `WsConnect` here, pairing them by controller registration. Empty when no handler of `U`
    /// mounted.
    pub fn handlers_of<U: Transport>(&self) -> Vec<MountedHandler<U>> {
        mounted_handlers::<U>(&self.app)
    }

    /// A handle to the app, for what a server reads beyond its handlers: its configuration,
    /// redaction and close.
    pub fn app(&self) -> &AppHandle {
        &self.app
    }

    /// The app's [`Timer`], which enforces the per-call deadlines a transport accepts: the one
    /// set with [`AppBuilder::timer`](crate::AppBuilder::timer), or else the [`runtime`](Self::runtime)'s clock.
    pub fn timer(&self) -> &Arc<dyn Timer> {
        &self.timer
    }

    /// The app's [`Runtime`], which a transport spawns its connections and calls on. `listen()`
    /// refuses a transport on an app without one, so it is always present here.
    pub fn runtime(&self) -> &Arc<dyn Runtime> {
        &self.runtime
    }

    /// Every module's metadata of type `M`, with a handle to the module that wrote it, in
    /// collection order.
    ///
    /// A transport resolves each entry through the module that declared it, inside the call's
    /// execution: `module.with_execution(&exec).get::<Mw>()`, so a per-execution middleware is
    /// built once per call and a binding only that module sees resolves as `wire()` checked it.
    pub fn module_meta<M: Meta>(&self) -> Vec<(ModuleRef, Arc<M>)> {
        let shared = &self.app.shared;
        let graph = shared.graph();
        graph
            .modules
            .iter()
            .filter_map(|module| {
                let value = Arc::clone(module.meta.get(&TypeId::of::<M>())?);
                let value = value.downcast::<M>().ok()?;
                Some((shared.module_ref(module.id), value))
            })
            .collect()
    }
}

impl<'a, T: Transport> Mounted<'a, T> {
    /// The handlers that read the execution input `I` without `Option`, each with the steps to
    /// the read: directly through a parameter, or through an execution-scoped service the handler
    /// reaches, as the wiring pass walks them for its input check. A transport refuses in
    /// `prepare` an input its host cannot seed: the HTTP embedding refuses `ClientAddr` on a host
    /// that supplies no peer address.
    ///
    /// Empty for a type no transport declares as an input.
    pub fn handlers_reading<I: Send + Sync + 'static>(&self) -> Vec<InputReader<'a, T>> {
        let key = Key::of::<I, ()>();
        let graph = self.app.shared.graph();
        let mut readers = Vec::new();
        for record in &graph.handlers {
            let Some(handler) = self.handlers.iter().find(|handler| Arc::ptr_eq(&handler.info, &record.info)) else {
                continue;
            };
            for read in input_reads(&graph, record).into_iter().filter(|read| read.input == key) {
                readers.push(InputReader { handler, steps: read.steps });
            }
        }
        readers
    }
}

/// One handler's read of an execution input, as [`Mounted::handlers_reading`] reports it: the
/// handler and its transport, which a refusal writes as the path's first step against its
/// report's names, as in `UsersController::get (Http)`, then the steps after it.
pub struct InputReader<'a, T: Transport> {
    handler: &'a MountedHandler<T>,
    steps: Vec<String>,
}

impl<'a, T: Transport> InputReader<'a, T> {
    /// The handler that reads the input.
    pub fn handler(&self) -> &'a MountedHandler<T> {
        self.handler
    }

    /// The handler's transport, `T`'s marker type.
    pub fn transport(&self) -> TypeName {
        TypeName::of::<T>()
    }

    /// The steps after the handler: each binding between it and the read, then the injection
    /// point, as in `Audit (execution)`, ``Dep<ClientAddr> (field `addr`)``.
    pub fn steps(&self) -> &[String] {
        &self.steps
    }
}

/// One address a server listens on, as [`Server::bound`] reports it.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundAddr {
    /// The transport's key, [`Transport::KEY`].
    pub transport: &'static str,
    /// The address the socket is bound to, with the port the OS chose for port 0.
    pub addr: SocketAddr,
    /// Whether the listener speaks TLS.
    pub tls: bool,
}

impl BoundAddr {
    /// `addr`, bound by the transport whose key is `transport`, without TLS.
    pub fn new(transport: &'static str, addr: SocketAddr) -> Self {
        BoundAddr { transport, addr, tls: false }
    }

    /// The same address, marked as speaking TLS or not.
    pub fn tls(self, tls: bool) -> Self {
        BoundAddr { tls, ..self }
    }
}

/// The capability to open a terminal execution, an execution that runs during the drain, such as
/// a connection's cleanup, with [`Execution::open_terminal`](crate::Execution::open_terminal).
///
/// Only the core makes one: it hands it to each server through [`Server::drain`] as the drain
/// begins. It is `Clone`, an `Arc` inside, because a transport opens terminal executions from
/// connection tasks spawned long before the drain; a clone is the same token.
#[derive(Clone)]
pub struct DrainToken {
    _inner: Arc<()>,
}

impl DrainToken {
    pub(crate) fn new() -> Self {
        DrainToken { _inner: Arc::new(()) }
    }
}

/// The dyn-compatible twin of `Server` the app stores, one per bound transport.
pub(crate) trait ErasedServer: Send + Sync + 'static {
    fn transport_name(&self) -> TypeName;
    fn prepare<'a>(&'a mut self, app: &'a AppHandle) -> BoxFuture<'a, Result<(), BoxError>>;
    fn bind<'a>(&'a mut self, app: &'a AppHandle) -> BoxFuture<'a, Result<(), BoxError>>;
    fn serve(&self) -> BoxFuture<'_, Result<(), BoxError>>;
    fn drain(&self, token: DrainToken) -> BoxFuture<'_, ()>;
    fn close(&self) -> BoxFuture<'_, Result<(), BoxError>>;
    fn bound(&self) -> Vec<BoundAddr>;
}

pub(crate) type MountedParts<T> = (Vec<MountedHandler<T>>, Arc<dyn Runtime>);

/// The graph's handlers for `T`, typed again, and the app's `Runtime`. `listen()` refuses a
/// transport on an app with no `Runtime` before preparing it; this answers the same refusal rather
/// than handing a server a runtime it does not have.
pub(crate) fn mounted_parts<T: Transport>(
    app: &AppHandle,
) -> Result<MountedParts<T>, RuntimeMissing> {
    let Some(runtime) = app.shared.config.runtime.clone() else {
        return Err(RuntimeMissing::new(TypeName::of::<T>()));
    };
    Ok((mounted_handlers::<T>(app), runtime))
}

/// One entry per controller whose handlers no server among `servers` serves, as
/// `(transport, error)` for `ConfigureErrors::collect`, in mount order: a controller is passed
/// when a server of the transport that serves it is bound, or when `unserved` names that
/// transport or the controller's own. A controller with handlers
/// served by two transports, neither bound, gets an entry for each.
pub(crate) fn unserved_controllers(graph: &Graph, servers: &[TypeName], unserved: &[TypeName]) -> Vec<(TypeName, BoxError)> {
    let mut refused: Vec<(BindingId, Served)> = Vec::new();
    for handler in &graph.handlers {
        let served = handler.decl.served();
        let passed = servers.contains(&served.server) || unserved.contains(&served.transport) || unserved.contains(&served.server);
        if !passed && !refused.contains(&(handler.controller, served)) {
            refused.push((handler.controller, served));
        }
    }
    refused
        .into_iter()
        .map(|(controller, served)| {
            let binding = graph.binding(controller);
            let module = graph.module(binding.origin).name.clone();
            let location = binding.record.location;
            let controller = binding.record.built;
            let Served { transport, server, hint } = served;
            let entry = PrepareEntry::new([controller, transport, server]).at(location).about("controller");
            let error = PrepareError::new([controller, transport, server], move |full| {
                let name = |ty: TypeName| if full.contains(&ty) { format!("{ty:#}") } else { ty.to_string() };
                let (controller, transport, server) = (name(controller), name(transport), name(server));
                let handlers = if transport == server {
                    format!("has `{transport}` handlers, and the app binds no `{server}` server")
                } else {
                    format!("has `{transport}` handlers that a server of `{server}` serves, and the app binds none")
                };
                let advice = hint.unwrap_or("bind one");
                format!(
                    "the controller `{controller}` of module {module}, registered at {location}, {handlers}, so they would never \
                     run: {advice}, or write `AppBuilder::unserved::<{transport}>()` for a binary that serves no `{transport}`"
                )
            })
            .with_entries(vec![entry]);
            (transport, Box::new(error) as BoxError)
        })
        .collect()
}

/// The graph's handlers for `T`, typed again, in mount order.
fn mounted_handlers<T: Transport>(app: &AppHandle) -> Vec<MountedHandler<T>> {
    let graph = app.shared.graph();
    graph
        .handlers
        .iter()
        .filter(|h| h.decl.transport == TypeName::of::<T>())
        .filter_map(|h| {
            let controller = graph.binding(h.controller).record.keys().next()?.name(BindingKind::Single);
            h.mounted(app.shared.module_ref(h.module), controller)
        })
        .collect()
}

impl<S: Server> ErasedServer for S {
    fn transport_name(&self) -> TypeName {
        TypeName::of::<S::Transport>()
    }

    fn prepare<'a>(&'a mut self, app: &'a AppHandle) -> BoxFuture<'a, Result<(), BoxError>> {
        Box::pin(async move {
            let (handlers, runtime) = mounted_parts::<S::Transport>(app).map_err(BoxError::from)?;
            let timer = Arc::clone(&runtime) as Arc<dyn Timer>;
            <S as Server>::prepare(self, Mounted { handlers: &handlers, app: app.clone(), timer, runtime }).await
        })
    }

    fn bind<'a>(&'a mut self, app: &'a AppHandle) -> BoxFuture<'a, Result<(), BoxError>> {
        Box::pin(async move {
            let (handlers, runtime) = mounted_parts::<S::Transport>(app).map_err(BoxError::from)?;
            let timer = Arc::clone(&runtime) as Arc<dyn Timer>;
            <S as Server>::bind(self, Mounted { handlers: &handlers, app: app.clone(), timer, runtime }).await
        })
    }

    fn serve(&self) -> BoxFuture<'_, Result<(), BoxError>> {
        Box::pin(Server::serve(self))
    }

    fn drain(&self, token: DrainToken) -> BoxFuture<'_, ()> {
        Box::pin(Server::drain(self, token))
    }

    fn close(&self) -> BoxFuture<'_, Result<(), BoxError>> {
        Box::pin(Server::close(self))
    }

    fn bound(&self) -> Vec<BoundAddr> {
        Server::bound(self)
    }
}
