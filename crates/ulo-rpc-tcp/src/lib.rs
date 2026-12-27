//! The TCP link for `ulo-rpc` on tokio: [`Tcp`] carries a server's and a client's calls over TCP,
//! multiplexed by `id` over one connection per client.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-rpc = "=0.1.0-alpha.5"
//! ulo-rpc-tcp = "=0.1.0-alpha.5"
//! ulo-runtime-tokio = "=0.1.0-alpha.5"
//! ```
//!
//! The crate has no cargo features. It is tokio-bound: the link spawns through
//! `ulo-runtime-tokio`, so it needs a tokio runtime: the one current where it is built, or else
//! the one current where `RpcClient::new` takes it or the app's `connect` or `listen` first reaches
//! it, or one given with [`Tcp::with_handle`]. `ulo-rpc-tcp-smol` carries the same wire on smol, and a client of either
//! talks to a server of the other.
//!
//! A server binds the link through [`ulo_rpc::Server`], and a client calls through
//! [`ulo_rpc::RpcClient`] or [`ulo_rpc::RpcClientModule`]:
//!
//! ```
//! # fn f(app: ulo::App<ulo::Connected>) {
//! use ulo_rpc_tcp::Tcp;
//!
//! app.bind(ulo_rpc::Server::new(Tcp::new("0.0.0.0:7000")));
//! # }
//! # async fn g() -> Result<(), Box<dyn std::error::Error>> {
//! # use std::sync::Arc;
//! # use ulo_rpc_tcp::Tcp;
//! // Outside an app, on the tokio runtime current here.
//! let runtime = Arc::new(ulo_runtime_tokio::Tokio::current());
//! let billing = ulo_rpc::RpcClient::new(Tcp::new("10.0.0.5:7000"), runtime)?;
//! let total: u64 = billing.request("invoices.total", &"acme").await?;
//! # Ok(()) }
//! ```
//!
//! # Delivery
//!
//! At most once. A client writes each call once on its connection and never resends it. A call is
//! lost with its connection, and an event over the server's `max_frame` is dropped by the server
//! unanswered.
//! Ordered per connection, and every call shape is carried. The caller names the server it
//! connects to ([`DeliveryMode::Addressed`](ulo_rpc::DeliveryMode::Addressed)), so a handler of an event declared `every_instance` is
//! refused at startup.
//!
//! # Lost connections and reconnecting
//!
//! A client connects lazily, on its first call. A lost connection fails every call waiting on it
//! `Unavailable`, a call the server was running included, whose handler may have run; the server
//! cancels that call `Disconnected`. The next call connects again, resolving a host name again,
//! and no call is retried. A `goaway`, at the server's drain or its idle timeout, lets the calls
//! in flight finish and sends the next call over a new connection. A server that cannot be reached
//! fails each call `Unavailable` carrying the connect's error.
//!
//! # A pattern nothing handles
//!
//! A socket carries every pattern, so a request naming a pattern the server routes nowhere reaches
//! the server, which answers it `Unavailable` with `reason: "pattern_unhandled"`, unless a global
//! error handler claims it. An event naming one is logged at `warn` and dropped; the caller's
//! `emit` has already succeeded.
//!
//! # Limits
//!
//! - A frame is at most `max_frame` bytes, 1 MiB unset ([`Tcp::max_frame`]), set on the server's
//!   link and the client's alike. The client fails a call whose frame is larger `BadRequest` with
//!   `reason: "payload_too_large"` before writing it; a server answers a larger request the same
//!   way when its first 4 KiB name its call, ends a streamed request in flight the same way at a
//!   larger item, drops a larger event unanswered, and reads on each time. A larger reply fails its
//!   call at the client the same way, and the client reads on.
//! - A server closes a connection idle for 60 s ([`Tcp::idle_timeout`]) and stops reading a peer
//!   that does not read its answers.
//! - A server holds any number of connections unless [`Tcp::max_connections`] bounds them.
//! - TLS is set on each side: a server's certificate through `ulo_net::Tls` with no ALPN
//!   ([`Tcp::tls`]), a client's roots through `ulo_net::ClientTls` ([`Tcp::client_tls`]), which
//!   checks the server's certificate against the host name or IP address the client connects to.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod link;

pub use link::Tcp;
