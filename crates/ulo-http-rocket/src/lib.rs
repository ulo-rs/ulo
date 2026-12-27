//! Runs a `ulo` application inside a rocket server: a native embedding, one catch-all
//! `rocket::route::Handler` per method, mounted at a path.
//!
//! Build an [`Embedded`], keep its [`Handle`], bind the `Embedded` to the app, mount [`routes`]
//! on the rocket, and serve both with [`run()`]. Every embedding setting is
//! [`ulo_http::embed::Embedded`]'s: `nested_at`, `max_body`, `forward`, `on_miss`.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-http-rocket = "=0.1.0-alpha.5"
//! ulo-runtime-tokio = "=0.1.0-alpha.5"
//! rocket = "0.5.4"
//! ```
//!
//! No cargo features. rocket 0.5.4 or later is required, built with `http2`.
//!
//! ```
//! # use ulo::App;
//! # #[ulo::module]
//! # struct AppModule;
//! # async fn f() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! let server = ulo_http_rocket::Embedded::new().nested_at("/api");
//! let embedded = server.handle();
//! let app = App::builder(AppModule).runtime(ulo_runtime_tokio::Tokio::current()).wire()?.connect().await?.bind(server).listen().await?;
//!
//! let rocket = rocket::build().mount("/api", ulo_http_rocket::routes(&embedded));
//! ulo_http_rocket::run(app, &embedded, rocket, ulo_runtime_tokio::shutdown_signal()).await?;
//! # Ok(())
//! # }
//! ```
//!
//! rocket carries its own request and response types, so the adapter converts at its edge.
//!
//! # Supported
//!
//! What the adapter declares in its [`EmbedLimits`], which
//! `listen()` checks against the app:
//!
//! - The peer address, from `Request::remote`.
//! - Per-request upgrades through rocket's `IoHandler`, so a WebSocket gateway can share the port
//!   (HTTP/1.1 only, see below).
//! - `Miss::Forward`: a miss the app hands back goes to rocket's lower-ranked routes as
//!   `Outcome::Forward`, with the request's unread `Data`. A path holding a `\` or a dot segment
//!   is refused with the app's 400 only where the app routes it; any other goes to rocket's
//!   routes as the client sent it.
//! - Streamed response bodies, each frame written as the app yields it, so SSE works.
//! - A graceful stop that serves a request still arriving (the app answers it 503) and sends
//!   HTTP/2 GOAWAY.
//! - `Routing`, in the request's local cache as an `Option<Routing>`, where a fairing's
//!   `on_response` reads it with `req.local_cache(|| None::<Routing>)`; `None` there means the app
//!   did not answer. rocket's `Response` has no extensions.
//! - Built-in forward: `OriginalPath`, from `req.uri().path()`.
//!
//! # Not supported
//!
//! - Streamed request bodies: rocket's `Data` must be read inside the handler, so the body is
//!   buffered under the embedding's own `max_body` once the app first reads it, a larger one
//!   answered with the same 413 as everywhere else. A body the app never reads stays unread, which
//!   is what lets a forwarded miss go back to rocket with its `Data`.
//! - Host extensions: rocket's `local_cache` is keyed by type and cannot be enumerated. A value in
//!   it crosses through an `Embedded::forward` copy, and a handler reading `Host<T>` that nothing
//!   supplies is refused at `listen()`.
//! - TLS information: `ConnInfo::tls` is `None`.
//! - Prefix stripping: `mount` leaves the URI whole, so the app strips `.nested_at` itself and
//!   answers a path outside it with its own 404.
//! - Cancellation of a call whose peer left before the response's head (see below).
//! - The request's HTTP version: every request reaches the app as HTTP/1.1 (see below).
//! - A response header value that is no UTF-8 (see below).
//! - A prompt graceful stop while a client holds an idle keep-alive connection open (see below).
//!
//! A client that abandons a response during the drain is `DrainAbandoned::Released`: rocket drops
//! the response once the connection closes, and its launch returns once nothing holds the server.
//! An idle keep-alive connection has its writes shut down when the drain begins, as on the other
//! hosts, and rocket then reads it until the client closes it, for at most rocket's `linger`, ten
//! seconds by default. A client that keeps such a connection open holds rocket's launch for that
//! long, bounded by `shutdown.grace`, which `run` sets to the app's drain window: the app's `close`
//! then takes up to that window. A rocket configured with `linger = 0` closes the connection at
//! once.
//!
//! A call whose connection the peer closes, or whose HTTP/2 stream it resets, before the response's
//! head runs on to its answer: rocket runs each request's handler in a task of its own, spawned in
//! `hyper_service_fn`, which neither ends. What the close reaches in that task is the sender of the
//! channel its response goes back on, whose receiver hyper drops with the connection, and rocket
//! keeps the sender to itself, so a handler has no signal of the close beyond a request body still
//! arriving ending with an error. The execution is not cancelled `Disconnected` while the call
//! runs. Once the response's head is sent, rocket watches the channel the body goes out on and
//! drops the body when the connection closes, so a stream the peer abandons is cancelled then,
//! idle or not.
//!
//! rocket 0.5 carries a header value as a `str`. A response holding a value that is no UTF-8,
//! obs-text RFC 9110 §5.5 admits, is answered with the app's 500 problem document in its place
//! and logged at `error` naming the header: left out, a `Set-Cookie` or a
//! `Content-Security-Policy` would weaken the response unseen.
//!
//! A response body of known length is collected before rocket writes it, so rocket sends its
//! `Content-Length`. One that fails while collected has had nothing written, and is answered with
//! the app's 500 problem document in its place, logged at `error`.
//!
//! rocket 0.5 keeps no request's protocol version, and builds hyper's response with none. An
//! HTTP/1.0 request asking `Connection: keep-alive` that the app refuses 400 with
//! `Connection: close`, for two `Host` lines, is answered `Connection: close, keep-alive`: hyper
//! adds `keep-alive` to the response's own `Connection`, then closes the connection on the
//! `close`, so the next request on it is not answered. The adapter has no way to write the
//! `close` alone: `rocket::Response` has no version to set, and no `Request`, fairing or guard of
//! rocket 0.5 reads the request's version. WebSocket requires HTTP/1.1 (RFC 6455 §4.2.1): a gateway on the HTTP port
//! answers an HTTP/1.0 upgrade request with 101, which the adapter cannot detect, where every
//! other host refuses it with 400. A version-dependent rule in the app, such as HTTP/1.0 closing
//! the connection by default, reads HTTP/1.1 here too.
//!
//! hyper removes `Content-Length` from a request that carries `Transfer-Encoding`, so the app
//! reads such a request by its `Transfer-Encoding`, which RFC 9112 §6.3 admits, and hyper closes
//! the connection after the answer, as §6.3 has a server do.
//!
//! A request whose head does not convert to `http` 1's types is answered with the app's 400
//! problem document through [`Service::refuse_head`](ulo_http::embed::Service::refuse_head), as a
//! path holding a dot segment is: no pre-dispatch entry or error handler sees it. hyper refuses
//! such a head itself, over HTTP/1.1, and over HTTP/2 `h2` resets a stream whose `:path` has no
//! leading slash. A fairing that alters the request produces one by adding a header whose name or
//! value `http` refuses, a value holding LF for instance.
//!
//! A WebSocket closed over TLS ends with `close_notify` only if the upgraded I/O's shutdown reaches
//! the TLS stream. rocket's `IoStream::poll_shutdown` forwards the shutdown to the stream it
//! wraps; whether a rocket server's TLS stream then sends the alert is untested: the adapter's
//! tests build rocket without its `tls` feature.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod convert;
mod handler;
mod run;
mod upgrade;

use ulo_http::HttpConfig;
use ulo_http::embed::{Disconnect, DrainAbandoned, Embed, EmbedLimits, OriginalPath, RequestBody};

pub use handler::{RocketHandler, routes};
pub use run::run;

/// The rocket host, as [`ulo_http::embed::Embed`] names it. Written through the aliases
/// [`Embedded`] and [`Handle`] rather than by name.
pub struct Rocket;

impl Embed for Rocket {
    const NAME: &'static str = "rocket";

    type HostRequest<'r> = rocket::Request<'r>;

    /// `request_body` reports `Buffered` at the default `max_body`, 2 MiB: the declaration is
    /// per host, and an embedding's own `.max_body(..)` is the cap its requests are buffered
    /// under.
    fn limits() -> EmbedLimits {
        EmbedLimits::NONE
            .without_host_extensions(
                "rocket's `local_cache` is keyed by type and cannot be enumerated; a value in it crosses through an `Embedded::forward` copy",
            )
            .without_tls_info("the adapter reads no TLS state off rocket's request, so `ConnInfo::tls` is `None`")
            .without_strips_prefix("`mount` leaves `req.uri()` whole, with the tail in a `<path..>` segment")
            .request_body(RequestBody::Buffered(HttpConfig::default().max_body))
            .without_pending_close(
                "rocket runs each request's handler in a task of its own, spawned in `hyper_service_fn`, which a closed connection does not end, and gives a handler no signal of the close",
            )
            .without_pending_reset(
                "rocket runs each request's handler in a task of its own, spawned in `hyper_service_fn`, which a reset stream does not end, and gives a handler no signal of the reset",
            )
            .disconnect(Disconnect::AtClose)
            .drain_abandoned(DrainAbandoned::Released)
    }

    fn builtin_forwards(embedded: ulo_http::embed::Embedded<Self>) -> ulo_http::embed::Embedded<Self> {
        embedded.forward(|req: &rocket::Request<'_>| Some(OriginalPath::new(req.uri().path().as_str())))
    }
}

/// The embedding server for rocket, [`ulo_http::embed::Embedded`]`<Rocket>`: bound to the app like
/// any server, and binding no socket. Its constructor registers the built-in `forward` of
/// `OriginalPath` from `req.uri().path()`.
pub type Embedded = ulo_http::embed::Embedded<Rocket>;

/// Its handle, [`ulo_http::embed::Handle`]`<Rocket>`, from `Embedded::handle`: what [`routes`]
/// mounts and [`run()`] wires.
pub type Handle = ulo_http::embed::Handle<Rocket>;
