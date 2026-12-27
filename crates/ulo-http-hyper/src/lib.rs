//! The hyper backend for `ulo-http`, the reference server and the default: one
//! [`ulo_http::Backend`] that owns the listeners. `ulo-server-hyper`'s accept loop accepts and
//! performs the TLS handshake; each connection is served by hyper's connection builders,
//! configured from the server's settings, and each request is converted into a
//! [`ulo_http::Request`] and answered by the [`AppService`](ulo_http::AppService). `ulo-http` owns
//! routing.
//!
//! An application binds [`Server`], `ulo_http::Server` over this backend on tokio, or
//! [`ServerOn`] on another runtime's listener. Every builder setting is
//! [`ulo_http::Server`]'s: endpoints, TLS, body limits, timeouts, h2c.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-http-hyper = "=0.1.0-alpha.5"
//! # For `ServerOn` on smol, the second example below:
//! ulo-listener-smol = "=0.1.0-alpha.5"
//! ```
//!
//! | Feature | Default | What it adds |
//! | --- | --- | --- |
//! | `tokio` | on | The tokio listener (`ulo-listener-tokio`) and the [`Hyper`] and [`Server`] aliases over it. Off, the backend serves on the listener the caller names through [`HyperOn`] and [`ServerOn`], and no tokio runtime crate is built. |
//!
//! ```
//! # use ulo::{App, Connected};
//! # async fn f(app: App<Connected>) -> Result<(), Box<dyn std::error::Error>> {
//! let app = app.bind(ulo_http_hyper::Server::new("0.0.0.0:8080")).listen().await?;
//! # Ok(())
//! # }
//! ```
//!
//! The runtime is the listener's: [`Server`] serves on tokio's sockets through `ulo-listener-tokio`,
//! the default `tokio` feature, and [`ServerOn`] on any other listener, smol's through
//! `ulo-listener-smol`:
//!
//! ```
//! # use ulo::{App, Connected};
//! # fn f(app: App<Connected>) {
//! let server = ulo_http_hyper::ServerOn::<ulo_listener_smol::SmolListener>::new("0.0.0.0:8080");
//! app.bind(server);
//! # }
//! ```
//!
//! Either way the connections, HTTP/2's stream tasks and the header-read clock run on the app's
//! runtime and `Timer`.
//!
//! # Supported
//!
//! [`BackendLimits::NONE`](ulo_http::BackendLimits::NONE): `prepare` refuses no setting on this
//! backend.
//!
//! - HTTP/1.0 and HTTP/1.1, and HTTP/2 over TLS. ALPN offers `h2` and `http/1.1`, and the
//!   protocol it settles is the one served: HTTP/2 after `h2`, HTTP/1.1 after `http/1.1` or when
//!   the client named no protocol (RFC 9113 §3.3). A client that then speaks the other protocol
//!   has its connection closed, with no request reaching the app.
//! - h2c, HTTP/2 without TLS by prior knowledge, when the server enables `.h2c(true)`.
//! - TLS through `ulo_net::Tls`, on every endpoint of the server.
//! - Inherited sockets and port 0.
//! - Per-request HTTP/1.1 upgrades through hyper's upgrade future, so a WebSocket gateway can
//!   share the HTTP port.
//! - Streamed request and response bodies.
//! - `header_timeout` as hyper's HTTP/1.1 header-read timeout, `handshake_timeout` on the TLS
//!   handshake, and `max_concurrent_streams` as HTTP/2's `SETTINGS_MAX_CONCURRENT_STREAMS`.
//!
//! # Not supported
//!
//! - HTTP/3.
//! - h2c through an HTTP/1.1 `Upgrade: h2c` request; hyper serves h2c by prior knowledge only.
//! - WebSocket over HTTP/2 (RFC 8441 extended CONNECT): the HTTP/2 builder leaves hyper's
//!   connect protocol off. An extended CONNECT, or a request with an `Upgrade` field, gets its
//!   HTTP/2 stream reset with `PROTOCOL_ERROR` and never reaches the app.
//! - A head-read clock on HTTP/2: `header_timeout` bounds HTTP/1.1 only.
//!
//! `max_concurrent_streams` at `Count::Default` sends hyper's own value, which hyper places outside
//! its stability guarantee.
//!
//! The backend reads requests off the wire, and answers an HTTP/1.1 request with no `Host` field
//! itself, an absolute-form target's included, with a 400 problem document and
//! `Connection: close`, before the app sees it (RFC 9112 §3.2). An empty `Host` is a field and
//! passes, HTTP/1.0 needs none, and HTTP/2 carries `:authority`. An embedding host keeps its own
//! rule for such a request.
//!
//! On `close`, the connections the drain left are given 500 ms to write the answers of the calls
//! the drain abandoned, then aborted.
//!
//! An application running inside another framework's server binds `ulo_http::embed::Embedded`
//! through that framework's adapter crate instead: `ulo-http-axum`, `ulo-http-actix`,
//! `ulo-http-poem`, `ulo-http-rocket` or `ulo-http-salvo`.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod backend;
mod convert;

pub use backend::HyperOn;
pub use ulo_server_hyper::ReadCount;

/// The hyper backend on tokio's sockets, `ulo-listener-tokio`'s listener: the default. Named to
/// build the backend by hand, for [`HyperOn::read_count`] and `ulo_http::Server::with_backend`.
///
/// Needs the default `tokio` feature.
#[cfg(feature = "tokio")]
pub type Hyper = HyperOn<ulo_listener_tokio::TokioListener>;

/// [`ulo_http::Server`] over hyper on tokio: `ulo_http_hyper::Server::new("0.0.0.0:8080")`.
///
/// Its socket registers with the tokio runtime current where the app's `listen` is awaited, so the
/// app's runtime is `ulo_runtime_tokio::Tokio`. A `listen` with no tokio runtime current, or on one
/// built without `enable_io`, fails as `StartupError::Bind` with an error naming the endpoint.
/// Needs the default `tokio` feature.
#[cfg(feature = "tokio")]
pub type Server = ulo_http::Server<Hyper>;

/// [`ulo_http::Server`] over hyper on listener `L`, the runtime's sockets:
/// `ulo_http_hyper::ServerOn::<ulo_listener_smol::SmolListener>::new("0.0.0.0:8080")` on smol.
/// `L` is any `ulo_server_hyper::Listener`.
pub type ServerOn<L> = ulo_http::Server<HyperOn<L>>;
