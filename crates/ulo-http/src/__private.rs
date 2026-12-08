//! Support for the code `ulo-http-macros` and `ulo-handler-codegen` generate, and for the sibling
//! crates that answer on HTTP's behalf: `ulo-ws`, `ulo-ws-hyper`, `ulo-http-hyper`,
//! `ulo-http-rocket` and the conformance suites. Not part of the public API: names and shapes here
//! change with their users.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;

/// `ulo_transport`, as the paths `ulo-handler-codegen` writes into a `#[handlers]` expansion name
/// it, so a crate using the attributes needs no `ulo-transport` dependency.
pub use ulo_transport as transport;

use http::{Extensions, HeaderMap, HeaderValue, StatusCode};
use ulo_transport::{CallError, ParamNotes};

use crate::backend::HttpConfig;
use crate::extract::PathCheck;
use crate::handler::{HostRead, HttpHandler};
use crate::render;
use crate::upgrade::ServingConfig;

/// The status and the headers HTTP answers `error` with: the status `WithHttpStatus` set when it is
/// 400 to 599, otherwise the kind's, and the headers that status calls for, `WWW-Authenticate`
/// with the error's own challenge on a 401, `Retry-After` from a `RetryAfter` detail on a 429 or a
/// 503. A WebSocket handshake refused under `refuse = handshake` is answered with them, and a 401
/// whose error names no challenge with [`HandshakeAnswers::challenge`]. Called by `ulo-ws`'s
/// gateway.
pub fn error_head(error: &CallError) -> (StatusCode, HeaderMap) {
    let status = render::rendered_status(error);
    let mut headers = HeaderMap::new();
    render::status_headers(error, status, None, &mut headers);
    (status, headers)
}

/// The 500 problem document an unclaimed internal error renders as, `detail` `internal error`:
/// what an embedding answers in place of an app response its host cannot carry as written. Called
/// by `ulo-http-rocket`'s response conversion.
pub fn internal_error() -> crate::Response {
    render::problem(&CallError::new(ulo_transport::ErrorKind::Internal, "internal error"), &HttpConfig::default())
}

/// The detail of the refusal of an HTTP/1.1 request carrying no `Host` field.
const NO_HOST: &str = "an HTTP/1.1 request carries no `Host`";

/// The 400 problem document a server reading requests off the wire answers an HTTP/1.1 request
/// carrying no `Host` field with (RFC 9112 §3.2, RFC 6455 §4.2.1 for a WebSocket handshake), with
/// `Connection: close`, `Routing::Unrouted` and the request's version, so the connection closes
/// whatever the client asked of it; `None` for a request of another version or carrying `Host`,
/// an empty one included. `ulo-http-hyper` and `ulo-ws-hyper` each answer with it before their
/// service reads the request; the HTTP and WebSocket conformance suites compare against it.
pub fn missing_host(version: http::Version, headers: &HeaderMap) -> Option<crate::Response> {
    if version != http::Version::HTTP_11 || headers.contains_key(http::header::HOST) {
        return None;
    }
    let mut refused = render::problem(&CallError::new(ulo_transport::ErrorKind::BadRequest, NO_HOST), &HttpConfig::default());
    refused.headers_mut().insert(http::header::CONNECTION, HeaderValue::from_static("close"));
    *refused.version_mut() = version;
    refused.extensions_mut().insert(crate::Routing::Unrouted);
    Some(refused)
}

/// The 400 problem document the `ulo_http` service answers an HTTP/1.x request with when two
/// readers could read it differently, more than one `Host` line or `Content-Length` beside
/// `Transfer-Encoding` (RFC 9112 §3.2, §6.3), or when it is a WebSocket handshake carrying
/// `Transfer-Encoding`, with `Connection: close`, `Routing::Unrouted` and the request's version;
/// `None` for any other request. The service's own check, so `ulo-ws-hyper` answers a handshake on
/// its own port exactly as the HTTP server's port does.
pub fn ambiguous_head(version: http::Version, headers: &HeaderMap) -> Option<crate::Response> {
    crate::service::ambiguous(version, headers, &HttpConfig::default())
}

/// Why `ulo_ws::GatewayTable::handshake` refuses a WebSocket handshake, a request whose `Upgrade`
/// lists `websocket`, for its head alone: an HTTP/1.1 one with no `Host` (RFC 6455 §4.2.1), an
/// HTTP/1.x one carrying more than one `Host` line or `Content-Length` beside `Transfer-Encoding`
/// (RFC 9112 §3.2, §6.3), or `Transfer-Encoding` at all, a handshake having no body. The reasons
/// are the details [`missing_host`] and [`ambiguous_head`] answer with, in the order a server
/// calling both finds them. `None` for any other head, one that is no handshake among them.
pub fn handshake_head_refusal(version: http::Version, headers: &HeaderMap) -> Option<&'static str> {
    if !crate::service::lists_websocket(headers) {
        return None;
    }
    if version == http::Version::HTTP_11 && !headers.contains_key(http::header::HOST) {
        return Some(NO_HOST);
    }
    crate::service::ambiguity(version, headers)
}

/// What the server answering a WebSocket handshake adds to its refusals, as it adds them to its
/// own errors and refusals. Each header is built when a refusal asks for it, so a handshake that
/// is not refused builds none and logs nothing for a challenge that is not a valid header value.
/// Read by `ulo-ws`'s gateway table, origin check and connection.
#[derive(Clone, Debug)]
pub struct HandshakeAnswers(Option<Arc<HttpConfig>>);

impl HandshakeAnswers {
    /// The answers of a server that is no `ulo_http` server: a standalone WebSocket server's or a
    /// host's, its `challenge` and `shed_retry_after`, each `HttpConfig::default()`'s, `Bearer`
    /// and one second, where it sets none, and no forwarded host.
    pub fn own(challenge: Option<Cow<'static, str>>, shed_retry_after: Option<Duration>) -> HandshakeAnswers {
        let mut config = HttpConfig::default();
        if let Some(challenge) = challenge {
            config.challenge = challenge;
        }
        if let Some(after) = shed_retry_after {
            config.shed_retry_after = after;
        }
        HandshakeAnswers(Some(Arc::new(config)))
    }

    /// `WWW-Authenticate` on a 401 whose error names no challenge: the server's `challenge`.
    pub fn challenge(&self) -> HeaderValue {
        match &self.0 {
            Some(config) => render::challenge_value(&config.challenge),
            None => render::challenge_value(&HttpConfig::default().challenge),
        }
    }

    /// `Retry-After` on a 503 refusing for the server's own state, the drain or a connection
    /// limit: the server's `shed_retry_after`.
    pub fn retry_after(&self) -> HeaderValue {
        match &self.0 {
            Some(config) => render::retry_after(config.shed_retry_after),
            None => render::retry_after(HttpConfig::default().shed_retry_after),
        }
    }

    /// The host a handshake from `peer` carrying `headers` addressed as the server's trusted
    /// proxy reports it, which the `Origin` check compares in place of `Host`: read only under the
    /// server's `behind_proxy`, from a peer in its ranges, and from the header it names
    /// (`X-Forwarded-Host` with `XForwardedFor`, `host=` in `Forwarded`). `None` otherwise, and
    /// always for a standalone WebSocket server, which has no such setting.
    pub fn forwarded_host(&self, headers: &HeaderMap, peer: Option<SocketAddr>) -> Option<String> {
        let config = self.0.as_ref()?;
        crate::client_ip::forwarded_host(peer, headers, config.behind_proxy.as_ref())
    }
}

/// The answers of the server whose request carries `extensions`: the `ulo_http` server or embedding
/// that handed the request to an `UpgradeHandler`, or, for a request no such server handed over,
/// a standalone WebSocket server's, `HttpConfig::default()`'s `Bearer` and one second. Called by
/// `ulo-ws`'s gateway table.
pub fn handshake_answers(extensions: &Extensions) -> HandshakeAnswers {
    HandshakeAnswers(extensions.get::<ServingConfig>().map(|serving| Arc::clone(&serving.0)))
}

/// The seal of [`HttpCarried`](crate::HttpCarried): implemented for `Http` here and for
/// `ulo_grpc::Grpc` in `ulo-grpc`, and by no other transport.
pub trait Carried {}

/// `handler` with every `Path<T>` check and `Host<T>` read its parameters noted, in their order:
/// what the `ulo-http-macros` attributes write around the handler value, `notes` collected by
/// `ulo_handler_codegen::emit::notes`.
pub fn noted(mut handler: HttpHandler, notes: &ParamNotes) -> HttpHandler {
    handler.path_checks.extend(notes.of::<PathCheck>().copied());
    handler.host_reads.extend(notes.of::<HostRead>().copied());
    handler
}

/// `query`, an absent one read as empty, as `T` by `Query<T>`'s rules, a failure redacted through
/// `app`: a WebSocket handshake's `UpgradeHead::query`, in `ulo-ws`.
pub fn query<T: DeserializeOwned>(query: Option<&str>, app: &ulo::AppHandle) -> Result<T, ulo_transport::ExtractError> {
    crate::extract::decode_query(query, app)
}
