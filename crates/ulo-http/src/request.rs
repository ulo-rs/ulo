use std::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use http::request::Parts;
use http::uri::PathAndQuery;
use http::{HeaderMap, Method, Uri};
use futures_io::{AsyncRead, AsyncWrite};
use ulo::{BoxError, BoxFuture};

use crate::body::HttpBody;

/// What a backend hands [`AppService::call`](crate::AppService::call) per request, and what a
/// [`Middleware`](crate::Middleware) receives: the `http` crate's request parts, the body, the
/// connection, and the upgrade future when the backend can hand one over.
pub struct Request {
    /// Method, target, version, headers and extensions. A pre-dispatch entry may rewrite the
    /// target through [`set_path`](Self::set_path).
    pub head: Parts,
    /// The body, unread. On the HTTP transport a middleware reads it held to the body limit
    /// [`MaxBody`](crate::MaxBody) describes, which the service applies.
    pub body: HttpBody,
    /// The connection the request arrived on.
    pub conn: ConnInfo,
    /// Resolves to the connection's I/O once the response with status 101 has been written, and
    /// to an error when the request is answered with any other status: the service passes a 101
    /// only from an [`UpgradeHandler`](crate::UpgradeHandler).
    /// `None` when the request asks for no upgrade, and on every request to a backend or an
    /// embedding whose limits are declared without `upgrades`.
    pub upgrade: Option<OnUpgrade>,
}

impl Request {
    /// The request method.
    pub fn method(&self) -> &Method {
        &self.head.method
    }

    /// The request path without the query, as it stands: after [`set_path`](Self::set_path) when
    /// an entry before this one rewrote it.
    pub fn path(&self) -> &str {
        self.head.uri.path()
    }

    /// The request headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.head.headers
    }

    /// Rewrites the path, keeping the query. In an unscoped pre-dispatch entry it changes which
    /// route matches, since unscoped entries run before routing.
    ///
    /// A path without a leading `/` gets one, since an origin-form request target always starts
    /// with it (RFC 9112 §3.2.1). A path that is not a valid URI path fails and leaves the request
    /// unchanged. `path` is taken as written and not percent-encoded: a `?` in it ends the path
    /// and starts a query, onto whose end the request's own is written, so `/a?x=1` on a request for
    /// `/b?y=2` leaves the path `/a` and the query `x=1?y=2`. A `#` drops what follows it, the
    /// request's own query included. A caller rewriting to a path holding either encodes it first.
    pub fn set_path(&mut self, path: &str) -> Result<(), http::Error> {
        let slash = if path.starts_with('/') { "" } else { "/" };
        let path_and_query = match self.head.uri.query() {
            Some(query) => format!("{slash}{path}?{query}"),
            None => format!("{slash}{path}"),
        };
        let mut parts = self.head.uri.clone().into_parts();
        parts.path_and_query = Some(PathAndQuery::try_from(path_and_query)?);
        self.head.uri = Uri::from_parts(parts)?;
        Ok(())
    }
}

/// The connection a request arrived on, as the backend reports it. Built with
/// [`new`](Self::new) and the setters, since the struct is `#[non_exhaustive]`.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct ConnInfo {
    /// The address of the immediate peer, a proxy's when one sits in front; `None` when the backend
    /// or host reports none. The client's address behind proxies is
    /// [`HttpCx::client_ip`](crate::HttpCx::client_ip).
    pub peer: Option<SocketAddr>,
    /// The local address the connection was accepted on; `None` when the backend or host reports
    /// none.
    pub local: Option<SocketAddr>,
    /// What the TLS handshake settled; `None` on a plain-text connection.
    pub tls: Option<TlsInfo>,
    /// The HTTP version of the request.
    pub version: http::Version,
}

impl ConnInfo {
    /// A connection with no addresses and no TLS.
    pub fn new(version: http::Version) -> Self {
        ConnInfo { peer: None, local: None, tls: None, version }
    }

    /// Sets [`peer`](Self::peer).
    pub fn peer(self, peer: SocketAddr) -> Self {
        ConnInfo { peer: Some(peer), ..self }
    }

    /// Sets [`local`](Self::local).
    pub fn local(self, local: SocketAddr) -> Self {
        ConnInfo { local: Some(local), ..self }
    }

    /// Sets [`tls`](Self::tls).
    pub fn tls(self, tls: TlsInfo) -> Self {
        ConnInfo { tls: Some(tls), ..self }
    }
}

/// What the TLS handshake settled. Built with [`new`](Self::new) and the setters, since the struct
/// is `#[non_exhaustive]`.
#[non_exhaustive]
#[derive(Clone, Debug, Default)]
pub struct TlsInfo {
    /// The ALPN protocol the handshake chose, such as `b"h2"`; `None` when none was negotiated.
    pub alpn: Option<Vec<u8>>,
    /// The server name the client sent in SNI; `None` when it sent none.
    pub server_name: Option<String>,
    /// The certificate chain the client presented, as the TLS session holds it once the server's
    /// client verifier accepted it: `None` when the client presented none or the server verifies
    /// no client, a rustls configuration given to `Tls::from_config` with
    /// `with_client_cert_verifier` being what verifies one. A guard reading a client's identity
    /// reads it here, `cx.conn().tls` on HTTP and `cx.tls()` on gRPC, never from a request header
    /// or metadata, which any client can write. Behind a proxy that terminates TLS it is `None`:
    /// the proxy holds the session, and a certificate header it forwards is trustworthy only where
    /// the proxy overwrites the client's own copy and nothing reaches the app around the proxy.
    pub peer_certificates: Option<PeerCertificates>,
}

impl TlsInfo {
    /// A handshake that settled nothing: every field `None`.
    pub fn new() -> Self {
        TlsInfo::default()
    }

    /// Sets [`alpn`](Self::alpn).
    pub fn alpn(self, alpn: Vec<u8>) -> Self {
        TlsInfo { alpn: Some(alpn), ..self }
    }

    /// Sets [`server_name`](Self::server_name).
    pub fn server_name(self, name: impl Into<String>) -> Self {
        TlsInfo { server_name: Some(name.into()), ..self }
    }

    /// Sets [`peer_certificates`](Self::peer_certificates).
    pub fn peer_certificates(self, chain: impl Into<PeerCertificates>) -> Self {
        TlsInfo { peer_certificates: Some(chain.into()), ..self }
    }
}

/// A client's certificate chain, each certificate DER-encoded, the leaf, the client's own
/// certificate, first and the certificates that issued it after. Cheap to clone: every clone shares
/// one chain. Its `Debug` writes the count and each certificate's length, never the bytes, so a
/// logged `TlsInfo` carries no certificate.
///
/// ```
/// use ulo_http::PeerCertificates;
///
/// let chain = PeerCertificates::from(vec![vec![0x30, 0x82, 0x01], vec![0x30, 0x82]]);
/// assert_eq!(chain.leaf(), Some(&[0x30, 0x82, 0x01][..]));
/// assert_eq!(chain.len(), 2);
/// assert_eq!(format!("{chain:?}"), "PeerCertificates { count: 2, lengths: [3, 2] }");
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct PeerCertificates(Arc<[Vec<u8>]>);

impl PeerCertificates {
    /// The client's own certificate; `None` only for an empty chain, which no TLS session reports.
    pub fn leaf(&self) -> Option<&[u8]> {
        self.0.first().map(Vec::as_slice)
    }

    /// Every certificate, the leaf first.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.0.iter().map(Vec::as_slice)
    }

    /// The number of certificates in the chain.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the chain holds no certificate.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<Vec<Vec<u8>>> for PeerCertificates {
    fn from(chain: Vec<Vec<u8>>) -> Self {
        PeerCertificates(chain.into())
    }
}

impl fmt::Debug for PeerCertificates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lengths: Vec<usize> = self.0.iter().map(Vec::len).collect();
        f.debug_struct("PeerCertificates").field("count", &self.0.len()).field("lengths", &lengths).finish()
    }
}

/// The backend's per-request upgrade future, carried in [`Request::upgrade`]: it resolves to the
/// connection's I/O once a 101 response has been written. A backend builds it from its own
/// server's upgrade future; an [`UpgradeHandler`](crate::UpgradeHandler) awaits it.
pub struct OnUpgrade {
    inner: BoxFuture<'static, Result<Upgraded, BoxError>>,
}

impl OnUpgrade {
    /// Wraps the backend's future, which resolves to the upgraded I/O or to the error that
    /// prevented the upgrade.
    pub fn new(fut: impl Future<Output = Result<Upgraded, BoxError>> + Send + 'static) -> Self {
        OnUpgrade { inner: Box::pin(fut) }
    }
}

impl Future for OnUpgrade {
    type Output = Result<Upgraded, BoxError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.inner.as_mut().poll(cx)
    }
}

impl fmt::Debug for OnUpgrade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OnUpgrade")
    }
}

/// An upgraded connection's I/O, whatever the backend's type, as `futures-io`'s `AsyncRead` and
/// `AsyncWrite`.
///
/// Built by [`from_futures`](Self::from_futures). A backend whose upgraded I/O implements tokio's
/// traits converts it at its own seam, `Upgraded::from_futures(io.compat())` through
/// `tokio-util`'s `compat` layer, so this crate names no runtime's I/O traits; an upgrade handler
/// written against tokio reads it through `compat` the same way.
pub struct Upgraded {
    io: Pin<Box<dyn Io>>,
}

trait Io: AsyncRead + AsyncWrite + Send + 'static {}

impl<T: AsyncRead + AsyncWrite + Send + 'static> Io for T {}

impl Upgraded {
    /// An upgraded connection whose I/O implements `futures-io`'s traits, as smol's does, and
    /// hyper's through `ulo-server-hyper`'s `FuturesIo`, which both hyper servers build theirs with.
    pub fn from_futures(io: impl AsyncRead + AsyncWrite + Send + Unpin + 'static) -> Self {
        Upgraded { io: Box::pin(io) }
    }
}

impl AsyncRead for Upgraded {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        self.io.as_mut().poll_read(cx, buf)
    }
}

impl AsyncWrite for Upgraded {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.io.as_mut().poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.io.as_mut().poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.io.as_mut().poll_close(cx)
    }
}
