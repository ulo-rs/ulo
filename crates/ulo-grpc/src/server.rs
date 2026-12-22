//! The gRPC server: HTTP/2 over `ulo-server-hyper`, so endpoints, inherited sockets and TLS work
//! as HTTP's do. tonic's own `transport::Server` is not used.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hyper::body::Incoming;
use hyper::server::conn::http2;
use ulo::{Bound, BoundAddr, BoxError, DrainToken, ModuleName, Mounted, Shape, Transport, TypeName, Unreached};
use tonic::server::NamedService;
use tonic_health::pb::health_server::HealthServer;
use tonic_health::server::HealthService;
use ulo_http::stage::{Stage, shares_path, unreached_scope};
use ulo_server_hyper::{Accepted, RuntimeExecutor, RuntimeTimer, Serve, ServeConfig};
use ulo_listener_tokio::TokioListener;
use ulo_net::rustls::ServerConfig;
use ulo_net::{Activation, BoundListener, Endpoint, EndpointSpec, ListenerName, Tls};
use ulo_transport::prepare::{Failure, Failures, Names, zero_bound, zero_count};
use ulo_transport::{Admission, Count, ShedLog};

use crate::compression::{Encoding, Encodings};
use crate::handler::GrpcHandler;
use crate::dispatch::{Dispatcher, Route, builtin};
use crate::health::GrpcHealth;
use crate::pre_dispatch::PreDispatch;
use crate::reflection;
use crate::transport::Grpc;

/// A TLS handshake's bound at `Bound::Default`, the HTTP server's.
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// `timeout_grace` at `Bound::Default`, the HTTP server's.
const DEFAULT_TIMEOUT_GRACE: Duration = Duration::from_secs(1);

/// `shed_retry_after` unset, the HTTP server's.
const DEFAULT_SHED_RETRY_AFTER: Duration = Duration::from_secs(1);

/// How long `close` lets the connections finish what the drain's end left them before it aborts
/// them: a call abandoned at the drain's end answers UNAVAILABLE, and its connection, already in
/// graceful shutdown, ends once that answer is written.
const CLOSE_GRACE: Duration = Duration::from_millis(500);

/// The gRPC server, an [`ulo::Server`] for [`Grpc`]: it serves every gRPC handler the app mounts,
/// on ports of its own, over HTTP/2 only.
///
/// ```no_run
/// use std::time::Duration;
/// use ulo_grpc::config::{Bound, Count, Tls};
/// use ulo_grpc::{Encoding, Server};
///
/// let server = Server::new("0.0.0.0:50051")
///     .tls(Tls::from_pem_files("certs/server.pem", "certs/server.key"))
///     .max_inflight(Count::Max(4096))
///     .handshake_timeout(Bound::After(Duration::from_secs(10)))
///     .send_encodings([Encoding::Gzip]);
/// // app.bind(server).listen().await?
/// # let _ = server;
/// ```
///
/// `listen()` prepares the server before anything binds, and fails with
/// `StartupError::Configure` listing every problem it finds: two handlers for one method path, a
/// handler whose spec's route or shape is not its method marker's, a handler value that is not a
/// [`GrpcHandler`], a [`PreDispatch`] entry the stage refuses, `Count::Max(0)` on a count,
/// `Bound::After(Duration::ZERO)` on `handshake_timeout` or `timeout_grace`, an endpoint that
/// does not resolve or is listed twice, a descriptor set that does not decode while reflection is
/// on, and TLS that does not load. A port already taken fails `listen()` with
/// `StartupError::Bind`. TLS negotiates ALPN `h2`.
///
/// Beside the handlers it serves `grpc.health.v1` from [`GrpcHealth`], with no scoped pre-dispatch
/// entry, and `grpc.reflection.v1` and `v1alpha` over the descriptor sets given to
/// [`file_descriptor_set`](Self::file_descriptor_set), in debug builds and behind
/// [`reflection(true)`](Self::reflection) in release builds, after the scoped entries whose scope
/// matches its path. Any other path answers UNIMPLEMENTED.
///
/// At shutdown the health statuses turn NOT_SERVING, then each connection receives a GOAWAY and
/// its calls in flight run on until the app's drain timeout. A call still running at its end is
/// answered UNAVAILABLE, a reply stream still open ends with UNAVAILABLE in its trailers, and the
/// connections are then given half a second before they are aborted. An open health `Watch` is a
/// call in flight, so a client holding one makes the shutdown last the whole drain timeout.
///
/// A gRPC method's path is its proto's, so a controller's `.at(prefix)` does not apply to it, and
/// `wire()` refuses a prefix on a controller whose handlers are all gRPC methods.
pub struct Server {
    pub(crate) endpoints: Vec<EndpointSpec>,
    pub(crate) tls: Option<Tls>,
    pub(crate) max_inflight: Count,
    pub(crate) max_per_connection: Count,
    pub(crate) max_concurrent_streams: Count,
    pub(crate) shed_retry_after: Duration,
    pub(crate) handshake_timeout: Bound,
    pub(crate) timeout_grace: Bound,
    pub(crate) reflection: bool,
    pub(crate) descriptor_sets: Vec<&'static [u8]>,
    pub(crate) accept_encodings: Vec<Encoding>,
    pub(crate) send_encodings: Vec<Encoding>,
    /// Set by `prepare`, taken by `bind`.
    pub(crate) prepared: Option<Prepared>,
    /// Set by `bind`.
    pub(crate) running: Option<Running>,
    pub(crate) bound: Vec<BoundAddr>,
}

/// What `prepare` built for `bind`.
pub(crate) struct Prepared {
    endpoints: Vec<Endpoint>,
    tls: Option<Arc<ServerConfig>>,
    dispatcher: Arc<Dispatcher>,
    health: GrpcHealth,
    /// Every service a handler's path names, which health reports.
    services: Vec<String>,
    /// The log the dispatcher's admission counts into, named by `bind` after its addresses.
    shed: ShedLog,
}

/// What `bind` built for `serve`, `drain` and `close`.
pub(crate) struct Running {
    serve: Serve<TokioListener>,
    dispatcher: Arc<Dispatcher>,
    connections: Arc<http2::Builder<RuntimeExecutor>>,
    health: GrpcHealth,
    services: Vec<String>,
}

impl Server {
    /// A server on `endpoint`: text, `"0.0.0.0:50051"` or another form [`EndpointSpec`] reads,
    /// parsed when `listen()` prepares the server; an [`Endpoint`]; or a `SocketAddr`. Port 0
    /// binds a port the OS chooses, which `App::addresses` reports. Every other setting starts at
    /// its default.
    pub fn new(endpoint: impl Into<EndpointSpec>) -> Self {
        Server {
            endpoints: vec![endpoint.into()],
            tls: None,
            max_inflight: Count::Default,
            max_per_connection: Count::Default,
            max_concurrent_streams: Count::Default,
            shed_retry_after: DEFAULT_SHED_RETRY_AFTER,
            handshake_timeout: Bound::Default,
            timeout_grace: Bound::Default,
            reflection: cfg!(debug_assertions),
            descriptor_sets: Vec::new(),
            accept_encodings: vec![Encoding::Gzip],
            send_encodings: Vec::new(),
            prepared: None,
            running: None,
            bound: Vec::new(),
        }
    }

    /// One more endpoint the same server listens on, with the same settings. An address listed
    /// twice fails `listen()`; two port-0 endpoints are two listeners.
    pub fn endpoint(mut self, endpoint: impl Into<EndpointSpec>) -> Self {
        self.endpoints.push(endpoint.into());
        self
    }

    /// TLS on every endpoint, ALPN `h2`. The certificate and key are loaded when `listen()`
    /// prepares the server, and one that does not load fails it; when that is the only problem,
    /// the entry's error is the `TlsError` itself, so a caller can tell a missing file from a bad
    /// certificate. Unset, the server speaks plaintext HTTP/2 (h2c).
    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// Calls in flight across the server: 1,024 at `Count::Default` (`Count::DEFAULT_MAX_INFLIGHT`),
    /// no bound at `Count::Unlimited`; over it a call is answered UNAVAILABLE, which clients treat as
    /// retryable, with [`shed_retry_after`](Self::shed_retry_after) as its retry hint.
    /// `Count::Max(0)` fails `listen()`.
    pub fn max_inflight(mut self, calls: Count) -> Self {
        self.max_inflight = calls;
        self
    }

    /// Calls in flight per connection, refused UNAVAILABLE over it, with the same retry hint: no
    /// bound of its own at `Count::Default` or `Count::Unlimited`, the server's `max_inflight`
    /// alone. `Count::Max(0)` fails `listen()`.
    pub fn max_per_connection(mut self, calls: Count) -> Self {
        self.max_per_connection = calls;
        self
    }

    /// How long a call refused over `max_inflight` or `max_per_connection` is asked to wait before
    /// a retry: one second unset, the HTTP server's `Retry-After`. The refusal carries it as
    /// `grpc-retry-pushback-ms` (gRFC A6), whole milliseconds rounded up, which a client whose
    /// retry policy retries UNAVAILABLE waits before its next attempt in place of its own backoff.
    /// A value past `i32::MAX` milliseconds, about 24.8 days, is written as that: the value is a
    /// signed 32-bit integer, and one a client cannot parse asks it not to retry at all.
    pub fn shed_retry_after(mut self, after: Duration) -> Self {
        self.shed_retry_after = after;
        self
    }

    /// `SETTINGS_MAX_CONCURRENT_STREAMS` per connection, excess streams refused with
    /// `REFUSED_STREAM`: 200 at `Count::Default`, which is hyper's, and no limit advertised at
    /// `Count::Unlimited`. `Count::Max(0)` fails `listen()`.
    pub fn max_concurrent_streams(mut self, streams: Count) -> Self {
        self.max_concurrent_streams = streams;
        self
    }

    /// How long a TLS handshake may take: 30 seconds at `Bound::Default`, no bound at
    /// `Bound::Unbounded`. `Bound::After(Duration::ZERO)` fails `listen()`.
    pub fn handshake_timeout(mut self, timeout: Bound) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// How long the error handlers may take with the `Timeout` a passed `grpc-timeout` offers them
    /// before DEADLINE_EXCEEDED is sent instead: one second at `Bound::Default`, timed by the
    /// app's `Timer`; `Bound::Unbounded` waits for them. `Bound::After(Duration::ZERO)` fails
    /// `listen()`.
    ///
    /// A client that enforces its own deadline, a tonic `Channel` among them, ends the call at that
    /// deadline and reads nothing the grace produces, so it sees only the failure its own deadline
    /// gives it. The grace serves logging, counting and reshaping for a client that waits on the
    /// server.
    pub fn timeout_grace(mut self, grace: Bound) -> Self {
        self.timeout_grace = grace;
        self
    }

    /// Whether `grpc.reflection.v1` and `v1alpha` are served: `true` unset in a debug build,
    /// `false` in a release build, by whether `ulo-grpc` itself was compiled with debug assertions,
    /// which a cargo profile can set per package. They describe the descriptor sets given to
    /// [`file_descriptor_set`](Self::file_descriptor_set); without one they list only the
    /// reflection service itself.
    pub fn reflection(mut self, enabled: bool) -> Self {
        self.reflection = enabled;
        self
    }

    /// An encoded file descriptor set reflection serves, as `include_proto!` exposes it when
    /// `ulo-build` was given a descriptor set path:
    /// `.file_descriptor_set(pb::FILE_DESCRIPTOR_SET)`. Called once per set; a set that does not
    /// decode fails `listen()`. Read only when reflection is on.
    pub fn file_descriptor_set(mut self, encoded: &'static [u8]) -> Self {
        self.descriptor_sets.push(encoded);
        self
    }

    /// The encodings a request's messages may be compressed in, beside `identity`, which is
    /// always accepted: `[Encoding::Gzip]` unset, and `[]` accepts `identity` alone. A request
    /// whose `grpc-encoding` names another is answered UNIMPLEMENTED before its handler runs, and
    /// every response carries `grpc-accept-encoding` naming these, `identity` last, the
    /// UNIMPLEMENTED included, as the compression specification prescribes. The health and
    /// reflection services accept the same.
    ///
    /// A message whose compressed flag is set is inflated in the call's encoding, its message
    /// limit, 4 MiB, applying to the inflated size: the inflate stops when it reaches the limit,
    /// and the call is answered RESOURCE_EXHAUSTED, so a small message that inflates to gigabytes
    /// costs the limit and no more. A compressed flag on a call whose `grpc-encoding` names no
    /// compression is INTERNAL.
    pub fn accept_encodings(mut self, encodings: impl IntoIterator<Item = Encoding>) -> Self {
        self.accept_encodings = encodings.into_iter().collect();
        self
    }

    /// The encodings a reply's messages may be compressed in: none unset. A call whose
    /// `grpc-accept-encoding` lists one of these has every message of its reply compressed in the
    /// first it lists, the reply's `grpc-encoding` naming it; any other call's reply is sent
    /// uncompressed, as is a reply built from a [`Response`](crate::Response) marked
    /// [`uncompressed`](crate::Response::uncompressed). A trailers-only reply carries no message
    /// to compress.
    ///
    /// Off unset: compressing costs the server CPU on every reply for bandwidth a local network
    /// does not need, and a compressed length can disclose the contents of a reply mixing a
    /// secret with text a caller chose, as TLS compression did (CRIME).
    pub fn send_encodings(mut self, encodings: impl IntoIterator<Item = Encoding>) -> Self {
        self.send_encodings = encodings.into_iter().collect();
        self
    }

    /// Each count set to `Count::Max(0)` and each timeout set to `Bound::After(Duration::ZERO)`,
    /// which would refuse everything it governs.
    fn check_zeros(&self, failures: &mut Failures) {
        failures.extend(zero_count("max_inflight", self.max_inflight, "shed every call"));
        failures.extend(zero_count("max_per_connection", self.max_per_connection, "shed every call on every connection"));
        failures.extend(zero_count("max_concurrent_streams", self.max_concurrent_streams, "let no HTTP/2 stream open"));
        failures.extend(zero_bound("handshake_timeout", self.handshake_timeout, "drop every TLS connection before its handshake"));
        failures.extend(zero_bound(
            "timeout_grace",
            self.timeout_grace,
            "send DEADLINE_EXCEEDED before any error handler could answer a passed deadline",
        ));
    }

    /// Every endpoint resolved, an inherited one checked against the sockets this process
    /// inherited. Failures go to `failures`; the endpoints that resolved are returned.
    fn resolve_endpoints(&self, failures: &mut Failures) -> Vec<Endpoint> {
        let mut endpoints: Vec<Endpoint> = Vec::new();
        for spec in &self.endpoints {
            let endpoint = match spec.resolve() {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    failures.push(error.to_string());
                    continue;
                }
            };
            // Two port-0 endpoints are two listeners, each on a port of the OS's choosing.
            if matches!(&endpoint, Endpoint::Addr(addr) if addr.port() != 0) && endpoints.contains(&endpoint) {
                failures.push(format!("{endpoint} is listed twice"));
            }
            endpoints.push(endpoint);
        }
        check_inherited(&endpoints, failures);
        endpoints
    }
}

/// Each inherited name `endpoints` lists, against the sockets this process inherited: a name
/// listed more often than descriptors answer to it is refused, once per name.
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
            inherited if listed > inherited => failures.push(format!(
                "{} is listed {listed} times, and {inherited} inherited sockets answer to it",
                Endpoint::Inherited(name.clone())
            )),
            _ => {}
        }
    }
}

/// A handler as a path-table failure names it, `` `UsersGrpc::get_user` in UsersModule ``: two
/// registrations of one controller type, in two modules, can mount different handlers.
#[derive(Clone)]
struct Who {
    controller: TypeName,
    module: ModuleName,
    name: &'static str,
}

impl Who {
    fn text(&self, names: &Names<'_>) -> String {
        format!("`{}::{}` in {}", names.of(self.controller), self.name, self.module)
    }
}

/// The path table: one route per marker path, two handlers for one path refused naming both, and a
/// handler whose spec reports another route or shape than its marker's refused naming the two.
fn routes(mounted: &Mounted<'_, Grpc>, stage: &Stage<Grpc>, failures: &mut Failures) -> HashMap<&'static str, Arc<Route>> {
    let mut routes: HashMap<&'static str, (Arc<Route>, Who)> = HashMap::new();
    for handler in mounted.handlers() {
        let who = Who {
            controller: handler.controller().key().type_name(),
            module: handler.info().module_name().clone(),
            name: handler.name(),
        };
        let Some(grpc) = handler.handler::<GrpcHandler>() else {
            failures.push(Failure::naming(vec![who.controller], move |names| {
                format!("{} is mounted for gRPC with a handler value that is not a `ulo_grpc::GrpcHandler`", who.text(names))
            }));
            continue;
        };
        let info = handler.info();
        if info.route() != Some(grpc.path) || info.shape() != grpc.shape {
            let reported = match info.route() {
                Some(route) => format!("the route `{route}`"),
                None => "no route".to_owned(),
            };
            let (shape, path, served) = (info.shape(), grpc.path, grpc.shape);
            failures.push(Failure::naming(vec![who.controller], move |names| {
                format!(
                    "the spec of {} reports {reported} and a {} shape, and its method marker names `{path}`, a {} method; \
                     `GrpcHandler::spec` writes both from the marker",
                    who.text(names),
                    shape_name(shape),
                    shape_name(served)
                )
            }));
            continue;
        }
        if let Some((_, other)) = routes.get(grpc.path) {
            let (other, path) = (other.clone(), grpc.path);
            failures.push(Failure::naming(vec![other.controller, who.controller], move |names| {
                format!("{} and {} both answer `{path}`", other.text(names), who.text(names))
            }));
            continue;
        }
        let scoped = match stage.scoped(grpc.path) {
            Ok(scoped) => scoped,
            Err(reason) => {
                failures.push(Failure::naming(vec![who.controller], move |names| format!("{}: {reason}", who.text(names))));
                continue;
            }
        };
        let route = Route { handler: handler.clone(), call: Arc::clone(&grpc.call), stage: scoped };
        routes.insert(grpc.path, (Arc::new(route), who));
    }
    routes.into_iter().map(|(path, (route, _))| (path, route)).collect()
}

/// `refused`, a scope `Stage::unreached` refused, with the reason [`Unreached::HealthOnly`] naming
/// the health service when the one path the server answers that it matches is that service's:
/// health runs no scoped entry, so [`Unreached::NoRoute`] would misstate it.
fn health_only(refused: Failure) -> Failure {
    let service = <HealthServer<HealthService> as NamedService>::NAME;
    let (Some(Unreached::NoRoute), Some(location), [scope]) = (refused.reason(), refused.location(), refused.scopes()) else {
        return refused;
    };
    if !shares_path(scope, &format!("/{service}/{{method}}")) {
        return refused;
    }
    unreached_scope(location, scope.clone(), Unreached::health_only(service))
}

fn shape_name(shape: Shape) -> &'static str {
    match shape {
        Shape::Unary => "unary",
        Shape::ServerStreaming => "server-streaming",
        Shape::ClientStreaming => "client-streaming",
        Shape::Bidi => "bidirectional-streaming",
        _ => "streaming",
    }
}

/// The service a method path names, `users.v1.UserService` for `/users.v1.UserService/GetUser`.
fn service_name(path: &str) -> Option<&str> {
    path.strip_prefix('/')?.rsplit_once('/').map(|(service, _)| service)
}

fn limit(count: Count) -> Option<usize> {
    match count {
        Count::Max(max) => Some(max as usize),
        _ => None,
    }
}

impl ulo::Server for Server {
    type Transport = Grpc;

    async fn prepare(&mut self, mounted: Mounted<'_, Grpc>) -> Result<(), BoxError> {
        let mut failures = Failures::new();
        self.check_zeros(&mut failures);
        let stage = match Stage::build(mounted.module_meta::<PreDispatch>()) {
            Ok(stage) => Some(stage),
            Err(errors) => {
                failures.extend(errors);
                None
            }
        };
        let encodings = Encodings::new(&self.accept_encodings, &self.send_encodings);
        let mut reflection = Vec::new();
        if self.reflection {
            match reflection::services(&self.descriptor_sets, &encodings) {
                Ok(services) => reflection = services,
                Err(reason) => failures.push(reason),
            }
        }
        let routes = match &stage {
            Some(stage) => {
                let before = failures.len();
                let routes = routes(&mounted, stage, &mut failures);
                // Reflection runs the scoped entries whose scope matches its path, so a scope
                // matching only a reflection method reaches a path the server answers.
                for (service, _) in &reflection {
                    let _ = stage.scoped(&format!("/{service}/ServerReflectionInfo"));
                }
                // A route the table could not hold took no scoped stage, so its scopes would read
                // as unreached beside the failure that already names it.
                if failures.len() == before {
                    failures.extend(stage.unreached().into_iter().map(health_only));
                }
                routes
            }
            None => HashMap::new(),
        };
        let health = match mounted.app().get::<GrpcHealth>().await {
            Ok(health) => (*health).clone(),
            Err(_) => GrpcHealth::new(),
        };
        let endpoints = self.resolve_endpoints(&mut failures);
        let mut tls_failure = None;
        let tls = match &self.tls {
            None => None,
            Some(tls) => match tls.load(&[b"h2".as_slice()]) {
                Ok(config) => Some(config),
                Err(error) => {
                    failures.push(error.to_string());
                    tls_failure = Some(error);
                    None
                }
            },
        };
        // A TLS failure that is the only problem is answered as the `TlsError` itself, which the
        // startup report's entry reaches by downcast, so a caller can tell a missing file from a
        // bad certificate or a key that does not match. Beside other problems it is one line of
        // the list `Failures` writes.
        if let Some(error) = tls_failure.filter(|_| failures.len() == 1) {
            return Err(Box::new(error));
        }
        let Some(stage) = stage.filter(|_| failures.is_empty()) else {
            return failures.into_result();
        };
        let mut services: Vec<String> = routes.keys().filter_map(|path| service_name(path)).map(str::to_owned).collect();
        services.sort();
        services.dedup();
        let shed = ShedLog::new(<Grpc as Transport>::KEY, Arc::clone(mounted.timer()));
        let dispatcher = Dispatcher {
            app: mounted.app().clone(),
            timer: Arc::clone(mounted.timer()),
            routes,
            health: vec![builtin(encodings.accepted_codecs().fold(health.service(), |service, codec| service.accept_compressed(codec)))],
            reflection,
            stage,
            admission: Admission::new(self.max_inflight.max_inflight())
                .retry_after(self.shed_retry_after)
                .logged(shed.clone()),
            per_connection: limit(self.max_per_connection),
            grace: match self.timeout_grace {
                Bound::Default => Some(DEFAULT_TIMEOUT_GRACE),
                Bound::After(grace) => Some(grace),
                Bound::Unbounded => None,
            },
            encodings,
        };
        self.prepared = Some(Prepared { endpoints, tls, dispatcher: Arc::new(dispatcher), health, services, shed });
        Ok(())
    }

    async fn bind(&mut self, mounted: Mounted<'_, Grpc>) -> Result<(), BoxError> {
        let Some(Prepared { endpoints, tls, dispatcher, health, services, shed }) = self.prepared.take() else {
            return Err(BoxError::from("the gRPC server was bound before it was prepared"));
        };
        let listeners = ulo_net::bind_all(&endpoints)?;
        let addrs: Vec<SocketAddr> = listeners.iter().map(BoundListener::local_addr).collect();
        shed.set_server(addrs.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "));
        let secure = tls.is_some();
        let handshake_timeout = match self.handshake_timeout {
            Bound::Default => Some(DEFAULT_HANDSHAKE_TIMEOUT),
            Bound::After(after) => Some(after),
            Bound::Unbounded => None,
        };
        let config = ServeConfig { handshake_timeout, ..ServeConfig::default() };
        let serve = Serve::<TokioListener>::new(listeners, tls, &config, Arc::clone(mounted.runtime()))?;
        let mut connections = http2::Builder::new(serve.executor());
        // hyper times HTTP/2 keep-alive pings with it; on the app's clock like every other wait.
        connections.timer(RuntimeTimer::new(Arc::clone(mounted.timer())));
        match self.max_concurrent_streams {
            Count::Default => {}
            Count::Max(streams) => {
                connections.max_concurrent_streams(streams);
            }
            Count::Unlimited => {
                connections.max_concurrent_streams(None);
            }
        }
        self.bound = addrs.into_iter().map(|addr| BoundAddr::new(<Grpc as Transport>::KEY, addr).tls(secure)).collect();
        for service in &services {
            health.serve_unwritten(service).await;
        }
        self.running = Some(Running { serve, dispatcher, connections: Arc::new(connections), health, services });
        Ok(())
    }

    async fn serve(&self) -> Result<(), BoxError> {
        let Some(running) = &self.running else {
            return Err("the gRPC server was asked to serve before it was bound".into());
        };
        let dispatcher = Arc::clone(&running.dispatcher);
        let connections = Arc::clone(&running.connections);
        running.serve.run(move |accepted| connection(accepted, Arc::clone(&dispatcher), Arc::clone(&connections))).await
    }

    /// GOAWAY through `ulo-server-hyper`'s drain; health switches to NOT_SERVING first, the overall
    /// status `""` included whoever else writes it, so a client polling health stops sending
    /// before the GOAWAY arrives.
    async fn drain(&self, token: DrainToken) {
        let _ = token;
        let Some(running) = &self.running else { return };
        running.health.set_at_drain("").await;
        for service in &running.services {
            running.health.set_at_drain(service).await;
        }
        running.serve.drain().await;
    }

    /// Each connection and each call's stream is polled once in this future's first poll, so a
    /// call the drain's end cancelled writes its UNAVAILABLE even when a spent cap leaves `close`
    /// that one poll; once the drain has begun the connections then get `CLOSE_GRACE` to end
    /// before they are aborted, and a `close` the core's bound cuts aborts them all the same. A
    /// clock that refuses the grace, its runtime shut down, aborts them at once.
    async fn close(&self) -> Result<(), BoxError> {
        if let Some(running) = &self.running {
            let grace = running.dispatcher.app.is_draining().then(|| running.dispatcher.timer.try_sleep(CLOSE_GRACE));
            running.serve.close_after(async move {
                if let Some(grace) = grace
                    && let Err(refused) = grace.await
                {
                    tracing::debug!(%refused, "the runtime timing the gRPC server's close refused its grace; the connections are aborted without one");
                }
            })
            .await;
        }
        Ok(())
    }

    fn bound(&self) -> Vec<BoundAddr> {
        self.bound.clone()
    }
}

/// One connection after its handshake: HTTP/2 until it ends, each call answered by the
/// dispatcher, the connection's graceful shutdown, GOAWAY, started once the drain begins.
async fn connection(accepted: Accepted<TokioListener>, dispatcher: Arc<Dispatcher>, connections: Arc<http2::Builder<RuntimeExecutor>>) {
    let Accepted { io, conn, draining } = accepted;
    let peer = conn.peer;
    let admission = dispatcher.connection();
    let service = hyper::service::service_fn(move |req: http::Request<Incoming>| {
        let reply = Arc::clone(&dispatcher).call(req, conn.clone(), admission.clone());
        async move { Ok::<_, Infallible>(reply.await) }
    });
    let mut serving = std::pin::pin!(connections.serve_connection(io, service));
    let mut shutting_down = false;
    loop {
        tokio::select! {
            result = serving.as_mut() => {
                if let Err(error) = result {
                    tracing::debug!(peer = ?peer, %error, "gRPC connection ended with an error");
                }
                break;
            }
            () = draining.wait(), if !shutting_down => {
                shutting_down = true;
                serving.as_mut().graceful_shutdown();
            }
        }
    }
}
