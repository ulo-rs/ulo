//! Runs a `ulo` application inside a rocket server (transports DESIGN §3.8): a native embedding,
//! one catch-all `rocket::route::Handler` per method, mounted at a path.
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
//! rocket 0.5 is on `http` 0.2, so the adapter converts at its edge. `mount` leaves the URI whole,
//! so the adapter is declared without `strips_prefix` and the app strips `.nested_at` itself. rocket's
//! `Data` must be read inside the handler, so the body is buffered under the embedding's own
//! `max_body` once the app first reads it, a larger one answered with the same 413 as everywhere
//! else; a body the app never reads stays unread, which is what lets a `Miss::Forward` miss go back
//! to rocket with its `Data`. rocket's `Response` has no extensions, so `Routing` lives in the
//! request's local cache as an `Option<Routing>`, where a fairing's `on_response` reads it with
//! `req.local_cache(|| None::<Routing>)`; `None` there means the app did not answer.
//!
//! What it declares: the peer address from `remote`; upgrades through rocket's `IoHandler`; miss
//! forwarding, `Outcome::Forward` with the request's unread `Data`; no host extensions, a value in
//! rocket's local cache crossing through a `forward` copy; no TLS info; the body buffered; a
//! dropped body observed at the next failed write; the whole drain window taken when a client
//! abandons a response during the drain.
//!
//! That last one is `DrainAbandoned::Window`. Once hyper's server has finished, rocket's launch
//! waits out its whole `shutdown.grace` if anything still holds the server, and a response the
//! client abandoned during the drain leaves it waiting. `run` sets the grace to the app's drain
//! window, so a client that leaves mid-response during shutdown makes the app's `close` take that
//! whole window, and no longer. An idle keep-alive connection is closed when the drain begins, as
//! on the other hosts.
//!
//! A call whose connection the peer closes, or whose HTTP/2 stream it resets, before the response's
//! head runs on to its answer: rocket runs each request's handler in a task of its own, spawned in
//! `hyper_service_fn`, which neither ends. What the close reaches in that task is the sender of the
//! channel its response goes back on, whose receiver hyper drops with the connection, and rocket
//! keeps the sender to itself, so a handler has no signal of the close beyond a request body still
//! arriving ending with an error. The execution is not cancelled `Disconnected` while the call
//! runs, and observes the disconnect at the response body's next failed write. No watcher stands in
//! for the signal, since a watcher needs one to watch for. The adapter declares
//! `without_pending_close` and `without_pending_reset` with that reason.
//!
//! rocket 0.5 carries a header value as a `str`. A response holding a value that is no UTF-8,
//! obs-text RFC 9110 §5.5 admits, is answered with the app's 500 problem document in its place
//! and logged at `error` naming the header: left out, a `Set-Cookie` or a
//! `Content-Security-Policy` would weaken the response unseen. rocket also writes
//! `content-length: 0` on every 204 and 304, which RFC 9110 §8.6 forbids on a 204; the app hands
//! it both with an empty body and no length. rocket builds hyper's response with no version, so an
//! HTTP/1.0 request asking `Connection: keep-alive` that the app refuses 400 with
//! `Connection: close`, for two `Host` lines, keeps its connection, hyper writing `keep-alive` in
//! place of the `close`, and the next request on it is answered. The adapter has no way to close
//! it: `rocket::Response` has no version to set, the `Connection: close` it does forward is the
//! header hyper 0.14 replaces, and no `Request`, fairing or guard of rocket 0.5 reads the
//! request's version. `tests/http10_refusal.rs` pins the limit. rocket's hyper 0.14 drops a request's
//! `Content-Length` written after `Transfer-Encoding` and keeps the connection, which RFC 9112
//! §6.3 has a server close, so the adapter answers every request carrying `Transfer-Encoding`
//! with `Connection: close`.
//!
//! The upgrade carries one limit no declaration states. WebSocket requires HTTP/1.1 (RFC 6455
//! §4.2.1), and rocket 0.5 keeps no request's protocol version, so the adapter hands the app every
//! request as HTTP/1.1: a gateway on the HTTP port answers an HTTP/1.0 upgrade request with 101,
//! which the adapter cannot detect, where every other host refuses it with 400. A version-dependent
//! rule in the app, such as HTTP/1.0 closing the connection by default, reads HTTP/1.1 here too.
//!
//! A WebSocket closed over TLS ends with `close_notify` only if the upgraded I/O's shutdown reaches
//! the TLS stream, and no test here runs rocket over TLS. rocket's `tls` feature needs rustls 0.21
//! and tokio-rustls 0.24, which the workspace does not build (it holds rustls 0.23), and rocket
//! 0.5.1 takes no listener from outside, so a test has no way to put its own TLS acceptor in front
//! of the server. The shared driver shuts the upgraded stream down once the connection ends
//! (transports DESIGN decision 351), and rocket's `IoStream::poll_shutdown` forwards that to the
//! stream it wraps, as its source reads; whether a rocket server's TLS stream then sends the alert
//! is unverified.
//!
//! Built-in forwards: `OriginalPath`, from `req.uri().path()`.

mod convert;
mod handler;
mod run;
mod upgrade;

use ulo_http::HttpConfig;
use ulo_http::embed::{Disconnect, DrainAbandoned, Embed, EmbedLimits, OriginalPath, RequestBody};

pub use handler::{RocketHandler, routes};
pub use run::run;

/// The rocket host.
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
            .disconnect(Disconnect::AtNextWrite)
            .drain_abandoned(DrainAbandoned::Window)
    }

    fn builtin_forwards(embedded: ulo_http::embed::Embedded<Self>) -> ulo_http::embed::Embedded<Self> {
        embedded.forward(|req: &rocket::Request<'_>| Some(OriginalPath::new(req.uri().path().as_str())))
    }
}

/// The embedding server for rocket, `ulo_http::embed::Embedded<Rocket>`, whose constructor
/// registers the adapter's built-in `forward` of `OriginalPath` from `req.uri().path()` through
/// `Embed::builtin_forwards`.
pub type Embedded = ulo_http::embed::Embedded<Rocket>;

/// Its handle, `ulo_http::embed::Handle<Rocket>`.
pub type Handle = ulo_http::embed::Handle<Rocket>;
