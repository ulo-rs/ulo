//! The WebSocket upgrade hand-off point.
//!
//! When a request carrying `Upgrade` matches a path an [`UpgradeHandler`] takes, the router hands
//! the request over before route matching's 404, 405 or 501; the handler answers the handshake and
//! completes it on the backend's upgrade future. `ulo-ws` registers its gateways here; a
//! backend whose limits are declared without `upgrades` cannot take them, and `prepare` refuses the
//! combination naming the limit.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::sync::Arc;

use ulo::{AppHandle, BoxError, BoxFuture, DrainToken, Meta};

use crate::backend::HttpConfig;
use crate::request::Request;
use crate::response::Response;

/// A transport that takes upgrade requests on the HTTP server's port.
///
/// An upgraded connection has left the backend, so the backend's drain and close never reach it;
/// the handler holds those connections and carries the server's lifecycle for them.
/// `Server<B>` and `Embedded<A>` call [`prepare`](Self::prepare) inside their own `prepare`,
/// [`bound`](Self::bound) once bound, `Server<B>` calling [`listening`](Self::listening)
/// immediately before it, and [`drain`](Self::drain) and [`close`](Self::close)
/// concurrently with the backend's or the host's, so a gateway on the HTTP server's port and one
/// on its own port run the same steps at the same moments.
pub trait UpgradeHandler: Send + Sync + 'static {
    /// The paths it takes, as route patterns, read once when the server prepares; `app` lists the
    /// mounted handlers, a gateway's among them.
    fn paths(&self, app: &AppHandle) -> Vec<Cow<'static, str>>;

    /// Answers one upgrade request: the 101 response, after which the handler awaits
    /// `req.upgrade` for the connection's I/O, or a refusal. A 101 to an HTTP/1.x request carrying
    /// `Transfer-Encoding` is not sent: the server answers 400 with `Connection: close` in its
    /// place (RFC 9112 §6.1), and `req.upgrade` yields no connection.
    fn upgrade(&self, req: Request) -> BoxFuture<'static, Response>;

    /// Builds what can fail without a connection: a gateway's handlers through
    /// `AppHandle::mounted`, duplicate gateway paths, a gateway's own zero limits. Its error joins
    /// the HTTP server's `prepare` failure; a `PrepareError` keeps its names in the report.
    fn prepare(&self, app: &AppHandle) -> Result<(), BoxError> {
        let _ = app;
        Ok(())
    }

    /// Called once the HTTP server has bound, where a gateway's `AfterInit` runs. Work that waits
    /// is the handler's to spawn: the server does not wait for it. What the handler must have
    /// before the app serves, a broadcast subscription's confirmation, it awaits here, and its
    /// error fails the server's `bind`, which closes what the server had bound.
    fn bound<'a>(&'a self, app: &'a AppHandle) -> BoxFuture<'a, Result<(), BoxError>> {
        let _ = app;
        Box::pin(async { Ok(()) })
    }

    /// The addresses the HTTP server's listeners bound, each as `App<Bound>::addresses()` reports
    /// it, passed once that server has bound and before [`bound`](Self::bound): a request's
    /// `conn.local` is the address it arrived on, which under a wildcard bind is not the
    /// listener's, so a handler naming what it serves by listener matches the one with the same
    /// port whose address is equal or unspecified. Every `Server<B>` sharing the handler calls it
    /// with its own addresses; an embedding binds none and does not call it.
    fn listening(&self, addrs: &[SocketAddr]) {
        let _ = addrs;
    }

    /// The drain, run concurrently with the backend's or the host's. A WebSocket gateway closes
    /// idle connections with 1001 at once, and busy ones stop reading, finish their messages, then
    /// close with 1001. A connection's cleanup opens with `Execution::open_terminal(&token, ..)`.
    /// The default does nothing.
    fn drain(&self, token: DrainToken) -> BoxFuture<'_, ()> {
        let _ = token;
        Box::pin(async {})
    }

    /// Closes every connection left, run concurrently with the backend's or the host's `close`.
    /// The default does nothing.
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Called as the HTTP server that prepared it drops, after `close` or without it: lets go of
    /// what [`prepare`](Self::prepare) built. The handler is registered in module metadata, which
    /// the app's graph holds, so state it keeps that holds the `AppHandle` holds the app through
    /// the handler, and neither would drop.
    ///
    /// Each HTTP server that calls `prepare` calls `release` once, whatever `prepare` answered.
    /// An app binding two HTTP servers, a public port and an admin port, shares one handler
    /// between them, so a handler serving both keeps what `prepare` built until the release
    /// matching its last `prepare`: the first server's drop must not end the second's gateways.
    fn release(&self) {}
}

/// Module metadata through which a transport registers its upgrade handler:
/// `m.meta::<ulo_http::Upgrades>().register(GatewayHandoff::new())`.
#[derive(Default)]
pub struct Upgrades {
    pub(crate) handlers: Vec<Arc<dyn UpgradeHandler>>,
}

impl Upgrades {
    /// Adds `handler`. Every server the module's app binds calls it through the
    /// [`UpgradeHandler`] lifecycle and hands it the upgrade requests on its
    /// [`paths`](UpgradeHandler::paths).
    pub fn register(&mut self, handler: impl UpgradeHandler) -> &mut Self {
        self.handlers.push(Arc::new(handler));
        self
    }
}

impl Meta for Upgrades {}

/// The settings of the server handing a request to its `UpgradeHandler`, in the request's
/// extensions: `__private::handshake_answers` reads a refused handshake's challenge and
/// `Retry-After` from them.
#[derive(Clone)]
pub(crate) struct ServingConfig(pub(crate) Arc<HttpConfig>);
