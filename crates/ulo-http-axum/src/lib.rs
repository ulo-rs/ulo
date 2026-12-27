//! Runs a `ulo` application inside an axum server: the one tower embedding. The host owns the
//! sockets, its own middleware wraps the app, and the app answers through `embedded.service()`,
//! nested or as the fallback.
//!
//! Build an [`Embedded`], keep its [`Handle`], bind the `Embedded` to the app, mount
//! `handle.service()` in the axum router behind [`HostLayer`], and serve both with [`run()`].
//! Every embedding setting is [`ulo_http::embed::Embedded`]'s: `nested_at`, `max_body`,
//! `peer_addr`, `forward`, `on_miss`.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-http-axum = "=0.1.0-alpha.5"
//! ulo-runtime-tokio = "=0.1.0-alpha.5"
//! axum = "0.8"
//! tokio = { version = "1", features = ["net"] }
//! tower = "0.5"
//! ```
//!
//! No cargo features. axum is built with `tokio`, `http1`, `http2` and `original-uri`.
//!
//! ```
//! # use std::net::SocketAddr;
//! # use ulo::App;
//! # #[ulo::module]
//! # struct AppModule;
//! # async fn f(listener: tokio::net::TcpListener) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! use tower::Layer;
//!
//! let server = ulo_http_axum::Embedded::new().nested_at("/api").peer_addr(true);
//! let embedded = server.handle();
//! let app = App::builder(AppModule).runtime(ulo_runtime_tokio::Tokio::current()).wire()?.connect().await?.bind(server).listen().await?;
//!
//! let router = axum::Router::new()
//!     .nest_service("/api", ulo_http_axum::HostLayer.layer(embedded.service()))
//!     .into_make_service_with_connect_info::<SocketAddr>();
//! ulo_http_axum::run(app, &embedded, axum::serve(listener, router), ulo_runtime_tokio::shutdown_signal()).await?;
//! # Ok(())
//! # }
//! ```
//!
//! `nest_service` strips the prefix before the app sees the path. [`HostLayer`], wrapped around
//! the app's service, supplies the peer address and the original path, which axum keeps in
//! `ConnectInfo` and `OriginalUri`.
//!
//! # Supported
//!
//! What the adapter declares in its [`EmbedLimits`], which
//! `listen()` checks against the app:
//!
//! - The peer address, from `ConnectInfo<SocketAddr>` through [`HostLayer`], once the router is
//!   served with `into_make_service_with_connect_info::<SocketAddr>()` and the embedding says so
//!   with `.peer_addr(true)`.
//! - Per-request upgrades through hyper's `OnUpgrade`, so a WebSocket gateway can share the port.
//! - Host extensions: what an axum layer inserts into the request's `http::Extensions` reaches
//!   the app.
//! - The mount prefix stripped by `nest_service`.
//! - Streamed request and response bodies.
//! - A call cancelled `Disconnected` when the peer closes an HTTP/1.1 connection or resets an
//!   HTTP/2 stream before the response's head, and a dropped response body observed at the
//!   disconnect.
//! - A graceful stop that serves a request still arriving (the app answers it 503) and sends
//!   HTTP/2 GOAWAY.
//!
//! # Not supported
//!
//! - The peer address without `.peer_addr(true)`: a handler reading `Dep<ClientAddr>` without
//!   `Option` is refused at `listen()`.
//! - `Miss::Forward`: a tower service answers every request it is handed, and axum offers no way
//!   to hand one back to the router.
//! - TLS information: `ConnInfo::tls` is `None` whatever the host terminated.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod layer;
mod run;

use hyper_util::rt::TokioIo;
use tokio_util::compat::TokioAsyncReadCompatExt;
use ulo::BoxError;
use ulo_http::embed::{Embed, EmbedLimits};
use ulo_http::{OnUpgrade, Upgraded};

pub use layer::{HostLayer, HostService};
pub use run::run;

/// The axum host, as [`ulo_http::embed::Embed`] names it. Written through the aliases
/// [`Embedded`], [`Handle`] and [`Service`] rather than by name.
pub struct Axum;

impl Embed for Axum {
    const NAME: &'static str = "axum";

    type HostRequest<'r> = http::request::Parts;

    fn limits() -> EmbedLimits {
        EmbedLimits::NONE
            .without_peer_addr(
                "axum supplies the peer address only through `ConnectInfo`, which `into_make_service_with_connect_info` inserts; \
                 `.peer_addr(true)` says the router is served that way",
            )
            .without_forward_miss("a tower service answers every request it is handed, and axum offers no way to hand one back to the router")
            .without_tls_info("the adapter reads no TLS state off axum's request, so `ConnInfo::tls` is `None`")
    }

    /// Hyper's `OnUpgrade`, which axum's server leaves in a request's extensions.
    fn take_upgrade(extensions: &mut http::Extensions) -> Option<OnUpgrade> {
        let pending = extensions.remove::<hyper::upgrade::OnUpgrade>()?;
        Some(OnUpgrade::new(async move {
            let upgraded = pending.await?;
            Ok::<_, BoxError>(Upgraded::from_futures(TokioIo::new(upgraded).compat()))
        }))
    }
}

/// The embedding server for axum, [`ulo_http::embed::Embedded`]`<Axum>`: bound to the app like any
/// server, and binding no socket.
pub type Embedded = ulo_http::embed::Embedded<Axum>;

/// Its handle, [`ulo_http::embed::Handle`]`<Axum>`, from `Embedded::handle`: the service to mount
/// and the shutdown signal [`run()`] wires.
pub type Handle = ulo_http::embed::Handle<Axum>;

/// The tower service the host mounts, [`ulo_http::embed::Service`]`<Axum>`, from
/// `Handle::service`. Wrap it in [`HostLayer`] so the app reads the peer address and the original
/// path.
pub type Service = ulo_http::embed::Service<Axum>;
