use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use http::{HeaderMap, Method, Uri};
use ulo::{AppHandle, ExecutionRef, Ext, Extensions, LookupError, MountedHandler, Timer};

use crate::backend::HttpConfig;
use crate::body::HttpBody;
use crate::request::ConnInfo;
use crate::transport::{Http, RequestHead};

/// The per-request context: `Clone + Send + Sync`, every clone the same request. It holds an
/// `ExecutionRef`, the request head, the matched route and its path parameters, the client
/// address, a take-once body slot and an interior-mutable response-head writer.
///
/// A guard reads and writes through it: `cx.head()`, `cx.extensions().insert(..)`,
/// `cx.exec().handler()`. A handler takes it as a parameter. A streaming reply holds a clone, through
/// which it reads the execution and observes its cancellation while the stream runs; the service
/// holds the execution itself until the body is dropped.
#[derive(Clone)]
pub struct HttpCx {
    pub(crate) inner: Arc<CxInner>,
}

pub(crate) struct CxInner {
    pub(crate) exec: ExecutionRef,
    pub(crate) app: AppHandle,
    pub(crate) head: Arc<RequestHead>,
    pub(crate) conn: ConnInfo,
    /// `None` for a request that matched no route, whose context the global error handlers read.
    pub(crate) route: Option<MatchedRoute>,
    pub(crate) body: Mutex<BodySlot>,
    /// Merged into the response's headers when it is written, the reply's own winning.
    pub(crate) response_headers: Mutex<HeaderMap>,
    pub(crate) config: Arc<HttpConfig>,
    /// The embedding's normalized `.nested_at` prefix; empty otherwise.
    pub(crate) mount: Arc<str>,
    pub(crate) timer: Arc<dyn Timer>,
}

/// The request body's slot. A request always carries a body, empty or not, so a dispatch context
/// starts `Unread`, and a body extractor finding `Taken` knows the server took it rather than the
/// client sending none. A context built for the error handlers after the body is out of reach, a
/// route timeout's or a pre-dispatch failure's, is `Absent`.
pub(crate) enum BodySlot {
    Unread(HttpBody),
    Taken,
    Absent,
}

impl BodySlot {
    pub(crate) fn new(body: Option<HttpBody>) -> BodySlot {
        body.map_or(BodySlot::Absent, BodySlot::Unread)
    }
}

/// Why the slot held no body.
pub(crate) enum NoBody {
    Taken,
    Absent,
}

/// The route a request matched.
pub(crate) struct MatchedRoute {
    pub(crate) handler: MountedHandler<Http>,
    /// The route pattern as written, prefix applied: `/users/{id}`.
    pub(crate) pattern: Arc<str>,
    pub(crate) params: PathParams,
    /// The server's body limit, or the route's `#[meta(MaxBody(..))]`.
    pub(crate) max_body: u64,
}

/// A matched route's path parameters, percent-decoded but for `%2F`, which stays as sent, in the
/// order the pattern names them. `Debug` prints the names and no value, since a route is where a
/// token ends up when it is placed in a path.
///
/// Every value is UTF-8: a request whose parameter decodes to bytes that are not is answered 400
/// before its handler runs, so a handler never reads one.
#[derive(Clone, Default)]
pub struct PathParams {
    pub(crate) pairs: Vec<(Arc<str>, String)>,
    /// The first parameter whose decoded bytes are not UTF-8, which `dispatch` answers 400.
    pub(crate) undecodable: Option<Arc<str>>,
}

impl std::fmt::Debug for PathParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.pairs.iter().map(|(name, _)| &**name)).finish()
    }
}

impl PathParams {
    /// The value of the parameter `name`; `None` when the pattern names no such parameter.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.pairs.iter().find(|(key, _)| &**key == name).map(|(_, value)| value.as_str())
    }

    /// Every parameter as `(name, value)`, in the order the pattern names them.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.pairs.iter().map(|(key, value)| (&**key, value.as_str()))
    }

    /// The number of parameters the pattern names.
    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    /// Whether the pattern names no parameter.
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Records `name`'s decoded value, `None` when its bytes are not UTF-8.
    pub(crate) fn capture(&mut self, name: &Arc<str>, value: Option<std::borrow::Cow<'_, str>>) {
        match value {
            Some(value) => self.pairs.push((Arc::clone(name), value.into_owned())),
            None => {
                self.undecodable.get_or_insert_with(|| Arc::clone(name));
            }
        }
    }
}

impl HttpCx {
    /// The request head as the pre-dispatch stage left it, a rewritten path included: the head
    /// the seeded `Dep<RequestHead>` input reads in the same guard, interceptor, handler or error
    /// handler.
    pub fn head(&self) -> &RequestHead {
        &self.inner.head
    }

    /// The request method.
    pub fn method(&self) -> &Method {
        self.inner.head.method()
    }

    /// The request target as the pre-dispatch stage left it, the one routing matched.
    pub fn uri(&self) -> &Uri {
        self.inner.head.uri()
    }

    /// The request target as the app received it, before any pre-dispatch entry rewrote it, as
    /// [`RequestHead::received_uri`] answers it: for an access log, or a redirect back to what the
    /// client asked for.
    pub fn received_uri(&self) -> &Uri {
        self.inner.head.received_uri()
    }

    /// The request headers as the pre-dispatch stage left them.
    pub fn headers(&self) -> &HeaderMap {
        self.inner.head.headers()
    }

    /// The matched route's pattern, the controller's prefix applied: `/users/{id}`. `None` on a
    /// miss. An embedded app nested under a prefix routes on the path without it, so this is the
    /// pattern without the [`mount_prefix`](Self::mount_prefix).
    pub fn route(&self) -> Option<&str> {
        self.inner.route.as_ref().map(|route| &*route.pattern)
    }

    /// Where the host mounted the app: the embedding's `.nested_at` prefix with a leading `/` and
    /// no trailing one, `/api`, and empty for an app that is not nested, on a backend included.
    /// The host strips it before the app sees the request, so a `Location` the client follows is
    /// `format!("{}{path}", cx.mount_prefix())` for an app path starting with `/`, which never
    /// doubles a slash.
    pub fn mount_prefix(&self) -> &str {
        &self.inner.mount
    }

    /// One path parameter of the matched route, percent-decoded but for `%2F`, which stays as sent.
    /// A parameter whose decoded bytes are not UTF-8 has no value here, in a guard or an
    /// interceptor; the call then fails 400 in place of the handler.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.inner.route.as_ref()?.params.get(name)
    }

    /// Every path parameter of the matched route; `None` on a miss.
    pub fn params(&self) -> Option<&PathParams> {
        self.inner.route.as_ref().map(|route| &route.params)
    }

    /// The execution this request runs in: its extensions, its cancellation and the container
    /// lookups scoped to it.
    pub fn exec(&self) -> &ExecutionRef {
        &self.inner.exec
    }

    /// The execution's extensions, where a guard or middleware writes a value for the handler to
    /// read as `Ext<T>`.
    pub fn extensions(&self) -> &Extensions {
        self.inner.exec.extensions()
    }

    /// The extension `T` a guard or middleware wrote, as `Ext<T>` reads it.
    pub fn ext<T: Send + Sync + 'static>(&self) -> Result<Ext<T>, LookupError> {
        self.inner.exec.resolver().ext::<T>()
    }

    /// The request body, once: a second take, or a take after a body extractor, is `None`. It is
    /// `None` too in an error handler running for the route's timeout or for a pre-dispatch entry's
    /// failure, whose context holds no body.
    ///
    /// A guard or interceptor that takes it leaves none for the handler, whose body extractor then
    /// fails with `ExtractError::BodyTaken`, answered 500 and logged at `warn` naming the
    /// extractor; `Option<Json<T>>` fails the same way rather than reading `None`.
    ///
    /// The body is held to the route's [`MaxBody`](crate::MaxBody), else the server's `max_body`,
    /// as the body extractors are, the bytes a pre-dispatch entry read before it counted: a frame
    /// that takes the count past the limit, or a declared length over it, ends the body with an
    /// `ExtractError::TooLarge` naming `body`, boxed. A guard or interceptor returning that error
    /// with `?` answers 413 unless an error handler claims it.
    pub fn take_body(&self) -> Option<HttpBody> {
        self.take_unread().ok()
    }

    /// The body, leaving `Taken` in its place, or why there is none.
    pub(crate) fn take_unread(&self) -> Result<HttpBody, NoBody> {
        let mut slot = self.inner.body.lock().unwrap_or_else(PoisonError::into_inner);
        match std::mem::replace(&mut *slot, BodySlot::Taken) {
            BodySlot::Unread(body) => Ok(body),
            BodySlot::Taken => Err(NoBody::Taken),
            BodySlot::Absent => {
                *slot = BodySlot::Absent;
                Err(NoBody::Absent)
            }
        }
    }

    /// Headers merged into the response when it is written; the reply's own headers win.
    pub fn response_headers(&self) -> MutexGuard<'_, HeaderMap> {
        self.inner.response_headers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The address of the peer the request arrived from, which behind a reverse proxy is the
    /// proxy; [`client_ip`](Self::client_ip) is the client's.
    pub fn client_addr(&self) -> Option<SocketAddr> {
        self.inner.conn.peer
    }

    /// The client's address behind the server's `behind_proxy`, for an audit log, a per-client
    /// limit or anything else that needs who sent the request rather than who connected. `None`
    /// when the request carries no peer address, an embedding whose host supplies none.
    ///
    /// Unset, the peer is the client and no header is read. Set, a peer outside every trusted
    /// range is the client, its headers unread. Behind a trusted peer the hops of the header
    /// `behind_proxy` names, [`ProxyHeader::Forwarded`](crate::ProxyHeader::Forwarded) (RFC
    /// 7239) or [`ProxyHeader::XForwardedFor`](crate::ProxyHeader::XForwardedFor), are read, each
    /// field line in order as one list, and the other header is never read. The hops are walked
    /// from the right, the nearest first: a trusted hop is passed and the first untrusted one is
    /// answered, so an address a client wrote at the left of the list is not reached through a proxy
    /// that appends what it saw, unless the client connects from a trusted range itself. When every
    /// hop is trusted the leftmost is answered, and a request carrying no hop answers the peer.
    ///
    /// A hop naming no address ends the walk, and the answer is the last trusted hop passed, or
    /// the peer when none was: `unknown`, an obfuscated `_node`, a `Forwarded` element without
    /// exactly one `for`, an IPv6 node outside brackets, a quoted string left open, or anything
    /// else that does not parse. Each trusted proxy must write the named header on every request
    /// it forwards, appending the address it saw or replacing the header with it: a proxy that
    /// passes the header through as the client sent it lets the client name any address. Ports
    /// are dropped, and an IPv4-mapped IPv6 address, the peer's included, is matched and answered
    /// as the IPv4 address it maps. The headers read are the request's as the pre-dispatch stage
    /// left them.
    pub fn client_ip(&self) -> Option<IpAddr> {
        crate::client_ip::client_ip(self.inner.conn.peer, self.inner.head.headers(), self.inner.config.behind_proxy.as_ref())
    }

    /// The connection the request arrived on: addresses, TLS, HTTP version.
    pub fn conn(&self) -> &ConnInfo {
        &self.inner.conn
    }

    /// The app, for `AppHandle::redact` and lookups outside the execution.
    pub fn app(&self) -> &AppHandle {
        &self.inner.app
    }

    /// The app's `Timer`. A reply that waits on a clock of its own reads this one, as
    /// `Sse::keep_alive` does, so the app's runtime drives it, and a paused test clock with it.
    pub fn timer(&self) -> &Arc<dyn Timer> {
        &self.inner.timer
    }

    pub(crate) fn matched(&self) -> Option<&MatchedRoute> {
        self.inner.route.as_ref()
    }
}

impl AsRef<ExecutionRef> for HttpCx {
    fn as_ref(&self) -> &ExecutionRef {
        &self.inner.exec
    }
}

#[cfg(test)]
mod tests {
    use super::PathParams;

    #[test]
    fn a_path_params_debug_output_carries_the_names_and_no_value() {
        let params = PathParams { pairs: vec![("token".into(), "s3cr3t-value".to_owned()), ("id".into(), "42".to_owned())], undecodable: None };
        for text in [format!("{params:?}"), format!("{params:#?}")] {
            assert!(!text.contains("s3cr3t") && !text.contains("42"), "a value appears in {text}");
            assert!(text.contains("token") && text.contains("id"), "the names are kept: {text}");
        }
    }
}
