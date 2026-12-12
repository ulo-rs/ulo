//! `WsModule`: what a WebSocket application imports once.

use std::sync::Arc;

use bytes::Bytes;
use futures_core::stream::BoxStream;
use ulo::{
    BoxError, BoxFuture, Bound, FromContainer, Key, LookupError, Meta, Module, ModuleDef, ModuleIdentity, ModuleSettings, Requirement,
    Resolver, Timer,
};
use ulo_http::Upgrades;
use ulo_transport::Count;

use crate::broadcast::{BroadcastAdapter, InMemory, NodeId, Target};
use crate::handoff::Handoff;
use crate::origin::Origins;
use crate::rooms::{Hub, Rooms};
use crate::table::GatewayDefaults;

/// The module a WebSocket application imports once: it serves the gateways on the HTTP server's
/// port, binds [`Rooms`] and the broadcast adapter, and carries the defaults for
/// those gateways.
///
/// It registers the gateway hand-off in the HTTP `Upgrades` metadata, which the HTTP server, or a
/// web framework embedding the app that declares `upgrades`, hands each upgrade request on a
/// gateway path to. Its builder methods are the defaults a gateway's attribute leaves unset, as
/// [`GatewayDefaults`] are for a standalone server, `ulo_ws_hyper::Server`.
/// The module is global: `Dep<Rooms>` and `Dep<dyn BroadcastAdapter>` resolve in every module.
///
/// ```
/// # use ulo::module;
/// #[module(imports = [ulo_ws::WsModule::for_root().broadcast(ulo_ws_redis::Redis::url("redis://cache:6379"))])]
/// pub struct AppModule;
/// ```
///
/// A gateway's mount records handlers and cannot bind, which is why the module exists: `wire()`
/// refuses a gateway on the HTTP server's port in an application that imports none, naming this
/// import, and `Dep<Rooms>` is a missing dependency there.
///
/// The module's init hook calls the broadcast adapter's `prepare`, so an adapter that cannot run,
/// one with no runtime among them, fails `connect` whether or not a gateway is served; each
/// server serving gateways calls it again in its own `prepare`.
///
/// On the HTTP port, the HTTP server's drain and load shedding answer first: an upgrade request
/// arriving once the drain has begun, or over the HTTP server's `max_inflight`, gets the HTTP
/// server's 503 before the hand-off sees it.
///
/// Its identity is its type, so two imports are one module, and its settings are the broadcast
/// adapter's [`BroadcastAdapter::settings`] followed by the gateway defaults: a second import over
/// an adapter answering other settings, `redis` beside `local` or another Redis URL, or with
/// another default, a `max_message` or a `ping_interval`, is refused at `wire()` as
/// `ulo::WiringError::DifferingSettings`.
#[derive(Clone)]
pub struct WsModule {
    pub(crate) adapter: Arc<dyn BroadcastAdapter>,
    pub(crate) defaults: GatewayDefaults,
}

impl WsModule {
    /// The in-memory broadcast adapter and every default unset.
    pub fn for_root() -> Self {
        WsModule { adapter: Arc::new(InMemory::new()), defaults: GatewayDefaults::default() }
    }

    /// The broadcast adapter in place of the in-memory one: `ulo_ws_redis::Redis` to carry
    /// broadcasts across processes. It is configuration here because a second module binding
    /// `dyn BroadcastAdapter` would be `DuplicateBinding` at `wire()`.
    pub fn broadcast(mut self, adapter: impl BroadcastAdapter) -> Self {
        self.adapter = Arc::new(adapter);
        self
    }

    /// Bytes per message after reassembly: 64 MiB at the default. Zero is refused in `prepare`.
    pub fn max_message(mut self, bytes: u64) -> Self {
        self.defaults.max_message = Some(bytes);
        self
    }

    /// Connections per gateway: unbounded at `Count::Default`. Over it a connection is refused as
    /// `Unavailable`, closed with 1013 after the upgrade, or under `refuse = handshake` answered 503
    /// with `Retry-After` before it. `Count::Max(0)` is refused in `prepare`.
    pub fn max_connections(mut self, connections: Count) -> Self {
        self.defaults.max_connections = connections;
        self
    }

    /// Messages in flight per connection, over which the connection stops reading: 64 at
    /// `Count::Default`, none at `Count::Unlimited`. `Count::Max(0)` is refused in `prepare`.
    /// Answers to different messages, a stream's items among them, may interleave, each carrying
    /// its message's `id`; only unary answers (one frame, a `complete` or an error) under a bound
    /// of one come back in the order their messages arrived.
    pub fn max_inflight(mut self, messages: Count) -> Self {
        self.defaults.max_inflight = messages;
        self
    }

    /// Messages in flight across every connection on the HTTP server's port, over which every
    /// connection stops reading until a place frees: 1,024 at `Count::Default`
    /// (`Count::DEFAULT_MAX_INFLIGHT`), none at `Count::Unlimited`. As
    /// [`GatewayDefaults::server_max_inflight`](crate::GatewayDefaults::server_max_inflight).
    pub fn server_max_inflight(mut self, messages: Count) -> Self {
        self.defaults.server_max_inflight = messages;
        self
    }

    /// Queued outbound messages per connection, over which the gateway's `overflow` applies:
    /// 1,024 at `Count::Default`, none at `Count::Unlimited`. `Count::Max(0)` is refused in
    /// `prepare`.
    pub fn max_outbound(mut self, messages: Count) -> Self {
        self.defaults.max_outbound = messages;
        self
    }

    /// The keep-alive Ping's period: 30 seconds at `Bound::Default`; `Bound::Unbounded` sends none.
    /// `Bound::After(Duration::ZERO)` is refused in `prepare`.
    pub fn ping_interval(mut self, interval: Bound) -> Self {
        self.defaults.ping_interval = interval;
        self
    }

    /// How long a Pong may take before the connection ends as `Lost`, how long a write may wait
    /// with the peer taking none of it before the same, and how long the client's Close may take
    /// after the server's: 30 seconds at `Bound::Default`, no limit at
    /// `Bound::Unbounded`. `Bound::After(Duration::ZERO)` is refused in `prepare`.
    pub fn pong_timeout(mut self, timeout: Bound) -> Self {
        self.defaults.pong_timeout = timeout;
        self
    }

    /// The pages whose handshakes the gateways on the HTTP server's port admit: a same-origin page
    /// unset, as [`GatewayDefaults::origins`](crate::GatewayDefaults::origins). A `Cors` entry's
    /// allowed origins do not reach a handshake.
    pub fn origins(mut self, origins: impl Into<Origins>) -> Self {
        self.defaults.origins = origins.into();
        self
    }
}

impl Module for WsModule {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<WsModule>()
    }

    fn settings(&self) -> ModuleSettings {
        let defaults = &self.defaults;
        self.adapter
            .settings()
            .with("max_message", defaults.max_message)
            .with("max_connections", defaults.max_connections)
            .with("max_inflight", defaults.max_inflight)
            .with("server_max_inflight", defaults.server_max_inflight)
            .with("max_outbound", defaults.max_outbound)
            .with("ping_interval", defaults.ping_interval)
            .with("pong_timeout", defaults.pong_timeout)
            .with("origins", &defaults.origins)
    }

    /// The module is global, so `Dep<Rooms>` and `Dep<dyn BroadcastAdapter>` resolve in every
    /// module of the application, and the standalone server finds the application's `Hub` in its
    /// metadata whichever module imported it.
    fn register(&self, m: &mut ModuleDef<'_>) {
        let hub = Arc::new(Hub::new(Arc::clone(&self.adapter)));
        m.global();
        m.meta::<Upgrades>().register(Handoff::new(self.defaults.clone(), Arc::clone(&hub)));
        m.value(HttpPortHandoff);
        m.export::<HttpPortHandoff>();
        m.meta::<HubMeta>().hub = Some(Arc::clone(&hub));
        m.value(Rooms { adapter: Arc::clone(&self.adapter), hub });
        m.export::<Rooms>();
        m.value(SharedAdapter(Arc::clone(&self.adapter))).also_as::<dyn BroadcastAdapter>(|adapter| adapter);
        m.export::<dyn BroadcastAdapter>();
        let adapter = Arc::clone(&self.adapter);
        m.on_init(move || {
            let prepared = adapter.prepare();
            async move { prepared }
        });
    }
}

/// Bound beside the hand-off the module registers, so a gateway on the HTTP server's port can
/// declare a read of it and `wire()` refuses one with no `WsModule` imported.
pub(crate) struct HttpPortHandoff;

/// The read a gateway on the HTTP server's port declares among its connect handler's
/// dependencies: [`HttpPortHandoff`], reported as `WiringError::NotImported` naming
/// `WsModule::for_root()` where no module binds it. The connect handler never reads it.
pub(crate) struct ReadsHandoff;

impl FromContainer for ReadsHandoff {
    fn describe(req: &mut Requirement) {
        req.dep_imported(Key::of::<HttpPortHandoff, ()>(), "ulo_ws::WsModule::for_root()");
    }

    async fn from_container(r: &Resolver<'_>) -> Result<Self, LookupError> {
        r.dep::<HttpPortHandoff>().await.map(|_| ReadsHandoff)
    }
}

/// The application's `Hub`, as module metadata the standalone server reads in `prepare`.
#[derive(Default)]
pub(crate) struct HubMeta {
    pub(crate) hub: Option<Arc<Hub>>,
}

impl Meta for HubMeta {}

/// The configured adapter under a key of its own, bound `also_as` `dyn BroadcastAdapter`.
struct SharedAdapter(Arc<dyn BroadcastAdapter>);

impl BroadcastAdapter for SharedAdapter {
    fn prepare(&self) -> Result<(), BoxError> {
        self.0.prepare()
    }

    fn settings(&self) -> ModuleSettings {
        self.0.settings()
    }

    fn publish(&self, target: Target, frame: Bytes) -> BoxFuture<'static, Result<(), BoxError>> {
        self.0.publish(target, frame)
    }

    fn subscribe(&self, node: NodeId, timer: Arc<dyn Timer>) -> BoxFuture<'static, Result<BoxStream<'static, (Target, Bytes)>, BoxError>> {
        self.0.subscribe(node, timer)
    }
}
