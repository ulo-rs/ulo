//! Runs a `ulo` application inside an actix-web server: a native embedding, the adapter
//! implementing `HttpServiceFactory`, as a scope or the default service. The app's pipeline runs
//! inside actix's single-threaded workers, so actix's per-core runtime model is kept.
//!
//! Build an [`Embedded`], keep its [`Handle`], bind the `Embedded` to the app, register
//! [`scope`] in every worker's `actix_web::App`, and serve both with [`run()`]. Every embedding
//! setting is [`ulo_http::embed::Embedded`]'s: `nested_at`, `max_body`, `forward`, `on_miss`.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-http-actix = "=0.1.0-alpha.6"
//! ulo-runtime-tokio = "=0.1.0-alpha.6"
//! actix-web = "4"
//! ```
//!
//! | Feature | Default | What it adds |
//! | --- | --- | --- |
//! | `conformance-http2` | off | actix-web's `http2`, for this crate's conformance suite. It changes nothing in the adapter; an application serving HTTP/2 enables actix-web's `http2` itself. |
//!
//! ```
//! # use ulo::App;
//! # #[ulo::module]
//! # struct AppModule;
//! # async fn f() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! let server = ulo_http_actix::Embedded::new().nested_at("/api");
//! let embedded = server.handle();
//! let app = App::builder(AppModule).runtime(ulo_runtime_tokio::Tokio::current()).wire()?.connect().await?.bind(server).listen().await?;
//!
//! let host = {
//!     let embedded = embedded.clone();
//!     actix_web::HttpServer::new(move || actix_web::App::new().service(ulo_http_actix::scope("/api", &embedded)))
//!         .bind(("0.0.0.0", 8080))?
//! };
//! ulo_http_actix::run(app, &embedded, host, ulo_runtime_tokio::shutdown_signal()).await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Supported
//!
//! What the adapter declares in its [`EmbedLimits`], which
//! `listen()` checks against the app:
//!
//! - The peer address, from `HttpRequest::peer_addr`, and the local address.
//! - Streamed request bodies: actix's request payload is `!Send` while the app's body is `Send`,
//!   so the payload is pumped through a one-chunk channel from the worker-local task. Response
//!   bodies stream, with `Content-Length` where the app's body knows its length.
//! - HTTP/2, when the application enables actix-web's `http2` feature (see below).
//! - `Connection: close` on the app's response, mapped onto the response head's connection-type
//!   flag, which is what actix writes.
//! - `Routing` copied into actix's response extensions, where an actix middleware reads it.
//! - Built-in forward: `OriginalPath`, from `req.path()`.
//!
//! # Not supported
//!
//! - Upgrades: actix's upgrade is a payload and body pair on the request, not a per-request future
//!   handing over the upgraded I/O. A WebSocket gateway on the HTTP transport is refused at
//!   `listen()`.
//! - `Miss::Forward`: an actix scope or default service answers every request it is handed.
//! - Host extensions: actix's request extensions are its own store, which cannot be enumerated. A
//!   value in it crosses through an `Embedded::forward` copy over `HttpRequest`, and a handler
//!   reading `Host<T>` that nothing supplies is refused at `listen()`.
//! - TLS information: `ConnInfo::tls` is `None`.
//! - Prefix stripping: `web::scope` leaves the path whole, so the app strips `.nested_at` itself
//!   and answers a path outside it with its own 404.
//! - Cancellation of a call whose peer left before the response's head (see below).
//! - Response trailers: actix's body carries none, so they are dropped.
//! - A request still arriving at the drain is closed by the host, and an HTTP/2 connection is kept
//!   to the stop deadline without GOAWAY (see below).
//!
//! As the default service, the app answers every request no resource of the host matches, and
//! `App::route(path, web::get().to(..))` makes the route's method a guard of its resource: a
//! `POST` to that path matches no resource and reaches the app, which answers its own 404 (or 405
//! or 501 where it routes the path) with no `Allow` naming the host route's method, where actix
//! alone answers an empty 404. The embedding does not own actix's router, so a host route whose
//! method mismatch should answer 405 with `Allow` is registered as
//! `App::service(web::resource(path).route(web::get().to(..)))`, whose resource matches every
//! method and answers 405 itself.
//!
//! actix writes one header of its own the other hosts do not: a `HEAD` request the app answers
//! from its `GET` handler goes out with `content-length: 0` whatever the `GET` answer's length,
//! where RFC 9110 §8.6 admits only the length the `GET` answer would carry. The app hands actix
//! that length; actix replaces it.
//!
//! A request still arriving at the drain is `DrainPending::Closed`. actix-web's graceful stop
//! reaches every HTTP/1 connection (actix-web 4.15 and later), and a connection with no complete
//! request in progress closes at once. A client caught mid-request at the moment of shutdown, its
//! head not yet fully sent, gets a closed connection rather than the app's 503, and a request
//! pipelined behind one in flight is dropped the same way.
//!
//! HTTP/2 is `DrainHttp2::Reset`. The adapter builds actix-web without its `http2` feature, so on
//! its own it serves HTTP/1.1 alone, but Cargo unifies features: any crate in the application
//! that enables actix-web's `http2` turns it on here too. A server listening over TLS with ALPN, or
//! with `listen_auto_h2c`, then serves HTTP/2; so does a plain `bind` on actix-web 4.25, where on
//! 4.15 it serves HTTP/1.1 alone. actix's graceful stop sends such a
//! connection no GOAWAY. It stays open, its requests reaching the draining app and answered 503,
//! until `shutdown_timeout`, which `run` sets to the drain window, and is then reset; while one is
//! open, the app's `close` takes the whole window.
//!
//! A call whose connection the peer closes, or whose HTTP/2 stream it resets, before the response's
//! head runs on to its answer: actix-http keeps running it, reading an HTTP/1 end of stream as a
//! half-close, which `h1_allow_half_closed` admits by default, and running each HTTP/2 request in a
//! task of its own. `HttpRequest` carries no signal of the close; a request body still arriving
//! ends with an error, and a body already read leaves none. The execution is not cancelled
//! `Disconnected` while the call runs, and observes the disconnect at the response body's next
//! failed write.
//!
//! A request whose head does not convert to `http` 1's types is answered with the app's 400
//! problem document through [`Service::refuse_head`](ulo_http::embed::Service::refuse_head), as a
//! path holding a dot segment is: no pre-dispatch entry or error handler sees it. Over HTTP/2, served once actix-web's
//! `http2` is enabled, `h2` 0.3 takes a `:path` with no leading slash that `http` 1 refuses:
//! `:path: a:b:c` produces one in the fallback mode.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod pump;
mod run;
mod service;

use ulo_http::embed::{Disconnect, DrainHttp2, DrainPending, Embed, EmbedLimits, OriginalPath};

pub use run::run;
pub use service::{ActixScope, ActixService, scope};

/// The actix-web host, as [`ulo_http::embed::Embed`] names it. Written through the aliases
/// [`Embedded`] and [`Handle`] rather than by name.
pub struct Actix;

impl Embed for Actix {
    const NAME: &'static str = "actix";

    type HostRequest<'r> = actix_web::HttpRequest;

    fn limits() -> EmbedLimits {
        EmbedLimits::NONE
            .without_upgrades("actix's upgrade is a payload and body pair on the request, not a per-request future handing over the upgraded I/O")
            .without_forward_miss("an actix scope or default service answers every request it is handed, and offers no way to hand one back to the router")
            .without_host_extensions(
                "actix's request extensions are its own store, which cannot be enumerated; a value in it crosses through an `Embedded::forward` copy",
            )
            .without_tls_info("the adapter reads no TLS state off actix's request, so `ConnInfo::tls` is `None`")
            .without_strips_prefix("`web::scope` leaves `req.path()` whole, with the rest in `match_info`")
            .without_pending_close(
                "actix-http keeps running a call whose connection the peer closed until the call answers, and gives a handler no signal of the close",
            )
            .without_pending_reset(
                "actix-http keeps running a call whose HTTP/2 stream the peer reset until the call answers, and gives a handler no signal of the reset",
            )
            .disconnect(Disconnect::AtNextWrite)
            .drain_pending(DrainPending::Closed)
            .drain_http2(DrainHttp2::Reset)
    }

    fn builtin_forwards(embedded: ulo_http::embed::Embedded<Self>) -> ulo_http::embed::Embedded<Self> {
        embedded.forward(|req: &actix_web::HttpRequest| Some(OriginalPath::new(req.path())))
    }
}

/// The embedding server for actix-web, [`ulo_http::embed::Embedded`]`<Actix>`: bound to the app
/// like any server, and binding no socket. Its constructor registers the built-in `forward` of
/// `OriginalPath`.
pub type Embedded = ulo_http::embed::Embedded<Actix>;

/// Its handle, [`ulo_http::embed::Handle`]`<Actix>`, from `Embedded::handle`: what [`scope`]
/// mounts and [`run()`] wires.
pub type Handle = ulo_http::embed::Handle<Actix>;
