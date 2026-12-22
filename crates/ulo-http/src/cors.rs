//! CORS, following the Fetch specification's CORS protocol.

use std::error::Error;
use std::fmt;
use std::time::Duration;

use http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_HEADERS,
    ACCESS_CONTROL_REQUEST_METHOD, ORIGIN, VARY,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use ulo::BoxError;

use crate::body::HttpBody;
use crate::middleware::{Middleware, Next};
use crate::request::Request;
use crate::response::Response;

/// A pre-dispatch middleware answering CORS: `m.meta::<PreDispatch>().apply_value(Cors::new()
/// .allow_origin("https://app.example").allow_credentials(true))`.
///
/// A preflight, `OPTIONS` with `Origin` and `Access-Control-Request-Method`, is answered with 204
/// and the `Access-Control-Allow-*` headers. From an origin that is not allowed it is a 204 with
/// `Vary` and none of them, which a browser takes as a failed preflight. An unscoped `Cors`
/// (`apply_value`, `apply`) answers it before routing; a scoped one (`apply_for`) runs after
/// routing, for a path its patterns match. Without a `Cors` that runs for its path, a preflight is
/// answered as any `OPTIONS`, 204 with `Allow` and no CORS headers on a route's path, which a
/// browser takes as a failed preflight. Every response it passes gets `Vary: Origin`. It never
/// sends `*` together with credentials: the specification forbids the combination, so `prepare`
/// refuses a `Cors` allowing any origin with credentials.
///
/// Write it before the other unscoped entries. The answer or the failure of an entry written before
/// it does not pass through it and carries no CORS headers, so a page cannot read an authentication
/// layer's 401. Neither do the server's 503s for a full in-flight bound and for the drain.
///
/// A preflight's `Access-Control-Allow-Methods` lists the methods the route matching its path
/// declares, in declaration order, narrowed to those [`allow_methods`](Self::allow_methods) lists
/// when it lists any: a path answering `GET` and `POST` advertises `GET, POST`, and under
/// `allow_methods([Method::GET, Method::PUT])` it advertises `GET`. When none is left the header
/// is omitted and a browser sends only a CORS-safelisted method. A preflight to a path no route
/// matches advertises the `allow_methods` list, and nothing when it is empty; so does one on
/// gRPC's stage, which has no route table.
///
/// An origin allowlist reaches no WebSocket handshake: a browser sends no preflight for one, and
/// a response header does not stop a socket opening. A gateway's handshake checks `Origin` itself,
/// against `ulo_ws::GatewayDefaults::origins` (`WsModule::origins` on the HTTP server's port),
/// which admits a same-origin page by default.
///
/// A path the app refuses before the stage runs, one holding a `.` or `..` segment or a `\`,
/// answers 400 with the headers each `Cors` declared with `apply_value` adds to a response it
/// passes, and no other entry runs: a cross-origin page reads the 400. A preflight to such a path
/// is that 400 too, which a browser takes as a failed preflight. To get CORS headers on a refused
/// path, give `Cors` to `apply_value`: a `Cors` applied by type, `apply::<Cors>()` or
/// `apply_for::<Cors>(..)`, adds nothing to that 400.
#[derive(Clone, Debug, Default)]
pub struct Cors {
    pub(crate) origins: Origins,
    pub(crate) methods: Vec<Method>,
    pub(crate) headers: AllowHeaders,
    pub(crate) expose: Vec<HeaderName>,
    pub(crate) credentials: bool,
    pub(crate) max_age: Option<Duration>,
}

#[derive(Clone, Debug, Default)]
pub(crate) enum Origins {
    /// No cross-origin request is allowed until one is set.
    #[default]
    None,
    List(Vec<String>),
    Any,
}

#[derive(Clone, Debug, Default)]
pub(crate) enum AllowHeaders {
    #[default]
    None,
    List(Vec<HeaderName>),
    /// Reflect `Access-Control-Request-Headers`.
    Any,
}

impl Cors {
    /// Allows nothing until configured.
    pub fn new() -> Self {
        Cors::default()
    }

    /// One allowed origin, echoed back when it matches; repeatable. It is compared byte for byte
    /// with the request's `Origin`, scheme, host and port, so `https://app.example/` with its
    /// trailing slash matches nothing. After [`allow_any_origin`](Self::allow_any_origin) it
    /// replaces that setting, and only the origins listed from then on are allowed.
    pub fn allow_origin(mut self, origin: impl Into<String>) -> Self {
        match &mut self.origins {
            Origins::List(list) => list.push(origin.into()),
            _ => self.origins = Origins::List(vec![origin.into()]),
        }
        self
    }

    /// Any origin: `*`, refused in `prepare` together with credentials. Replaces the origins listed
    /// before it.
    pub fn allow_any_origin(mut self) -> Self {
        self.origins = Origins::Any;
        self
    }

    /// The methods a preflight may advertise: the matched route's methods are narrowed to these,
    /// and a path no route matches advertises these alone. Repeatable, each call adding to the
    /// list. Unset, a preflight advertises the route's methods.
    pub fn allow_methods(mut self, methods: impl IntoIterator<Item = Method>) -> Self {
        self.methods.extend(methods);
        self
    }

    /// The request headers a preflight allows, as `Access-Control-Allow-Headers`; a later call
    /// replaces the list, and [`allow_any_header`](Self::allow_any_header) replaces it too. Unset,
    /// the header is omitted and a browser sends only CORS-safelisted headers.
    pub fn allow_headers(mut self, headers: impl IntoIterator<Item = HeaderName>) -> Self {
        let list: Vec<HeaderName> = headers.into_iter().collect();
        self.headers = AllowHeaders::List(list);
        self
    }

    /// Reflects the preflight's `Access-Control-Request-Headers`.
    pub fn allow_any_header(mut self) -> Self {
        self.headers = AllowHeaders::Any;
        self
    }

    /// Response headers a cross-origin page may read, as `Access-Control-Expose-Headers` on every
    /// non-preflight response to an allowed origin; repeatable, each call adding to the list.
    pub fn expose_headers(mut self, headers: impl IntoIterator<Item = HeaderName>) -> Self {
        self.expose.extend(headers);
        self
    }

    /// Whether a cross-origin request may carry cookies and credentials: `true` adds
    /// `Access-Control-Allow-Credentials: true` to every answer to an allowed origin, the
    /// preflight's included. Off by default; refused in `prepare` beside
    /// [`allow_any_origin`](Self::allow_any_origin).
    pub fn allow_credentials(mut self, allow: bool) -> Self {
        self.credentials = allow;
        self
    }

    /// How long a preflight's answer may be cached, as `Access-Control-Max-Age` in whole seconds, a
    /// fraction dropped.
    pub fn max_age(mut self, max_age: Duration) -> Self {
        self.max_age = Some(max_age);
        self
    }

    /// The configuration the specification forbids: `*` with credentials.
    pub(crate) fn check(&self) -> Result<(), CorsError> {
        if self.credentials && matches!(self.origins, Origins::Any) {
            return Err(CorsError { reason: "`*` as the allowed origin cannot be combined with credentials" });
        }
        Ok(())
    }
}

impl Cors {
    /// The `Access-Control-Allow-Origin` value for `origin`, or `None` when it is not allowed.
    /// `Any` with credentials answers `None` too: `prepare` refuses that configuration, and a
    /// `Cors` that escaped the check still never sends `*` with credentials.
    fn allowed_origin(&self, origin: &HeaderValue) -> Option<HeaderValue> {
        match &self.origins {
            Origins::None => None,
            Origins::Any if self.credentials => None,
            Origins::Any => Some(HeaderValue::from_static("*")),
            Origins::List(list) => list.iter().any(|allowed| allowed.as_bytes() == origin.as_bytes()).then(|| origin.clone()),
        }
    }

    /// `route` is the methods the route matching the path declares, `None` when none matches.
    fn preflight(&self, req: &Request, route: Option<Vec<Method>>) -> Response {
        let mut response = Response::new(HttpBody::empty());
        *response.status_mut() = StatusCode::NO_CONTENT;
        let headers = response.headers_mut();
        for name in [ORIGIN, ACCESS_CONTROL_REQUEST_METHOD, ACCESS_CONTROL_REQUEST_HEADERS] {
            vary(headers, name.as_str());
        }
        let Some(allow_origin) = req.headers().get(ORIGIN).and_then(|origin| self.allowed_origin(origin)) else {
            return response;
        };
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, allow_origin);
        if self.credentials {
            headers.insert(ACCESS_CONTROL_ALLOW_CREDENTIALS, HeaderValue::from_static("true"));
        }
        let methods = match &route {
            Some(route) if self.methods.is_empty() => list(route.iter().map(Method::as_str)),
            Some(route) => list(route.iter().filter(|method| self.methods.contains(method)).map(Method::as_str)),
            None => list(self.methods.iter().map(Method::as_str)),
        };
        if let Some(methods) = methods {
            headers.insert(ACCESS_CONTROL_ALLOW_METHODS, methods);
        }
        let allow_headers = match &self.headers {
            AllowHeaders::None => None,
            AllowHeaders::List(names) => list(names.iter().map(HeaderName::as_str)),
            AllowHeaders::Any => req.headers().get(ACCESS_CONTROL_REQUEST_HEADERS).cloned(),
        };
        if let Some(allow_headers) = allow_headers {
            headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, allow_headers);
        }
        if let Some(max_age) = self.max_age {
            headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from(max_age.as_secs()));
        }
        response
    }
}

impl Middleware for Cors {
    async fn handle(&self, req: Request, next: Next<'_>) -> Result<Response, BoxError> {
        let origin = req.headers().get(ORIGIN).cloned();
        let is_preflight =
            req.method() == Method::OPTIONS && origin.is_some() && req.headers().contains_key(ACCESS_CONTROL_REQUEST_METHOD);
        if is_preflight {
            let route = next.route_methods(req.path());
            return Ok(self.preflight(&req, route));
        }
        let mut response = next.run(req).await?;
        self.decorate(origin.as_ref(), response.headers_mut());
        Ok(response)
    }
}

impl Cors {
    /// The headers added to a response this passes, for a request whose `Origin` is `origin`:
    /// what reads no more of the request than its `Origin`, so the 400 of a path refused before
    /// the pre-dispatch stage carries them without the entry running.
    pub(crate) fn decorate(&self, origin: Option<&HeaderValue>, headers: &mut HeaderMap) {
        // On every response, a request without `Origin` included: a cache must not hand a
        // response without the allow headers to a cross-origin request.
        vary(headers, ORIGIN.as_str());
        let Some(allow_origin) = origin.and_then(|origin| self.allowed_origin(origin)) else {
            return;
        };
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, allow_origin);
        if self.credentials {
            headers.insert(ACCESS_CONTROL_ALLOW_CREDENTIALS, HeaderValue::from_static("true"));
        }
        if let Some(expose) = list(self.expose.iter().map(HeaderName::as_str)) {
            headers.insert(ACCESS_CONTROL_EXPOSE_HEADERS, expose);
        }
    }
}

/// `items` joined as one list-valued header, or `None` when there are none.
fn list<'a>(items: impl Iterator<Item = &'a str>) -> Option<HeaderValue> {
    let joined = items.collect::<Vec<_>>().join(", ");
    if joined.is_empty() {
        return None;
    }
    HeaderValue::from_str(&joined).ok()
}

/// Adds `name` to `Vary` unless a `Vary` value already lists it or is `*`.
fn vary(headers: &mut HeaderMap, name: &str) {
    let listed = headers.get_all(VARY).iter().filter_map(|value| value.to_str().ok()).any(|value| {
        value.split(',').map(str::trim).any(|item| item == "*" || item.eq_ignore_ascii_case(name))
    });
    if !listed
        && let Ok(value) = HeaderValue::from_str(name)
    {
        headers.append(VARY, value);
    }
}

/// A `Cors` configuration the Fetch specification forbids, refused in `prepare`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorsError {
    reason: &'static str,
}

const _: () = assert!(size_of::<CorsError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for CorsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid CORS configuration: {}", self.reason)
    }
}

impl Error for CorsError {}
