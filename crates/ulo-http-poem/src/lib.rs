//! Runs a `ulo` application inside a poem server: a native embedding, the adapter implementing
//! `poem::Endpoint`, nested under a path or as the fallback.
//!
//! Build an [`Embedded`], keep its [`Handle`], bind the `Embedded` to the app, mount
//! [`endpoint()`] in the poem route with `Route::nest`, and serve both with [`run()`]. Every embedding
//! setting is [`ulo_http::embed::Embedded`]'s: `nested_at`, `max_body`, `forward`, `on_miss`.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-http-poem = "=0.1.0-alpha.5"
//! ulo-runtime-tokio = "=0.1.0-alpha.5"
//! poem = "3.1"
//! ```
//!
//! No cargo features. poem is built with `server`.
//!
//! ```
//! # use ulo::App;
//! # #[ulo::module]
//! # struct AppModule;
//! # async fn f() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! use poem::listener::TcpListener;
//!
//! let server = ulo_http_poem::Embedded::new().nested_at("/api");
//! let embedded = server.handle();
//! let app = App::builder(AppModule).runtime(ulo_runtime_tokio::Tokio::current()).wire()?.connect().await?.bind(server).listen().await?;
//!
//! let route = poem::Route::new().nest("/api", ulo_http_poem::endpoint(&embedded));
//! ulo_http_poem::run(app, &embedded, poem::Server::new(TcpListener::bind("0.0.0.0:3000")), route, ulo_runtime_tokio::shutdown_signal()).await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Supported
//!
//! What the adapter declares in its [`EmbedLimits`], which
//! `listen()` checks against the app:
//!
//! - The peer and local addresses, from `remote_addr` and `local_addr` where they are socket
//!   addresses.
//! - Per-request upgrades through `take_upgrade`, so a WebSocket gateway can share the port.
//! - Host extensions: what a poem middleware inserts into `Request::extensions` reaches the app.
//! - The mount prefix stripped by `Route::nest`.
//! - Streamed request and response bodies.
//! - A call cancelled `Disconnected` when the peer resets an HTTP/2 stream before the response's
//!   head.
//! - A graceful stop that serves a request still arriving (the app answers it 503) and sends
//!   HTTP/2 GOAWAY.
//! - The app's response extensions, `Routing` included, kept in poem's response, where a
//!   middleware around the endpoint reads them.
//! - Built-in forward: `OriginalPath`, from `req.original_uri()`.
//!
//! # Not supported
//!
//! - `Miss::Forward`: a poem `Endpoint` answers every request it is handed.
//! - TLS information: `ConnInfo::tls` is `None`.
//! - Cancelling an HTTP/1.1 call whose peer closed the connection before the response's head:
//!   poem awaits hyper's connection again after it ends on the peer's close, which keeps the call
//!   running until it answers. The execution observes the disconnect at the response body's next
//!   failed write.
//! - Mounting the endpoint with `Route::at("/api/*path", ..)`, which leaves the prefix on the
//!   path the app reads.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod endpoint;
mod run;

use ulo_http::embed::{Disconnect, Embed, EmbedLimits, OriginalPath};

pub use endpoint::{PoemEndpoint, endpoint};
pub use run::run;

/// The poem host, as [`ulo_http::embed::Embed`] names it. Written through the aliases
/// [`Embedded`] and [`Handle`] rather than by name.
pub struct Poem;

impl Embed for Poem {
    const NAME: &'static str = "poem";

    type HostRequest<'r> = poem::Request;

    fn limits() -> EmbedLimits {
        EmbedLimits::NONE
            .without_forward_miss("a poem `Endpoint` answers every request it is handed, and poem offers no way to hand one back to the router")
            .without_tls_info("the adapter reads no TLS state off poem's request, so `ConnInfo::tls` is `None`")
            .without_pending_close(
                "poem awaits hyper's connection again after it ends on the peer's close, which keeps an HTTP/1.1 call running until it answers",
            )
            .disconnect(Disconnect::AtNextWrite)
    }

    fn builtin_forwards(embedded: ulo_http::embed::Embedded<Self>) -> ulo_http::embed::Embedded<Self> {
        embedded.forward(|req: &poem::Request| Some(OriginalPath::from(req.original_uri())))
    }
}

/// The embedding server for poem, [`ulo_http::embed::Embedded`]`<Poem>`: bound to the app like any
/// server, and binding no socket. Its constructor registers the built-in `forward` of
/// `OriginalPath`.
pub type Embedded = ulo_http::embed::Embedded<Poem>;

/// Its handle, [`ulo_http::embed::Handle`]`<Poem>`, from `Embedded::handle`: what [`endpoint()`]
/// mounts and [`run()`] wires.
pub type Handle = ulo_http::embed::Handle<Poem>;
