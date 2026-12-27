//! The UDP link for `ulo-rpc`: [`Udp`] carries unary calls and events, one frame per datagram,
//! each reply sent to the address its request came from.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-rpc = "=0.1.0-alpha.5"
//! ulo-rpc-udp = "=0.1.0-alpha.5"
//! ulo-runtime-tokio = "=0.1.0-alpha.5"
//! ```
//!
//! The crate has no cargo features. It is tokio-bound: the link spawns through
//! `ulo-runtime-tokio`, so it needs a tokio runtime: the one current where it is built, or else
//! the one current where `RpcClient::new` takes it or the app's `connect` or `listen` first reaches
//! it, or one given with [`Udp::with_handle`].
//!
//! A server binds the link through [`ulo_rpc::Server`], and a client calls through
//! [`ulo_rpc::RpcClient`] or [`ulo_rpc::RpcClientModule`]:
//!
//! ```
//! # fn f(app: ulo::App<ulo::Connected>) {
//! use ulo_rpc_udp::Udp;
//!
//! app.bind(ulo_rpc::Server::new(Udp::new("0.0.0.0:7001")));
//! # }
//! # async fn g() -> Result<(), Box<dyn std::error::Error>> {
//! # use std::sync::Arc;
//! # use ulo_rpc_udp::Udp;
//! // Outside an app, on the tokio runtime current here.
//! let runtime = Arc::new(ulo_runtime_tokio::Tokio::current());
//! let metrics = ulo_rpc::RpcClient::new(Udp::new("10.0.0.5:7001"), runtime)?;
//! metrics.emit("metrics.sample", &42u64).await?;
//! # Ok(()) }
//! ```
//!
//! # Delivery
//!
//! No guarantee and no order: a datagram may be lost, duplicated by the network or overtaken, and
//! nothing resends one. A request or a reply lost on the way is the caller's own `Timeout`, and an
//! event lost is reported to no one. A request the network duplicates while the first copy is in
//! flight is dropped by the server, which keys a call by the sender's address and id, so its
//! handler runs once and the caller reads the first copy's answer; a copy arriving after that
//! answer was sent runs the handler again, its answer dropped by the client. An event the network
//! duplicates runs its handler twice.
//! The caller names the server it sends to ([`DeliveryMode::Addressed`](ulo_rpc::DeliveryMode::Addressed)), so a handler of an event
//! declared `every_instance` is refused at startup.
//!
//! # Sockets and reconnecting
//!
//! A client holds no connection: its first call binds a socket and connects it to the server's
//! address, a host name resolved then. Where the server's host reports the port unreachable (ICMP),
//! the calls waiting on that socket fail `Unavailable` naming the address they were sent to, and
//! the next call binds a new socket, resolving the name again. Where nothing answers at all, each
//! call fails with its own `Timeout`. A name resolving to several addresses is sent to the first
//! (see [`Udp`]). A call that times out or is dropped sends the server `cancel`, a datagram like
//! any other; the server has no other way to learn its caller is gone.
//!
//! # A pattern nothing handles
//!
//! A socket receives every pattern, so a request naming a pattern the server routes nowhere
//! reaches the server, which answers it `Unavailable` with `reason: "pattern_unhandled"`, unless a
//! global error handler claims it. An event naming one is logged at `warn` and dropped; the
//! caller's `emit` has already succeeded.
//!
//! # Limits
//!
//! - A frame is at most 65,507 bytes, the envelope included: the largest UDP payload over IPv4.
//!   The client fails a call whose frame is larger `BadRequest` with
//!   `reason: "payload_too_large"` before sending it, and a server answers a reply that would be
//!   larger `err` of kind `internal`.
//! - The operating system may send less. macOS refuses a datagram over 9,216 bytes unless the
//!   `net.inet.udp.maxdgram` sysctl is raised. A client's call over the system's limit then fails
//!   `Unavailable` with the system's error, and a server's reply over it is lost, its caller
//!   seeing its own `Timeout`.
//! - Unary calls and events only. A handler of a streamed shape is refused at startup, and a
//!   streamed call fails `Unimplemented` with `reason: "shape_unsupported"` before any I/O.
//! - At `close` the server answers `unavailable` every request its socket already holds; a
//!   datagram arriving after the socket closes reaches no one, and its caller sees its own
//!   `Timeout`.
//! - No TLS: DTLS is not supported.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod link;

pub use link::Udp;
