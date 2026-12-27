//! The standalone WebSocket server for gateways declared `port = own`, serving them on a port of
//! their own rather than the HTTP server's.
//!
//! `ulo-ws` knows the protocol and this crate the sockets, as `ulo-http-hyper` is the HTTP server
//! for `ulo-http`. It is an HTTP/1.1 server over hyper and `ulo-server-hyper`'s accept loop: it
//! answers each upgrade request with `ulo-ws`'s handshake decision and hands each upgraded
//! connection to `ulo-ws`'s driver, which runs it on the app's runtime. A gateway declared
//! `port = http`, the default, is served by the HTTP server instead, and needs no crate beyond
//! `ulo-ws`.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-ws = "=0.1.0-alpha.5"
//! ulo-ws-hyper = "=0.1.0-alpha.5"
//! ```
//!
//! Bind it beside the HTTP server, or alone when every gateway is `port = own`:
//!
//! ```
//! # use ulo::{App, Connected};
//! # async fn f(app: App<Connected>) -> Result<(), Box<dyn std::error::Error>> {
//! let app = app.bind(ulo_ws_hyper::Server::new("0.0.0.0:9001")).listen().await?;
//! # Ok(())
//! # }
//! ```
//!
//! The runtime is the listener's: [`Server`] accepts on tokio's sockets through
//! `ulo-listener-tokio`, and [`ServerOn`] on any other listener, smol's through
//! `ulo-listener-smol`: `ulo_ws_hyper::ServerOn::<ulo_listener_smol::SmolListener>::new(..)`.
//!
//! # Features
//!
//! - `tokio` (default): the tokio listener, `ulo-listener-tokio`, and the [`Server`] alias over
//!   it. Without it the server takes the listener its caller names through [`ServerOn`], and
//!   `ulo-listener-tokio` is not built; `tokio` itself still is, as a dependency of hyper.
//! - `conformance-probe`: for this workspace's conformance tests, not for applications.
//!
//! The limits set on the server are the defaults of the gateways it serves: a gateway's own
//! setting on its attribute wins, and one left unset takes the server's.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

use std::convert::Infallible;
use std::marker::PhantomData;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{self, Either};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use ulo::{Bound, BoundAddr, BoxError, DrainToken, Mounted, Transport};
use ulo_http::{HttpBody, Upgraded};
use ulo_server_hyper::{Accepted, FuturesIo, Listener, RuntimeTimer, Serve, ServeConfig};
pub use ulo_server_hyper::ReadCount;
use ulo_net::rustls::ServerConfig;
use ulo_net::{Activation, Endpoint, EndpointSpec, ListenerName, Tls};
use ulo_transport::Count;
use ulo_transport::prepare::{Failures, zero_bound};
#[cfg(feature = "conformance-probe")]
use ulo_ws::MessagesRead;
use ulo_ws::{GatewayDefaults, GatewayTable, Handshake, Origins, Ws};

/// The name a refusal in `prepare` gives the server.
const NAME: &str = "ulo_ws_hyper::Server";

/// 30 seconds, the HTTP server's own default for both connection clocks.
const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

/// The standalone server on tokio's sockets, `ulo-listener-tokio`'s listener: the default.
#[cfg(feature = "tokio")]
pub type Server = ServerOn<ulo_listener_tokio::TokioListener>;

/// The core's `Server` for [`Ws`] on its own port, accepting through listener `L`, the runtime's
/// sockets: `app.bind(ulo_ws_hyper::Server::new("0.0.0.0:9001"))` on tokio,
/// `ulo_ws_hyper::ServerOn::<ulo_listener_smol::SmolListener>::new(..)` on smol.
///
/// `prepare` builds the [`GatewayTable`] of the gateways declared `port = own`, refusing what the
/// table refuses, a server with no such gateway among it, and every zero limit; it resolves the
/// endpoints and loads TLS. Its failures are reported together, always in one order: the server's
/// two timeouts, what the table refuses, the endpoints, then TLS. `bind` binds every endpoint,
/// all-or-nothing. A request off the gateway paths is answered 404. An HTTP/1.1 request with no
/// `Host` field, which RFC 6455 §4.2.1 requires of a handshake, is answered 400 with
/// `Connection: close` before any gateway sees it, the refusal `ulo_http_hyper::Server` answers on
/// the HTTP server's port; a `Host` with an empty value passes. A request carrying two `Host`
/// lines and a handshake carrying `Transfer-Encoding` are refused the same way, a handshake having
/// no body.
///
/// It serves the gateways declared `port = own`; the others are the HTTP server's, through the
/// hand-off `WsModule` registers. Rooms and broadcasts are the application's `WsModule`'s; an
/// application binding this server without importing `WsModule` gets an in-memory adapter of the
/// server's own, which no `Dep<Rooms>` reaches.
pub struct ServerOn<L: Listener> {
    endpoints: Vec<EndpointSpec>,
    tls: Option<Tls>,
    header_timeout: Bound,
    handshake_timeout: Bound,
    defaults: GatewayDefaults,
    read_count: ReadCount,
    prepared: Option<Prepared>,
    running: Option<Running<L>>,
    bound: Vec<BoundAddr>,
    _listener: PhantomData<fn() -> L>,
}

/// What `prepare` built for `bind`.
struct Prepared {
    endpoints: Vec<Endpoint>,
    tls: Option<std::sync::Arc<ServerConfig>>,
    table: GatewayTable,
}

/// What `bind` built for `serve`, `drain` and `close`.
struct Running<L: Listener> {
    serve: Serve<L>,
    table: GatewayTable,
    http1: http1::Builder,
}

impl<L: Listener> ServerOn<L> {
    /// A server on `endpoint`: text parsed in `prepare`, an `Endpoint`, or a `SocketAddr`.
    pub fn new(endpoint: impl Into<EndpointSpec>) -> Self {
        ServerOn {
            endpoints: vec![endpoint.into()],
            tls: None,
            header_timeout: Bound::Default,
            handshake_timeout: Bound::Default,
            defaults: GatewayDefaults::default(),
            read_count: ReadCount::default(),
            prepared: None,
            running: None,
            bound: Vec::new(),
            _listener: PhantomData,
        }
    }

    /// How many connections the server has read from, through a clone taken before the server
    /// moves into the app: each counted at its first read, after its TLS handshake on a `wss`
    /// endpoint.
    pub fn read_count(&self) -> ReadCount {
        self.read_count.clone()
    }

    /// How many data messages the server's connections have read off their sockets, through a
    /// clone taken before the server moves into the app. Once every place under
    /// [`server_max_inflight`](Self::server_max_inflight) is taken it rises by at most one message
    /// per connection, the connections having stopped reading. Built by the `conformance-probe`
    /// feature, which is for the conformance tests, not an application feature.
    #[doc(hidden)]
    #[cfg(feature = "conformance-probe")]
    pub fn messages_read(&self) -> MessagesRead {
        self.defaults.messages_read()
    }

    /// One more endpoint the same server listens on.
    pub fn endpoint(mut self, endpoint: impl Into<EndpointSpec>) -> Self {
        self.endpoints.push(endpoint.into());
        self
    }

    /// `wss`: TLS on every endpoint, loaded in `prepare`.
    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// How long the upgrade request's head may take: 30 seconds at `Bound::Default`, no limit at
    /// `Bound::Unbounded`.
    /// `Bound::After(Duration::ZERO)` is refused in `prepare`.
    pub fn header_timeout(mut self, timeout: Bound) -> Self {
        self.header_timeout = timeout;
        self
    }

    /// How long a TLS handshake may take: 30 seconds at `Bound::Default`, no limit at
    /// `Bound::Unbounded`.
    /// `Bound::After(Duration::ZERO)` is refused in `prepare`.
    pub fn handshake_timeout(mut self, timeout: Bound) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    /// Bytes per message after reassembly: 64 MiB at the default. Zero is refused in `prepare`.
    pub fn max_message(mut self, bytes: u64) -> Self {
        self.defaults = self.defaults.max_message(bytes);
        self
    }

    /// Connections per gateway: unbounded at `Count::Default`. Over it a connection is refused as
    /// `Unavailable`, closed with 1013 after the upgrade, or under `refuse = handshake` answered
    /// 503 with `Retry-After` before it. `Count::Max(0)` is refused in `prepare`.
    pub fn max_connections(mut self, connections: Count) -> Self {
        self.defaults = self.defaults.max_connections(connections);
        self
    }

    /// Messages in flight per connection, over which the connection stops reading: 64 at
    /// `Count::Default`, none at `Count::Unlimited`. `Count::Max(0)` is refused in `prepare`.
    /// Answers to different messages, a stream's items among them, may interleave, each carrying
    /// its message's `id`; only unary answers (one frame, a `complete` or an error) under a bound
    /// of one come back in the order their messages arrived.
    pub fn max_inflight(mut self, messages: Count) -> Self {
        self.defaults = self.defaults.max_inflight(messages);
        self
    }

    /// Messages in flight across every connection of this server, over which every connection
    /// stops reading until a place frees: 1,024 at `Count::Default`
    /// (`Count::DEFAULT_MAX_INFLIGHT`), none at `Count::Unlimited`. As
    /// [`GatewayDefaults::server_max_inflight`](ulo_ws::GatewayDefaults::server_max_inflight).
    pub fn server_max_inflight(mut self, messages: Count) -> Self {
        self.defaults = self.defaults.server_max_inflight(messages);
        self
    }

    /// Queued outbound messages per connection, over which the gateway's `overflow` applies:
    /// 1,024 at `Count::Default`, none at `Count::Unlimited`. `Count::Max(0)` is refused in
    /// `prepare`.
    pub fn max_outbound(mut self, messages: Count) -> Self {
        self.defaults = self.defaults.max_outbound(messages);
        self
    }

    /// The keep-alive Ping's period: 30 seconds at `Bound::Default`; `Bound::Unbounded` sends
    /// none. `Bound::After(Duration::ZERO)` is refused in `prepare`.
    pub fn ping_interval(mut self, interval: Bound) -> Self {
        self.defaults = self.defaults.ping_interval(interval);
        self
    }

    /// How long a Pong may take before the connection ends as `Lost`, how long a write may wait
    /// with the peer taking none of it before the same, and how long the client's Close may take
    /// after the server's: 30 seconds at `Bound::Default`, no limit at
    /// `Bound::Unbounded`. `Bound::After(Duration::ZERO)` is refused in `prepare`.
    pub fn pong_timeout(mut self, timeout: Bound) -> Self {
        self.defaults = self.defaults.pong_timeout(timeout);
        self
    }

    /// The pages whose handshakes this server's gateways admit: a same-origin page unset, as
    /// [`GatewayDefaults::origins`](ulo_ws::GatewayDefaults::origins).
    pub fn origins(mut self, origins: impl Into<Origins>) -> Self {
        self.defaults = self.defaults.origins(origins);
        self
    }

    /// The `WWW-Authenticate` challenge of a 401 refusing a handshake whose error names none:
    /// `Bearer` unset, as [`GatewayDefaults::challenge`](ulo_ws::GatewayDefaults::challenge).
    pub fn challenge(mut self, challenge: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        self.defaults = self.defaults.challenge(challenge);
        self
    }

    /// The `Retry-After` of a 503 refusing a handshake for the server's own state: one second
    /// unset, as [`GatewayDefaults::shed_retry_after`](ulo_ws::GatewayDefaults::shed_retry_after).
    pub fn shed_retry_after(mut self, after: std::time::Duration) -> Self {
        self.defaults = self.defaults.shed_retry_after(after);
        self
    }
}

impl<L: Listener> ServerOn<L> {
    /// Every endpoint resolved, an inherited one checked against the sockets this process
    /// inherited.
    fn resolve_endpoints(&self, failures: &mut Failures) -> Vec<Endpoint> {
        let mut endpoints: Vec<Endpoint> = Vec::new();
        for spec in &self.endpoints {
            match spec.resolve() {
                Ok(endpoint) => {
                    if matches!(endpoint, Endpoint::Addr(addr) if addr.port() != 0) && endpoints.contains(&endpoint) {
                        failures.push(format!("{endpoint} is listed twice"));
                    }
                    endpoints.push(endpoint);
                }
                Err(error) => failures.push(error.to_string()),
            }
        }
        check_inherited(&endpoints, failures);
        endpoints
    }
}

/// Each inherited name `endpoints` lists, against the sockets this process inherited, as the
/// HTTP server checks them; the environment is read only when an endpoint is inherited.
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

fn connection_timeout(bound: Bound) -> Option<Duration> {
    match bound {
        Bound::Default => Some(DEFAULT_CONNECTION_TIMEOUT),
        Bound::After(after) => Some(after),
        Bound::Unbounded => None,
    }
}

impl<L: Listener> ulo::Server for ServerOn<L> {
    type Transport = Ws;

    async fn prepare(&mut self, mounted: Mounted<'_, Ws>) -> Result<(), BoxError> {
        let mut failures = Failures::new();
        failures.extend(zero_bound("header_timeout", self.header_timeout, "close every connection before its upgrade request"));
        failures.extend(zero_bound("handshake_timeout", self.handshake_timeout, "drop every TLS connection before its handshake"));
        let table = GatewayTable::own_port(NAME, &mounted, &self.defaults, &mut failures);
        let endpoints = self.resolve_endpoints(&mut failures);
        let tls = match &self.tls {
            None => None,
            Some(tls) => match tls.load(&[b"http/1.1".as_slice()]) {
                Ok(config) => Some(config),
                Err(error) => {
                    failures.push(error.to_string());
                    None
                }
            },
        };
        if !failures.is_empty() {
            return Err(Box::new(failures.into_error()));
        }
        self.prepared = Some(Prepared { endpoints, tls, table });
        Ok(())
    }

    async fn bind(&mut self, mounted: Mounted<'_, Ws>) -> Result<(), BoxError> {
        let Some(Prepared { endpoints, tls, table }) = self.prepared.take() else {
            return Err(BoxError::from("the WebSocket server was bound before it was prepared"));
        };
        let listeners = ulo_net::bind_all(&endpoints)?;
        let addrs: Vec<SocketAddr> = listeners.iter().map(ulo_net::BoundListener::local_addr).collect();
        let secure = tls.is_some();
        let config = ServeConfig { handshake_timeout: connection_timeout(self.handshake_timeout), read_count: self.read_count.clone() };
        let serve = Serve::<L>::new(listeners, tls, &config, Arc::clone(mounted.runtime()))?;
        // The subscription is live before `bind` returns. A failure drops `serve` and its
        // listeners, so the server holds no socket.
        table.start().await?;
        table.bound_at(&addrs);
        self.bound = addrs.into_iter().map(|addr| BoundAddr::new(<Ws as Transport>::KEY, addr).tls(secure)).collect();
        let mut http1 = http1::Builder::new();
        http1
            .timer(RuntimeTimer::new(Arc::clone(mounted.timer())))
            .header_read_timeout(connection_timeout(self.header_timeout));
        self.running = Some(Running { serve, table, http1 });
        Ok(())
    }

    async fn serve(&self) -> Result<(), BoxError> {
        let Some(running) = &self.running else {
            return Err(BoxError::from("the WebSocket server was asked to serve before it was bound"));
        };
        let (table, http1) = (running.table.clone(), running.http1.clone());
        running.serve.run(move |accepted| connection::<L>(accepted, table.clone(), http1.clone())).await
    }

    /// The accept loop's drain beside the connections': idle ones close with 1001 at once, busy
    /// ones once their messages finish.
    async fn drain(&self, token: DrainToken) {
        if let Some(running) = &self.running {
            future::join(running.serve.drain(), running.table.drain(token)).await;
        }
    }

    async fn close(&self) -> Result<(), BoxError> {
        if let Some(running) = &self.running {
            future::join(running.serve.close(), running.table.close()).await;
        }
        Ok(())
    }

    fn bound(&self) -> Vec<BoundAddr> {
        self.bound.clone()
    }
}

/// One accepted connection: HTTP/1.1 with upgrades until it ends or upgrades, its graceful
/// shutdown started at the drain.
async fn connection<L: Listener>(accepted: Accepted<L>, table: GatewayTable, http1: http1::Builder) {
    let Accepted { io, conn, draining } = accepted;
    let peer = conn.peer;
    let service = hyper::service::service_fn(move |req: http::Request<Incoming>| {
        let table = table.clone();
        async move { Ok::<_, Infallible>(respond(&table, req, peer).await) }
    });
    let mut served = pin!(http1.serve_connection(io, service).with_upgrades());
    // The connection first: once it has ended, a graceful shutdown would have nothing to stop.
    let result = match future::select(served.as_mut(), pin!(draining.wait())).await {
        Either::Left((result, _)) => result,
        Either::Right(((), _)) => {
            served.as_mut().graceful_shutdown();
            served.await
        }
    };
    if let Err(error) = result {
        tracing::debug!(peer = ?peer, %error, "WebSocket server connection ended with an error");
    }
}

/// One request: the handshake decision written as hyper's response, and on a 101 the upgraded
/// connection handed to the driver. An HTTP/1.1 request with no `Host`, and an HTTP/1.x request
/// two readers could read differently, more than one `Host` line or a handshake carrying
/// `Transfer-Encoding` among them, are answered first, each with the HTTP server's own refusal,
/// and reach no gateway. `GatewayTable::handshake` refuses such a handshake itself, in plain text.
/// These two calls answer it first with the HTTP port's problem document, and cover a request
/// that is no handshake, which this server checks as the one reading it off the wire. HTTP/1.0
/// with no `Host` reaches the handshake, which refuses it for its version.
async fn respond(table: &GatewayTable, mut req: http::Request<Incoming>, peer: Option<SocketAddr>) -> http::Response<HttpBody> {
    if let Some(refused) = ulo_http::__private::missing_host(req.version(), req.headers()) {
        return refused;
    }
    if let Some(refused) = ulo_http::__private::ambiguous_head(req.version(), req.headers()) {
        return refused;
    }
    let pending = hyper::upgrade::on(&mut req);
    let (head, _body) = req.into_parts();
    match table.handshake(head, peer).await {
        Handshake::Switch(switch) => {
            let response = switch.response().map(|()| HttpBody::empty());
            switch.serve(async move { pending.await.map(|io| Upgraded::from_futures(FuturesIo::new(io))).map_err(BoxError::from) });
            response
        }
        Handshake::Refuse(refusal) => refusal.into_response().map(HttpBody::from),
    }
}
