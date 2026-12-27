//! Client modules: a tonic-generated client bound under its own type, its channel connected
//! lazily, so `connect` does no network I/O; and [`outgoing`], which carries the calling
//! execution's deadline and trace context onto a request.

use std::hash::{Hash, Hasher};
use std::io;
use std::marker::PhantomData;
use std::task::{Context, Poll};
use std::time::Duration;

use http::Uri;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tonic::transport::{Channel, Endpoint};
use ulo::{BoxError, BoxFuture, Dep, ExecutionRef, Module, ModuleDef, ModuleIdentity};
use ulo_net::rustls::pki_types::ServerName;

/// The roots an `https` [`GrpcEndpoint`] is verified against, shared with the TCP link's
/// `client_tls`.
pub use ulo_net::ClientTls;

/// A tonic client built over a channel, which [`GrpcClientModule`] binds. `ulo-build` writes the
/// impl for every client it generates, `UserServiceClient<Channel>`, as
/// `UserServiceClient::new(channel)`; a hand-written client implements it the same way.
pub trait GrpcClient: Send + Sync + 'static {
    /// The client over `channel`, which connects on its first call. Called once, when the app
    /// connects; the bound client is shared, and each caller clones it to call.
    fn from_channel(channel: Channel) -> Self;
}

/// A module binding the client `C` as a singleton and exporting it, injected as `Dep<C>`; keyed
/// with [`Module::keyed`] so two endpoints of one service coexist, injected as `Dep<C, Q>`.
///
/// The URI is checked when the app wires, one [`GrpcEndpoint::new`] does not take failing `wire()`
/// with the other wiring errors.
/// The TLS roots are loaded and the channel built when the app connects, a failure there failing
/// `connect()`; the channel opens its connection on the first call, so a peer that is down fails
/// the call and not the startup. Two imports with the same client type and endpoint are one
/// module; two endpoints are two.
///
/// ```
/// use ulo::{Module, ModuleDef};
/// use ulo_grpc::tonic::transport::Channel;
/// use ulo_grpc::{ClientTls, GrpcClient, GrpcClientModule, GrpcEndpoint};
///
/// // `ulo-build` writes this impl for `pb::user_service_client::UserServiceClient<Channel>`.
/// #[derive(Clone)]
/// pub struct UsersClient(Channel);
///
/// impl GrpcClient for UsersClient {
///     fn from_channel(channel: Channel) -> Self {
///         UsersClient(channel)
///     }
/// }
///
/// pub struct UsersApi;
///
/// fn register(m: &mut ModuleDef<'_>) {
///     let endpoint = GrpcEndpoint::new("https://users.internal:443").tls(ClientTls::system_roots());
///     m.import(GrpcClientModule::<UsersClient>::for_root(endpoint).keyed::<UsersApi>());
/// }
/// # let _ = register;
/// ```
///
/// A controller then takes `users: Dep<UsersClient, UsersApi>` and calls
/// `(*self.users).clone().get_user(ulo_grpc::outgoing(&exec, request)?)` on a generated client.
pub struct GrpcClientModule<C> {
    pub(crate) endpoint: GrpcEndpoint,
    pub(crate) _client: PhantomData<fn() -> C>,
}

impl<C: GrpcClient> GrpcClientModule<C> {
    /// The module binding `C` over a channel to `endpoint`.
    pub fn for_root(endpoint: GrpcEndpoint) -> Self {
        GrpcClientModule { endpoint, _client: PhantomData }
    }
}

impl<C: GrpcClient> Module for GrpcClientModule<C> {
    fn identity(&self) -> ModuleIdentity {
        let key = ClientKey::<C> { uri: self.endpoint.uri.clone(), tls: self.endpoint.tls.clone(), _client: PhantomData };
        ModuleIdentity::of_value(&key).label("GrpcClientModule")
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.try_value(ClientEndpoint::<C>::parse(&self.endpoint));
        m.try_singleton(|endpoint: Dep<ClientEndpoint<C>>| async move { endpoint.connect() });
        m.export::<C>();
    }
}

/// Where a client connects: the URI and its TLS. The URI is checked when the app wires, so one that
/// fails is reported with the wiring errors. The scheme decides whether the client speaks
/// TLS: an `https` URI does, trusting the roots [`tls`](Self::tls) names or else the platform's, as
/// `ClientTls::system_roots()` does, and an `http` URI connects in plaintext, `tls` set on it
/// failing `wire()`. `Debug` prints the URI as `ulo::secrets::setting_url` reports it, since a URI
/// can carry a credential in its userinfo or query.
#[derive(Clone)]
pub struct GrpcEndpoint {
    pub(crate) uri: String,
    pub(crate) tls: Option<ClientTls>,
}

impl std::fmt::Debug for GrpcEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrpcEndpoint").field("uri", &ulo::secrets::setting_url(&self.uri)).field("tls", &self.tls).finish()
    }
}

impl GrpcEndpoint {
    /// The endpoint at `uri`, with no TLS setting of its own: `http://host:port`,
    /// `https://host:port`, or `unix:/path` for a Unix socket. Only `https` speaks TLS; another
    /// scheme with a host is dialled in plaintext. Nothing is checked here; a URI with no scheme or
    /// no host, `users.internal:443` or `/users`, fails `wire()`.
    pub fn new(uri: impl Into<String>) -> Self {
        GrpcEndpoint { uri: uri.into(), tls: None }
    }

    /// The roots an `https` endpoint is verified against: `ClientTls::system_roots()`,
    /// `ClientTls::ca_pem(..)` for a private CA, or a rustls configuration through
    /// `ClientTls::from_config(..)`, a client certificate among what it can carry. The roots are
    /// loaded when the app connects, with `h2` as the ALPN protocol, a store or PEM that does not
    /// load failing `connect()`. Unset, an `https` URI trusts the platform's roots; set on an
    /// `http` URI, it fails `wire()`.
    pub fn tls(mut self, tls: ClientTls) -> Self {
        self.tls = Some(tls);
        self
    }
}

/// The TLS of an `https` endpoint's connections, under the configuration a [`ClientTls`] loaded:
/// the TCP connect tonic's own connector makes, hyper-util's `HttpConnector` with `TCP_NODELAY`
/// set, falling back from one resolved address family to the other after 300 ms, then the
/// handshake, the server's certificate checked against the URI's host.
#[derive(Clone)]
struct TlsConnect {
    tcp: HttpConnector,
    connector: TlsConnector,
    name: ServerName<'static>,
}

impl TlsConnect {
    fn new(connector: TlsConnector, name: ServerName<'static>) -> TlsConnect {
        let mut tcp = HttpConnector::new();
        tcp.set_nodelay(true);
        TlsConnect { tcp, connector, name }
    }
}

impl tower::Service<Uri> for TlsConnect {
    type Response = TokioIo<TlsStream<TcpStream>>;
    type Error = io::Error;
    type Future = BoxFuture<'static, io::Result<Self::Response>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.tcp.poll_ready(cx).map_err(io::Error::other)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let tcp = self.tcp.call(uri);
        let connector = self.connector.clone();
        let name = self.name.clone();
        Box::pin(async move {
            let tcp = tcp.await.map_err(io::Error::other)?.into_inner();
            Ok(TokioIo::new(connector.connect(name, tcp).await?))
        })
    }
}

const HTTPS_PORT: u16 = 443;

/// A URI's host as a certificate name takes it: an IPv6 literal without the brackets the URI
/// writes around it.
fn unbracketed(host: &str) -> &str {
    host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(host)
}

/// `request` with `grpc-timeout` set from `exec`'s remaining deadline and `exec`'s trace context
/// written as `traceparent` and `tracestate`, the context written whether or not the execution
/// has a deadline. There is no ambient execution, so nothing forwards a deadline or a context on
/// its own: a call made without `outgoing` carries neither.
///
/// ```ignore
/// # // reason: needs a generated client and a live endpoint
/// let user = users.get_user(ulo_grpc::outgoing(&exec, ulo_grpc::tonic::Request::new(query))?).await?;
/// ```
///
/// A request that sets `traceparent` itself, on an execution carrying a trace context, fails here
/// as INVALID_ARGUMENT with an `ErrorInfo` detail, domain `ulo.grpc` and reason `reserved_header`
/// (the message prefixed `reserved_header:`), and so does one that sets `tracestate` when the
/// context is `Received`: the context is forwarded as it arrived, and only
/// a participant, whose `TraceSource` originated the context, may add an entry. Into an
/// `Originated` context the caller's `tracestate` entries are merged. An execution carrying no
/// context, a `TraceMode::Off` app's among them, leaves both as ordinary metadata. The RPC client
/// refuses the same two cases as `BadRequest` with the reason `"reserved_header"`.
///
/// A deadline already passed fails here, DEADLINE_EXCEEDED, so the call is never made: sent with
/// the shortest `grpc-timeout`, it would reach a callee that can run its handler while the caller
/// is told it timed out. A deadline further off than `99999999H`, about 11,415 years and the
/// longest the grammar holds, is sent as that. The remaining time is read on tokio's clock, which
/// `ulo-runtime-tokio`'s `Timer` reads too.
///
/// The remaining time is read here, before the request reaches the client's `Channel`, and a
/// `Channel` connects lazily, driven by the request it holds: on a new or re-established
/// connection the callee is given up to the connect's length beyond the caller's deadline.
pub fn outgoing<T>(exec: &ExecutionRef, mut request: tonic::Request<T>) -> Result<tonic::Request<T>, tonic::Status> {
    if let Some(context) = exec.trace() {
        crate::trace::reserved(context, request.metadata())?;
        crate::trace::inject(context, request.metadata_mut());
    }
    let Some(deadline) = exec.deadline() else { return Ok(request) };
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now().into_std());
    if remaining.is_zero() {
        return Err(tonic::Status::deadline_exceeded("the calling execution's deadline has passed"));
    }
    Ok(timed(request, remaining))
}

/// The longest `grpc-timeout`, `99999999H`.
const LONGEST: Duration = Duration::from_secs(99_999_999 * 3600);

/// `request` with `grpc-timeout` written for `remaining`. tonic writes the finest unit whose
/// amount fits eight digits, truncated, and panics for a duration longer than `99999999H`, so
/// `remaining` is held to that first.
fn timed<T>(mut request: tonic::Request<T>, remaining: Duration) -> tonic::Request<T> {
    request.set_timeout(remaining.clamp(Duration::from_nanos(1), LONGEST));
    request
}

/// The module's identity: the client type and the endpoint, so two endpoints of one client are two
/// modules and one endpoint imported twice is one.
struct ClientKey<C> {
    uri: String,
    tls: Option<ClientTls>,
    _client: PhantomData<fn() -> C>,
}

impl<C> Clone for ClientKey<C> {
    fn clone(&self) -> Self {
        ClientKey { uri: self.uri.clone(), tls: self.tls.clone(), _client: PhantomData }
    }
}

impl<C> PartialEq for ClientKey<C> {
    fn eq(&self, other: &Self) -> bool {
        self.uri == other.uri && self.tls == other.tls
    }
}

impl<C> Eq for ClientKey<C> {}

impl<C> Hash for ClientKey<C> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.uri.hash(state);
        self.tls.hash(state);
    }
}

/// The parsed endpoint, bound unexported beside the client it builds.
struct ClientEndpoint<C> {
    endpoint: Endpoint,
    /// Set for an `https` URI, the platform's roots where the endpoint named none.
    tls: Option<ClientTls>,
    _client: PhantomData<fn() -> C>,
}

impl<C: GrpcClient> ClientEndpoint<C> {
    fn parse(endpoint: &GrpcEndpoint) -> Result<Self, BoxError> {
        let shown = ulo::secrets::setting_url(&endpoint.uri);
        let parsed = Endpoint::from_shared(endpoint.uri.clone()).map_err(|error| BoxError::from(format!("`{shown}` is not a gRPC endpoint URI: {error}")))?;
        // tonic takes a URI without a scheme or a host and fails every call on it. It dials any
        // scheme that has a host. A `unix:` URI names a socket path and carries neither.
        let dialable = match endpoint.uri.strip_prefix("unix:") {
            Some(path) => !path.trim_start_matches("//").is_empty(),
            None => parsed.uri().scheme().is_some() && parsed.uri().host().is_some_and(|host| !host.is_empty()),
        };
        if !dialable {
            return Err(format!("`{shown}` is not a gRPC endpoint URI: write `http://host:port`, `https://host:port` or `unix:/path`").into());
        }
        let https = parsed.uri().scheme_str() == Some("https");
        if !https && endpoint.tls.is_some() {
            return Err(format!("the gRPC endpoint `{shown}` sets `tls` on a URI that is not `https`; a client speaks TLS to an `https` URI").into());
        }
        let tls = https.then(|| endpoint.tls.clone().unwrap_or_else(ClientTls::system_roots));
        Ok(ClientEndpoint { endpoint: parsed, tls, _client: PhantomData })
    }

    /// The client over a lazily connected channel. Loading the roots reads the platform's trust
    /// store, so it happens here, when the app connects, and not where the module registers.
    fn connect(&self) -> Result<C, BoxError> {
        let Some(tls) = &self.tls else { return Ok(C::from_channel(self.endpoint.connect_lazy())) };
        let config = tls.load(&[b"h2"])?;
        let uri = self.endpoint.uri();
        let host = uri.host().map(unbracketed).ok_or_else(|| format!("the gRPC endpoint `{}` names no host", ulo::secrets::setting_url(&uri.to_string())))?;
        let name = ServerName::try_from(host.to_owned()).map_err(|error| format!("the gRPC endpoint's host `{host}` is no name a TLS certificate can carry: {error}"))?;
        // tonic wraps a channel to an `https` URI in a TLS connector of its own, which takes no
        // rustls configuration, so it is handed the URI with the `http` scheme and the port
        // written out, and `TlsConnect` speaks the TLS; the origin keeps the `https` URI, which
        // every request names.
        let authority = format!("{}:{}", uri.host().unwrap_or(host), uri.port_u16().unwrap_or(HTTPS_PORT));
        let path = uri.path_and_query().map_or("/", |path| path.as_str());
        let dialled = Endpoint::from_shared(format!("http://{authority}{path}"))?.origin(uri.clone());
        Ok(C::from_channel(dialled.connect_with_connector_lazy(TlsConnect::new(TlsConnector::from(config), name))))
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::time::Duration;

    use http::{HeaderMap, HeaderValue};

    use super::{LONGEST, timed};
    use crate::dispatch::grpc_timeout;

    const HOUR: Duration = Duration::from_secs(3600);

    /// What one unit of `unit` is.
    fn unit_of(unit: &str) -> Duration {
        match unit {
            "H" => HOUR,
            "M" => Duration::from_secs(60),
            "S" => Duration::from_secs(1),
            "m" => Duration::from_millis(1),
            "u" => Duration::from_micros(1),
            "n" => Duration::from_nanos(1),
            other => panic!("not a unit: {other:?}"),
        }
    }

    /// The named durations, then a pseudo-random sample spread over every magnitude a `Duration`
    /// holds, the same on every run.
    fn sweep() -> Vec<Duration> {
        let mut durations = vec![
            Duration::from_nanos(1),
            Duration::from_nanos(999),
            Duration::from_micros(1) + Duration::from_nanos(1),
            Duration::from_millis(1) - Duration::from_nanos(1),
            Duration::from_nanos(99_999_999),
            Duration::from_nanos(100_000_001),
            Duration::from_secs(1),
            Duration::from_secs(60),
            HOUR,
            HOUR * 24,
            HOUR * 24 * 100,
            LONGEST,
            LONGEST + Duration::from_nanos(1),
            LONGEST + HOUR,
            Duration::from_secs(u64::MAX / 1000),
            Duration::MAX,
        ];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..2000 {
            let nanos = next() >> (next() % 64);
            durations.push(Duration::from_nanos(nanos.max(1)));
            let secs = next() >> (next() % 64);
            durations.push(Duration::new(secs, (next() % 1_000_000_000) as u32));
        }
        durations
    }

    /// What `outgoing` writes for `remaining`, decoded as the server reads it, or what went wrong.
    fn encode(remaining: Duration) -> Result<(String, Duration), String> {
        let request = catch_unwind(AssertUnwindSafe(|| timed(tonic::Request::new(()), remaining)))
            .map_err(|panic| format!("panicked: {:?}", panic.downcast_ref::<&str>().copied().or(panic.downcast_ref::<String>().map(String::as_str))))?;
        let value = request.metadata().get("grpc-timeout").ok_or("no `grpc-timeout` written")?.to_str().map_err(|error| error.to_string())?.to_owned();
        let (digits, unit) = value.split_at(value.len().saturating_sub(1));
        if digits.is_empty() || digits.len() > 8 || !digits.bytes().all(|byte| byte.is_ascii_digit()) || !"HMSmun".contains(unit) || unit.is_empty() {
            return Err(format!("{value:?} is off the grammar"));
        }
        let mut headers = HeaderMap::new();
        headers.insert("grpc-timeout", HeaderValue::from_str(&value).map_err(|error| error.to_string())?);
        match grpc_timeout(&headers) {
            Ok(Some(decoded)) => Ok((value, decoded)),
            other => Err(format!("{value:?} read back as {other:?}")),
        }
    }

    /// Every duration is written on the grammar, at most eight digits and one of `H M S m u n`,
    /// never as zero, and read back by the server no more than one unit away, or as the longest
    /// value the grammar holds when it is longer than that. A zero remainder is written as the
    /// shortest positive value.
    #[test]
    fn every_remaining_time_is_written_on_the_grammar_and_never_as_zero() {
        let mut failures = Vec::new();
        for remaining in sweep() {
            match encode(remaining) {
                Err(why) => failures.push(format!("{remaining:?}: {why}")),
                Ok((value, decoded)) => {
                    let unit = unit_of(&value[value.len() - 1..]);
                    let close = if remaining > LONGEST { decoded == LONGEST } else { remaining.abs_diff(decoded) < unit };
                    if decoded.is_zero() || !close {
                        failures.push(format!("{remaining:?}: written {value:?}, read back as {decoded:?}"));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{} of the sweep's durations failed, the first ten: {:#?}", failures.len(), &failures[..failures.len().min(10)]);
        assert_eq!(encode(Duration::ZERO).map(|(value, _)| value), Ok("1n".to_owned()), "a zero remainder");
    }

    struct Root;

    impl ulo::Module for Root {
        fn identity(&self) -> ulo::ModuleIdentity {
            ulo::ModuleIdentity::of_type::<Self>()
        }

        fn register(&self, _m: &mut ulo::ModuleDef<'_>) {}
    }

    fn context(state: &str) -> ulo::TraceContext {
        ulo::TraceContext::new([1; 16], [2; 8], 1, ulo::TraceState::parse([state])).expect("a valid context")
    }

    fn request(metadata: &[(&'static str, &'static str)]) -> tonic::Request<()> {
        let mut request = tonic::Request::new(());
        for (name, value) in metadata {
            // Parsed rather than `from_static`, which refuses an upper-case name instead of
            // folding it, so a test can write `TraceParent` as a caller's code could.
            let key = tonic::metadata::MetadataKey::from_bytes(name.as_bytes()).expect("a metadata name");
            request.metadata_mut().insert(key, value.parse().expect("a metadata value"));
        }
        request
    }

    /// What `outgoing` makes of `metadata` set by the caller, within an execution carrying the
    /// context `trace` names: `Received` is the inbound one, `Originated` is a `TraceSource`'s.
    async fn through(origin: Option<ulo::TraceOrigin>, metadata: &[(&'static str, &'static str)]) -> Result<tonic::Request<()>, tonic::Status> {
        let app = ulo::App::builder(Root)
            .timer(ulo_runtime_tokio::Timer::current())
            .wire()
            .expect("the app wires")
            .connect()
            .await
            .expect("the app connects");
        let options = match origin {
            Some(ulo::TraceOrigin::Received) => ulo::ExecOptions::new().trace(context("up=1")),
            _ => ulo::ExecOptions::new(),
        };
        let answer = app
            .execute(options, async |exec| {
                if origin == Some(ulo::TraceOrigin::Originated) {
                    exec.set_trace(context("own=1"));
                }
                super::outgoing(&exec.handle(), request(metadata))
            })
            .await
            .expect("the execution opens");
        let _ = app.close(ulo::Signal::new("test")).await;
        answer
    }

    fn reserved(refused: Result<tonic::Request<()>, tonic::Status>) {
        let status = refused.expect_err("the request is refused");
        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
        let info = tonic_types::StatusExt::get_details_error_info(&status).expect("the refusal carries an ErrorInfo detail");
        assert_eq!(info.reason, "reserved_header");
        assert_eq!(info.domain, "ulo.grpc");
    }

    /// A caller's `traceparent` is refused on a received context and on an originated one.
    #[tokio::test]
    async fn a_caller_s_traceparent_is_refused() {
        const SET: (&str, &str) = ("traceparent", "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01");
        for origin in [ulo::TraceOrigin::Received, ulo::TraceOrigin::Originated] {
            reserved(through(Some(origin), &[SET]).await);
        }
    }

    /// tonic folds a metadata name to lower case where it is parsed and keeps no other spelling,
    /// so `TraceParent` and `TRACESTATE` meet the lower-case lookup and are refused too.
    #[tokio::test]
    async fn a_caller_s_traceparent_in_another_case_is_refused() {
        const SET: (&str, &str) = ("TraceParent", "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01");
        reserved(through(Some(ulo::TraceOrigin::Received), &[SET]).await);
        reserved(through(Some(ulo::TraceOrigin::Received), &[("TRACESTATE", "vendor=1")]).await);
    }

    /// A caller's `tracestate` is refused on a received context, which is forwarded as it arrived.
    #[tokio::test]
    async fn a_caller_s_tracestate_is_refused_on_a_received_context() {
        reserved(through(Some(ulo::TraceOrigin::Received), &[("tracestate", "vendor=1")]).await);
    }

    /// A caller's `tracestate` on an originated context is merged at the left, not refused.
    #[tokio::test]
    async fn a_caller_s_tracestate_is_merged_into_an_originated_context() {
        let sent = through(Some(ulo::TraceOrigin::Originated), &[("tracestate", "vendor=1")]).await.expect("the request is not refused");
        let state = sent.metadata().get("tracestate").and_then(|value| value.to_str().ok());
        assert_eq!(state, Some("vendor=1,own=1"));
    }

    /// With no trace context in the execution both are ordinary metadata.
    #[tokio::test]
    async fn without_a_context_both_headers_are_ordinary_metadata() {
        let sent = through(None, &[("traceparent", "x"), ("tracestate", "vendor=1")]).await.expect("the request is not refused");
        assert_eq!(sent.metadata().get("traceparent").and_then(|v| v.to_str().ok()), Some("x"));
        assert_eq!(sent.metadata().get("tracestate").and_then(|v| v.to_str().ok()), Some("vendor=1"));
    }

    #[test]
    fn a_uri_with_no_scheme_or_no_host_is_refused() {
        use tonic::transport::Channel;

        use super::{ClientEndpoint, GrpcClient, GrpcEndpoint};

        struct Probe;
        impl GrpcClient for Probe {
            fn from_channel(_: Channel) -> Self {
                Probe
            }
        }

        let parse = |uri: &str| ClientEndpoint::<Probe>::parse(&GrpcEndpoint::new(uri)).map(drop);
        for uri in ["users.internal:443", "localhost:50051", "users", "/users", "//users:443", "http:/users", "http://:50051", "unix:", "unix://"] {
            assert!(parse(uri).is_err(), "`{uri}` was taken");
        }
        for uri in ["http://users:50051", "https://users.internal", "http://[::1]:50051/svc", "grpc://users:50051", "unix:/tmp/users.sock", "unix:///tmp/users.sock"] {
            let parsed = parse(uri);
            assert!(parsed.is_ok(), "`{uri}` was refused: {:?}", parsed.err());
        }
    }

    /// A credential in the URI's userinfo or query prints nowhere a wiring error or `Debug` reaches.
    #[test]
    fn an_endpoint_prints_its_uri_without_userinfo_or_query() {
        use tonic::transport::Channel;

        use super::{ClientEndpoint, GrpcClient, GrpcEndpoint};

        struct Probe;
        impl GrpcClient for Probe {
            fn from_channel(_: Channel) -> Self {
                Probe
            }
        }

        let endpoint = GrpcEndpoint::new("https://user:s3cr3t@orders:50051/svc?key=s3cr3t2");
        for text in [format!("{endpoint:?}"), format!("{endpoint:#?}")] {
            assert!(!text.contains("s3cr3t"), "the credential appears in {text}");
            assert!(text.contains("orders:50051"), "the host is kept: {text}");
        }
        let bad = GrpcEndpoint::new("http://u:s3cr3t@bad host/?key=s3cr3t2");
        let message = ClientEndpoint::<Probe>::parse(&bad).err().expect("a space in the host is refused").to_string();
        assert!(!message.contains("s3cr3t"), "the credential appears in {message}");
    }
}
