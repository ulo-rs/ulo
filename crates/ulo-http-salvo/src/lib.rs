//! Runs a `ulo` application inside a salvo server: a native embedding, the adapter implementing
//! `salvo::Handler`, nested under a path or as the catch-all.
//!
//! Build an [`Embedded`], keep its [`Handle`], bind the `Embedded` to the app, mount [`handler()`]
//! as a router's goal, build the salvo server over a [`Closing`] acceptor, and serve both with
//! [`run()`]. Every embedding setting is [`ulo_http::embed::Embedded`]'s: `nested_at`, `max_body`,
//! `forward`, `on_miss`.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-http-salvo = "=0.1.0-alpha.6"
//! ulo-runtime-tokio = "=0.1.0-alpha.6"
//! salvo = "0.92"
//! ```
//!
//! No cargo features. salvo is built with `server`, `server-handle`, `http1` and `http2`.
//!
//! ```
//! # use ulo::App;
//! # #[ulo::module]
//! # struct AppModule;
//! # async fn f() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! use salvo::prelude::*;
//!
//! let server = ulo_http_salvo::Embedded::new().nested_at("/api");
//! let embedded = server.handle();
//! let app = App::builder(AppModule).runtime(ulo_runtime_tokio::Tokio::current()).wire()?.connect().await?.bind(server).listen().await?;
//!
//! let router = Router::new().push(Router::with_path("api/{**rest}").goal(ulo_http_salvo::handler(&embedded)));
//! let acceptor = salvo::conn::TcpListener::new("0.0.0.0:8080").bind().await;
//! let server = Server::new(ulo_http_salvo::Closing::new(&embedded, acceptor));
//! ulo_http_salvo::run(app, &embedded, server, Service::new(router), ulo_runtime_tokio::shutdown_signal()).await?;
//! # Ok(())
//! # }
//! ```
//!
//! The server is built over [`Closing`], which drops the acceptor it wraps when the drain begins
//! and so closes its listener; `run`'s parameter type, `salvo::Server<Closing<A>>`, requires it,
//! and `run` refuses one built from another embedding's handle.
//! The rest of the server is configured as usual, `with_http_builder`, `http1_mut`, `http2_mut`
//! and `fuse_factory` included.
//!
//! # Supported
//!
//! What the adapter declares in its [`EmbedLimits`], which
//! `listen()` checks against the app:
//!
//! - The peer and local addresses, from `Request::remote_addr` and `Request::local_addr` where
//!   they are socket addresses.
//! - Per-request upgrades through hyper's `OnUpgrade`, which salvo leaves in the request's
//!   extensions, so a WebSocket gateway can share the port.
//! - Host extensions: `Request::extensions` reaches the app. A value a middleware put in the
//!   `Depot` crosses through a `forward` copy over [`SalvoRequest`].
//! - Streamed request and response bodies.
//! - A call cancelled `Disconnected` when the peer closes an HTTP/1.1 connection or resets an
//!   HTTP/2 stream before the response's head, and a dropped response body observed at the
//!   disconnect.
//! - A graceful stop that serves a request still arriving (the app answers it 503), sends HTTP/2
//!   GOAWAY, and refuses connections arriving during the drain ([`Closing`]).
//! - The app's response extensions, `Routing` included, in salvo's response extensions, where a
//!   hoop after the handler reads them.
//! - Built-in forward: `OriginalPath`, from `req.uri().path()`.
//!
//! # Not supported
//!
//! - `Miss::Forward`: a salvo goal handler answers every request it is handed.
//! - TLS information: `ConnInfo::tls` is `None`.
//! - Prefix stripping: salvo hands its handler the full path, so the app strips `.nested_at`
//!   itself; a request it receives outside the prefix is answered as the app's 404 and logged at
//!   `warn` once.
//! - The app's own `Connection: close` alone on the answer to an HTTP/1.0 keep-alive request (see
//!   below).
//!
//! salvo 0.92 builds hyper's response with `hyper::Response::new`, which leaves out the version
//! the app's response carries, so hyper fixes up the answer to an HTTP/1.0 request as it would an
//! HTTP/1.1 answer. An HTTP/1.0 request asking `Connection: keep-alive` that the app refuses 400
//! with `Connection: close`, for two `Host` lines, is answered `Connection: close, keep-alive`:
//! hyper from 1.12 adds `keep-alive` to the response's own `Connection`, then closes the
//! connection on the `close`, so the next request on it is not answered. hyper before 1.12
//! replaces the `close` with `keep-alive` and answers the next request. The adapter has no way to
//! write the `close` alone: `Response::version_mut` sets a field `Response::into_hyper` does not
//! read.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod handler;
mod run;

use ulo_http::embed::{Embed, EmbedLimits, OriginalPath};

pub use handler::{SalvoHandler, handler};
pub use run::{Closing, run};

/// The salvo host, as [`ulo_http::embed::Embed`] names it. Written through the aliases
/// [`Embedded`] and [`Handle`] rather than by name.
pub struct Salvo;

impl Embed for Salvo {
    const NAME: &'static str = "salvo";

    type HostRequest<'r> = SalvoRequest<'r>;

    fn limits() -> EmbedLimits {
        EmbedLimits::NONE
            .without_forward_miss("a salvo goal handler answers every request it is handed, and salvo offers no way to hand one back to the router")
            .without_tls_info("the adapter reads no TLS state off salvo's request, so `ConnInfo::tls` is `None`")
            .without_strips_prefix("salvo hands its handler the full `uri().path()`")
    }

    fn builtin_forwards(embedded: ulo_http::embed::Embedded<Self>) -> ulo_http::embed::Embedded<Self> {
        embedded.forward(|req: &SalvoRequest<'_>| Some(OriginalPath::from(req.request.uri())))
    }
}

/// The salvo request as a `forward` copy reads it: the request and the `Depot` beside it, where
/// salvo middleware conventionally stores what it learned.
///
/// ```
/// # #[derive(Clone)]
/// # struct User(String);
/// let server = ulo_http_salvo::Embedded::new()
///     .forward(|req: &ulo_http_salvo::SalvoRequest<'_>| req.depot.obtain::<User>().ok().cloned());
/// # let _ = server;
/// ```
#[derive(Clone, Copy)]
pub struct SalvoRequest<'r> {
    /// salvo's request, as the handler received it.
    pub request: &'r salvo::Request,
    /// The `Depot` the hoops before the handler wrote.
    pub depot: &'r salvo::Depot,
}

/// The embedding server for salvo, [`ulo_http::embed::Embedded`]`<Salvo>`: bound to the app like
/// any server, and binding no socket. Its constructor registers the built-in `forward` of
/// `OriginalPath`.
pub type Embedded = ulo_http::embed::Embedded<Salvo>;

/// Its handle, [`ulo_http::embed::Handle`]`<Salvo>`, from `Embedded::handle`: what [`handler()`] and
/// [`Closing`] take and [`run()`] wires.
pub type Handle = ulo_http::embed::Handle<Salvo>;
