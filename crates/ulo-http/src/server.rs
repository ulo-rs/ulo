use std::borrow::Cow;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use ulo::{AppHandle, Bound, BoundAddr, BoxError, DrainToken, Mounted, Transport, Unreached};
use ulo_net::{Activation, BoundListener, Endpoint, EndpointSpec, ListenerName, Tls};
use ulo_transport::prepare::{Failure, Failures, zero_bound, zero_count};
use ulo_transport::{Admission, Count, ShedLog};

use crate::backend::{Backend, BackendLimits, HttpConfig};
use crate::client_ip::{Cidr, CidrError, ProxyHeader};
use crate::pre_dispatch::{PreDispatch, Stage};
use crate::router::Router;
use crate::router::pattern::{Pattern, unreachable};
use crate::service::{AppService, ServiceInner};
use crate::transport::Http;
use crate::upgrade::{UpgradeHandler, Upgrades};

/// The HTTP server over backend `B`, the core's `Server` for [`Http`]: handed to `app.bind(..)`,
/// it carries addresses, TLS and limits; everything a route needs it reads from the mounted
/// handlers and module metadata.
///
/// ```
/// # use ulo_http::config::Tls;
/// # fn f(app: ulo::App<ulo::Connected>) -> impl Sized {
/// app.bind(ulo_http_hyper::Server::new("0.0.0.0:8080").tls(Tls::from_pem_files("cert.pem", "key.pem")))
/// # }
/// ```
///
/// `prepare` builds the route table and the pre-dispatch stage, parses every endpoint, loads TLS,
/// checks the inherited sockets and the backend's limits, and reports every failure at once;
/// `bind` binds every endpoint, all-or-nothing, and hands the listeners to the backend.
pub struct Server<B: Backend> {
    pub(crate) endpoints: Vec<EndpointSpec>,
    pub(crate) tls: Option<Tls>,
    pub(crate) config: HttpConfig,
    pub(crate) backend: B,
    /// Set by `prepare`, read by `bind`.
    pub(crate) prepared: Option<Prepared>,
    pub(crate) bound: Vec<BoundAddr>,
    /// Every registered upgrade handler, once each, set by `prepare`: an upgraded connection has
    /// left the backend, so `drain` and `close` reach it through its handler.
    pub(crate) upgrades: Vec<Arc<dyn UpgradeHandler>>,
}

/// What `prepare` built for `bind`.
pub(crate) struct Prepared {
    pub(crate) endpoints: Vec<ulo_net::Endpoint>,
    pub(crate) tls: Option<Arc<ulo_net::rustls::ServerConfig>>,
    pub(crate) service: AppService,
    /// Named by `bind`, after the addresses its listeners bound.
    pub(crate) shed: ShedLog,
}

impl<B: Backend + Default> Server<B> {
    /// A server on `endpoint`: text parsed in `prepare`, an `Endpoint`, or a `SocketAddr`.
    pub fn new(endpoint: impl Into<EndpointSpec>) -> Self {
        Server::with_backend(endpoint, B::default())
    }
}

impl<B: Backend> Server<B> {
    /// A server on `endpoint` over a backend value built by the caller, for a backend with
    /// settings of its own or without a `Default`.
    pub fn with_backend(endpoint: impl Into<EndpointSpec>, backend: B) -> Self {
        Server {
            endpoints: vec![endpoint.into()],
            tls: None,
            config: HttpConfig::default(),
            backend,
            prepared: None,
            bound: Vec::new(),
            upgrades: Vec::new(),
        }
    }

    /// One more endpoint the same server listens on.
    pub fn endpoint(mut self, endpoint: impl Into<EndpointSpec>) -> Self {
        self.endpoints.push(endpoint.into());
        self
    }

    /// TLS on every endpoint, ALPN `h2` and `http/1.1`, loaded in `prepare`.
    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// The body limit of a route without `#[meta(MaxBody(..))]`.
    pub fn max_body(mut self, bytes: u64) -> Self {
        self.config.max_body = bytes;
        self
    }

    /// The server's in-flight bound: over it a request is answered 503 with `Retry-After`.
    /// `Count::Default`, the value unset, is 1,024 requests (`Count::DEFAULT_MAX_INFLIGHT`);
    /// `Count::Unlimited` bounds nothing. `Count::Max(0)` is refused in `prepare`.
    pub fn max_inflight(mut self, requests: Count) -> Self {
        self.config.max_inflight = requests;
        self
    }

    /// HTTP/2 `SETTINGS_MAX_CONCURRENT_STREAMS` per connection. `Count::Default`, the value
    /// unset, leaves the backend's own; `Count::Unlimited` sends no limit. `Count::Max(0)` is
    /// refused in `prepare`.
    pub fn max_concurrent_streams(mut self, streams: Count) -> Self {
        self.config.max_concurrent_streams = streams;
        self
    }

    /// `Retry-After` on a load-shedding refusal and on a request refused during the drain; one
    /// second unset. Written in whole seconds, a fraction rounded up.
    pub fn shed_retry_after(mut self, after: Duration) -> Self {
        self.config.shed_retry_after = after;
        self
    }

    /// The `WWW-Authenticate` challenge of a 401 whose error names none; `Bearer` (RFC 6750) unset.
    pub fn challenge(mut self, challenge: impl Into<Cow<'static, str>>) -> Self {
        self.config.challenge = challenge.into();
        self
    }

    /// Accept HTTP/2 without TLS, refused in `prepare` on a backend whose limits forbid it.
    pub fn h2c(mut self, enabled: bool) -> Self {
        self.config.h2c = enabled;
        self
    }

    /// How long the error handlers may take with the `Timeout` a route timeout offers them, their
    /// answer's body read to its end included, before the canonical 504 is sent instead:
    /// `Bound::Default` is one second, `Bound::Unbounded` waits for them. A body ended on the
    /// first poll is written whatever its size; one the server waits on is buffered up to 1 MiB, a
    /// fixed cap, and one yielding more answers the 504 too.
    /// `Bound::After(Duration::ZERO)` is refused in `prepare`.
    pub fn timeout_grace(mut self, grace: Bound) -> Self {
        self.config.timeout_grace = grace;
        self
    }

    /// How long a request head may take to arrive, from the moment the backend starts reading it;
    /// the clock also runs while a keep-alive connection waits for its next request.
    /// `Bound::Default` is 30 seconds. `Bound::Unbounded` turns the clock off, under which a peer
    /// can hold a connection open until the drain's deadline. `Bound::After(Duration::ZERO)` is
    /// refused in `prepare`.
    ///
    /// HTTP/1.1 only; HTTP/2 connections are bounded by the backend's own HTTP/2 limits.
    pub fn header_timeout(mut self, timeout: Bound) -> Self {
        self.config.header_timeout = timeout;
        self
    }

    /// How long a TLS handshake may take before the connection is dropped. `Bound::Default` is 30
    /// seconds. `Bound::Unbounded` turns the clock off, under which a peer can hold a connection
    /// open until the drain's deadline. `Bound::After(Duration::ZERO)` is refused in `prepare`.
    pub fn handshake_timeout(mut self, timeout: Bound) -> Self {
        self.config.handshake_timeout = timeout;
        self
    }

    /// The reverse proxies in front of this server: `header`, the forwarding header they write,
    /// and `ranges`, the addresses they connect from, each a [`Cidr`] or text that parses as one,
    /// `["10.0.0.0/8", "fd00::/8"]`; a text that does not is refused in `prepare`, naming it.
    /// [`HttpCx::client_ip`](crate::HttpCx::client_ip) then reads `header` alone, walking it from
    /// the right past the trusted hops. Unset, `client_ip()` answers the peer whatever a request's
    /// headers say. A second call replaces the first. An empty `ranges`, which would trust no
    /// peer, is refused in `prepare`.
    ///
    /// List only the proxies in front of this server: a client inside a trusted range can name
    /// any address it likes. Each proxy listed must write `header` on every request it forwards,
    /// appending the address it saw or replacing the header with it, since a copy the client sent
    /// and the proxy passes through is read as the proxies' own. The same setting decides the
    /// host a WebSocket handshake's `Origin` is compared with on this server's port: the host the
    /// trusted proxy reports in `X-Forwarded-Host`, or in the `host=` of its `Forwarded` element,
    /// when it reports one. Each proxy listed replaces that host on every request as it does the
    /// address: one a client sent and the proxy passes through is compared as the proxy's. For
    /// nginx, with [`ProxyHeader::XForwardedFor`], which appends:
    ///
    /// ```nginx
    /// proxy_set_header X-Forwarded-For  $proxy_add_x_forwarded_for;
    /// proxy_set_header X-Forwarded-Host $http_host;
    /// ```
    ///
    /// and with [`ProxyHeader::Forwarded`], which replaces, the `map`s in the `http` block, the
    /// first bracketing and quoting an IPv6 address as RFC 7239 §6 requires and writing a client
    /// on a unix socket as `unknown`, as nginx's own recipe does, the second admitting only the
    /// characters of a host and port:
    ///
    /// ```nginx
    /// map $remote_addr $forwarded_for {
    ///     ~^unix:  "for=unknown";
    ///     ~:       "for=\"[$remote_addr]\"";
    ///     default  "for=$remote_addr";
    /// }
    /// map $http_host $forwarded_host {
    ///     "~^[A-Za-z0-9.:\[\]-]+$"  $http_host;
    ///     default                  "";
    /// }
    /// # in the `location`
    /// proxy_set_header Forwarded "$forwarded_for;host=\"$forwarded_host\"";
    /// ```
    ///
    /// nginx accepts `"`, `,` and `;` in a `Host`, so a `Host` written into `Forwarded` without
    /// the second `map` lets a client close the quoted string and append an element naming any
    /// address, which `client_ip()` answers. `$http_host` keeps the port the browser addressed,
    /// which an `Origin` on a port other than its scheme's default carries; `$host` drops it. A
    /// `location` that sets any `proxy_set_header`, as a WebSocket one setting `Upgrade` and
    /// `Connection` does, inherits none from the enclosing block, so it repeats these lines. With
    /// `unknown` the walk ends there and `client_ip()` answers the proxy's own address.
    pub fn behind_proxy<R>(mut self, header: ProxyHeader, ranges: impl IntoIterator<Item = R>) -> Self
    where
        R: TryInto<Cidr>,
        CidrError: From<R::Error>,
    {
        self.config.set_behind_proxy(header, ranges);
        self
    }
}

impl<B: Backend> Server<B> {
    /// Every endpoint resolved and checked against the backend's limits, an inherited one against
    /// the sockets this process inherited. Failures go to `failures`; the endpoints that resolved
    /// are returned.
    fn resolve_endpoints(&self, limits: BackendLimits, failures: &mut Failures) -> Vec<Endpoint> {
        let mut endpoints: Vec<Endpoint> = Vec::new();
        for spec in &self.endpoints {
            let endpoint = match spec.resolve() {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    failures.push(error.to_string());
                    continue;
                }
            };
            match &endpoint {
                Endpoint::Addr(addr) => {
                    if let Some(reason) = limits.why_not_port_zero()
                        && addr.port() == 0
                    {
                        failures.push(format!("{endpoint}: the {} backend is declared without `port_zero`: {reason}", B::NAME));
                    }
                    // Two port-0 endpoints are two listeners, each on a port of the OS's choosing.
                    if addr.port() != 0 && endpoints.contains(&endpoint) {
                        failures.push(format!("{endpoint} is listed twice"));
                    }
                }
                Endpoint::Inherited(_) => {
                    if let Some(reason) = limits.why_not_inherited_sockets() {
                        failures.push(format!("{endpoint}: the {} backend is declared without `inherited_sockets`: {reason}", B::NAME));
                    }
                }
            }
            endpoints.push(endpoint);
        }
        if limits.inherited_sockets() {
            check_inherited(&endpoints, failures);
        }
        endpoints
    }
}

/// Each inherited name `endpoints` lists, against the sockets this process inherited. Every
/// listing takes the next descriptor answering to its name at `bind`, so a name listed more often
/// than descriptors answer to it is refused here, once per name. An index answers for one
/// descriptor at most, so an index listed twice is refused the same way.
fn check_inherited(endpoints: &[Endpoint], failures: &mut Failures) {
    let mut names: Vec<(&ListenerName, usize)> = Vec::new();
    for endpoint in endpoints {
        if let Endpoint::Inherited(name) = endpoint {
            match names.iter_mut().find(|(seen, _)| *seen == name) {
                Some((_, listed)) => *listed += 1,
                None => names.push((name, 1)),
            }
        }
    }
    if names.is_empty() {
        return;
    }
    // Read only when an endpoint is inherited: a process spawned by a socket-activated one
    // inherits a `LISTEN_PID` that is not its own and would fail here though it binds addresses
    // only.
    let activation = match Activation::get() {
        Ok(activation) => activation,
        Err(error) => {
            failures.push(error.to_string());
            return;
        }
    };
    for (name, listed) in names {
        match activation.count(name) {
            0 => failures.push(activation.unavailable(name).to_string()),
            inherited if listed > inherited => {
                let sockets = if inherited == 1 { "socket answers" } else { "sockets answer" };
                failures.push(format!(
                    "{} is listed {listed} times, and {inherited} inherited {sockets} to it",
                    Endpoint::Inherited(name.clone())
                ));
            }
            _ => {}
        }
    }
}

/// Every registered `UpgradeHandler`, once each, in collection order.
fn upgrade_handlers(mounted: &Mounted<'_, Http>) -> Vec<Arc<dyn UpgradeHandler>> {
    let mut handlers: Vec<Arc<dyn UpgradeHandler>> = Vec::new();
    for (_, upgrades) in mounted.module_meta::<Upgrades>() {
        for handler in &upgrades.handlers {
            if !handlers.iter().any(|seen| Arc::ptr_eq(seen, handler)) {
                handlers.push(Arc::clone(handler));
            }
        }
    }
    handlers
}

/// The paths every registered `UpgradeHandler` takes, parsed; two that would match the same
/// requests are refused, as two gateways on one path are, and so is one whose static segment holds
/// a `\`, which no request reaching it holds.
fn upgrade_paths(
    mounted: &Mounted<'_, Http>,
    handlers: &[Arc<dyn UpgradeHandler>],
    failures: &mut Failures,
) -> Vec<(Pattern, Arc<dyn UpgradeHandler>)> {
    let mut paths: Vec<(Pattern, Arc<dyn UpgradeHandler>)> = Vec::new();
    for handler in handlers {
        for path in handler.paths(mounted.app()) {
            let pattern = match Pattern::parse(&path) {
                Ok(pattern) => pattern,
                Err(error) => {
                    failures.push(format!("upgrade path: {error}"));
                    continue;
                }
            };
            if let Some(segment) = pattern.unreachable_segment() {
                failures.push(Failure::plain(unreachable(&format!("the upgrade path `{pattern}`"), segment)).because(Unreached::BackslashSegment));
                continue;
            }
            let clash = paths.iter().find(|(taken, _)| taken.conflicts(&pattern)).map(|(taken, _)| taken.to_string());
            match clash {
                Some(taken) => failures.push(format!("two upgrade paths take the same requests: `{taken}` and `{pattern}`")),
                None => paths.push((pattern, Arc::clone(handler))),
            }
        }
    }
    paths
}

/// Each timeout set to `Bound::After(Duration::ZERO)`, which would end what it times before it
/// could begin. `Bound::Unbounded` is the spelling of no timeout.
fn check_zero_timeouts(config: &HttpConfig, failures: &mut Failures) {
    failures.extend(zero_bound("header_timeout", config.header_timeout, "close every connection before its first request head"));
    failures.extend(zero_bound("handshake_timeout", config.handshake_timeout, "drop every TLS connection before its handshake"));
    failures.extend(zero_bound(
        "timeout_grace",
        config.timeout_grace,
        "send the 504 before any error handler could answer a route timeout",
    ));
}

/// Each count set to `Count::Max(0)`, which would refuse everything it counts. A server that must
/// refuse traffic for a while does it with a pre-dispatch entry it can switch.
/// `Count::Unlimited` is the spelling of no limit.
fn check_zero_counts(config: &HttpConfig, failures: &mut Failures) {
    failures.extend(zero_count("max_inflight", config.max_inflight, "shed every request"));
    failures.extend(zero_count("max_concurrent_streams", config.max_concurrent_streams, "let no HTTP/2 stream open"));
}

/// What both HTTP servers build in `prepare` from the app, [`Server`] over a backend and
/// `embed::Embedded` over a host: the pre-dispatch stage, the route table, the upgrade paths
/// and the admission, as one [`AppService`]. Its failures go to `failures`; the service is `None`
/// when the stage or the route table failed.
///
/// `mount` is the embedding's normalized prefix and `forward` its `Miss::Forward`; a backend
/// passes `""` and `false`. Every registered upgrade handler's `prepare` runs here, its failure
/// joining the others. Each handler joins `upgrades`, the caller's own list, before its
/// `prepare` runs, so a panic there or later in this function still leaves the caller's drop
/// owing it a `release`.
///
/// After a failed stage the route table is still built against an empty one, for its own
/// failures. The service is then `None`, since every route's scoped stage in it reads as empty.
pub(crate) fn prepare_app(
    mounted: &Mounted<'_, Http>,
    config: &HttpConfig,
    mount: &str,
    forward: bool,
    upgrades: &mut Vec<Arc<dyn UpgradeHandler>>,
    failures: &mut Failures,
) -> PreparedApp {
    let (stage, staged) = match Stage::build(mounted.module_meta::<PreDispatch>()) {
        Ok(stage) => (stage, true),
        Err(errors) => {
            failures.extend(errors);
            (Stage::empty(), false)
        }
    };
    let router = match Router::build(mounted.handlers(), config.max_body, &stage, mount) {
        Ok(router) if staged => {
            failures.extend(stage.unreached());
            Some(router)
        }
        Ok(_) => None,
        Err(errors) => {
            failures.extend(errors);
            None
        }
    };
    check_zero_timeouts(config, failures);
    check_zero_counts(config, failures);
    for refused in &config.refused_proxies {
        failures.push(Failure::plain(format!("`behind_proxy`: {refused}")).about("behind_proxy"));
    }
    if let Some(proxy) = &config.behind_proxy
        && proxy.trusted.is_empty()
        && config.refused_proxies.is_empty()
    {
        let header = match proxy.header {
            ProxyHeader::Forwarded => "Forwarded",
            ProxyHeader::XForwardedFor => "X-Forwarded-For",
        };
        failures.push(Failure::plain(format!("`behind_proxy`: no range is given, so no peer is trusted to write `{header}`")).about("behind_proxy"));
    }
    upgrades.clear();
    for handler in upgrade_handlers(mounted) {
        upgrades.push(Arc::clone(&handler));
        if let Err(error) = handler.prepare(mounted.app()) {
            failures.push_error(error);
        }
    }
    let upgrades = upgrade_paths(mounted, upgrades, failures);
    let upgrading = !upgrades.is_empty();
    let shed = ShedLog::new(<Http as Transport>::KEY, Arc::clone(mounted.timer()));
    let service = router.map(|router| {
        let config = Arc::new(config.clone());
        AppService::new(ServiceInner {
            app: mounted.app().clone(),
            router,
            stage,
            upgrades,
            admission: Admission::new(config.inflight_limit())
                .retry_after(config.shed_retry_after)
                .logged(shed.clone()),
            config,
            timer: Arc::clone(mounted.timer()),
            runtime: Arc::clone(mounted.runtime()),
            mount: Arc::from(mount),
            forward,
        })
    });
    PreparedApp { service, upgrading, shed }
}

/// What [`prepare_app`] built.
pub(crate) struct PreparedApp {
    /// `None` when the stage or the route table failed.
    pub(crate) service: Option<AppService>,
    /// Whether any upgrade path is registered, for the caller's own `upgrades` limit.
    pub(crate) upgrading: bool,
    /// The log the service's admission counts into, for the caller to name once it knows how.
    pub(crate) shed: ShedLog,
}

/// Each upgrade handler's `bound`, once the server has bound, in order; the first error ends it.
pub(crate) async fn upgrades_bound(handlers: &[Arc<dyn UpgradeHandler>], app: &AppHandle) -> Result<(), BoxError> {
    for handler in handlers {
        handler.bound(app).await?;
    }
    Ok(())
}

/// Each upgrade handler's `drain`, concurrently.
pub(crate) async fn upgrades_drain(handlers: &[Arc<dyn UpgradeHandler>], token: &DrainToken) {
    join_all(handlers.iter().map(|handler| handler.drain(token.clone()))).await;
}

/// Each upgrade handler's `release`, as its server drops.
pub(crate) fn upgrades_release(handlers: &[Arc<dyn UpgradeHandler>]) {
    for handler in handlers {
        handler.release();
    }
}

impl<B: Backend> Drop for Server<B> {
    fn drop(&mut self) {
        upgrades_release(&self.upgrades);
    }
}

/// Each upgrade handler's `close`, concurrently.
pub(crate) async fn upgrades_close(handlers: &[Arc<dyn UpgradeHandler>]) {
    join_all(handlers.iter().map(|handler| handler.close())).await;
}

impl<B: Backend> ulo::Server for Server<B> {
    type Transport = Http;

    async fn prepare(&mut self, mounted: Mounted<'_, Http>) -> Result<(), BoxError> {
        let mut failures = Failures::new();
        let limits = self.backend.limits();
        // `self.upgrades` keeps every handler whose `prepare` ran, whatever the rest answers or a
        // panic: this server's drop owes each a `release`.
        let PreparedApp { service, upgrading, shed } = prepare_app(&mounted, &self.config, "", false, &mut self.upgrades, &mut failures);
        if let Some(reason) = limits.why_not_upgrades()
            && upgrading
        {
            failures.push(format!(
                "the {} backend is declared without `upgrades` ({reason}), so it cannot hand a WebSocket upgrade to a gateway on its \
                 port; serve the gateways on a separate port",
                B::NAME
            ));
        }
        let endpoints = self.resolve_endpoints(limits, &mut failures);
        if let Some(reason) = limits.why_not_h2c()
            && self.config.h2c
        {
            failures.push(format!("the {} backend is declared without `h2c` ({reason}): HTTP/2 without TLS is refused", B::NAME));
        }
        let tls = match &self.tls {
            None => None,
            Some(tls) => match limits.why_not_tls() {
                Some(reason) => {
                    failures.push(format!("the {} backend is declared without `tls`: {reason}", B::NAME));
                    None
                }
                None => match tls.load(&[b"h2".as_slice(), b"http/1.1".as_slice()]) {
                    Ok(config) => Some(config),
                    Err(error) => {
                        failures.push(error.to_string());
                        None
                    }
                },
            },
        };
        let Some(service) = service.filter(|_| failures.is_empty()) else {
            return Err(Box::new(failures.into_error()));
        };
        self.prepared = Some(Prepared { endpoints, tls, service, shed });
        Ok(())
    }

    async fn bind(&mut self, mounted: Mounted<'_, Http>) -> Result<(), BoxError> {
        let Some(Prepared { endpoints, tls, service, shed }) = self.prepared.take() else {
            return Err(BoxError::from("the HTTP server was bound before it was prepared"));
        };
        let listeners = ulo_net::bind_all(&endpoints)?;
        let addrs: Vec<SocketAddr> = listeners.iter().map(BoundListener::local_addr).collect();
        shed.set_server(addrs.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "));
        let secure = tls.is_some();
        self.backend.bind(listeners, tls, service, &self.config).await?;
        for handler in &self.upgrades {
            handler.listening(&addrs);
        }
        self.bound = addrs.into_iter().map(|addr| BoundAddr::new(<Http as Transport>::KEY, addr).tls(secure)).collect();
        if let Err(error) = upgrades_bound(&self.upgrades, mounted.app()).await {
            // `listen()` closes the servers that bound before this one, not this one: its
            // listeners close here.
            let _ = self.backend.close().await;
            self.bound.clear();
            return Err(error);
        }
        Ok(())
    }

    async fn serve(&self) -> Result<(), BoxError> {
        self.backend.serve().await
    }

    /// The backend's drain and every upgrade handler's, concurrently: the handlers hold the
    /// connections that have left the backend.
    async fn drain(&self, token: DrainToken) {
        futures_util::future::join(self.backend.drain(), upgrades_drain(&self.upgrades, &token)).await;
    }

    async fn close(&self) -> Result<(), BoxError> {
        let (closed, ()) = futures_util::future::join(self.backend.close(), upgrades_close(&self.upgrades)).await;
        closed
    }

    fn bound(&self) -> Vec<BoundAddr> {
        self.bound.clone()
    }
}
