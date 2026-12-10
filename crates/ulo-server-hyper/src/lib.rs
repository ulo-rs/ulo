//! The accept loop every socket-owning `ulo` server over hyper shares: the HTTP backend
//! (`ulo-http-hyper`), the gRPC server and the standalone WebSocket server. An application does not
//! use this crate directly; a transport crate building a hyper server does.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.3"
//! ulo-net = "=0.1.0-alpha.3"
//! ulo-server-hyper = "=0.1.0-alpha.3"
//! hyper = { version = "1", features = ["server", "http1"] }
//! ```
//!
//! No cargo features.
//!
//! [`Serve`] adopts the listeners `ulo-net` bound through a [`Listener`], the plug point a runtime
//! crate implements with its own sockets and TLS stack: `ulo-listener-tokio` and `ulo-listener-smol`.
//! It accepts on every listener, finishes each connection's handshake under
//! [`ServeConfig::handshake_timeout`], and spawns one task per accepted connection through the
//! app's `Runtime`, handing the connection to a closure the consumer supplies. The closure is where
//! the servers differ: it drives hyper's `auto`, `http2` or `http1` builder over [`Accepted::io`],
//! and starts the connection's graceful shutdown when [`Accepted::draining`] resolves.
//!
//! ```
//! use std::convert::Infallible;
//! use std::future::poll_fn;
//! use std::pin::pin;
//! use std::sync::Arc;
//!
//! use ulo_server_hyper::{Accepted, Listener, Serve, ServeConfig};
//!
//! /// A server's `bind` and `serve` in one: plain HTTP/1.1 answering `hello` on every listener.
//! async fn hello<L: Listener>(listeners: Vec<ulo_net::BoundListener>, runtime: Arc<dyn ulo::Runtime>) -> Result<(), ulo::BoxError> {
//!     let serve = Serve::<L>::new(listeners, None, &ServeConfig::default(), runtime)?;
//!     let http1 = hyper::server::conn::http1::Builder::new();
//!     serve
//!         .run(move |accepted: Accepted<L>| {
//!             let http1 = http1.clone();
//!             async move {
//!                 let Accepted { io, draining, .. } = accepted;
//!                 let service = hyper::service::service_fn(|_| async { Ok::<_, Infallible>(hyper::Response::new(String::from("hello"))) });
//!                 let mut conn = pin!(http1.serve_connection(io, service));
//!                 let mut drained = pin!(draining.wait());
//!                 let mut shutting_down = false;
//!                 let _ = poll_fn(|cx| {
//!                     if !shutting_down && drained.as_mut().poll(cx).is_ready() {
//!                         shutting_down = true;
//!                         conn.as_mut().graceful_shutdown();
//!                     }
//!                     conn.as_mut().poll(cx)
//!                 })
//!                 .await;
//!             }
//!         })
//!         .await
//! }
//! ```
//!
//! [`Serve::drain`] stops accepting, drops the listeners and resolves every connection's
//! `draining`, then waits for the connection tasks; [`Serve::close`] aborts whatever is left, and
//! [`Serve::close_after`], a server's `close`, first polls every connection and every task spawned
//! through [`Serve::executor`] once, then gives them a grace to end before it aborts them. A
//! failed or timed-out handshake is logged at `debug` with the peer and the connection dropped;
//! the accept loop is unaffected. A failed accept other than a peer's refusal, reset or abort is
//! logged at `error` and retried after [`ACCEPT_BACKOFF`]. [`ReadCount`], handed in through
//! [`ServeConfig::read_count`], counts the connections the server has read from.
//!
//! What hyper needs beyond a connection's I/O comes from the app's runtime too: [`RuntimeExecutor`]
//! spawns HTTP/2's stream tasks and [`RuntimeTimer`] times the HTTP/1.1 header read. [`FuturesIo`]
//! carries a `futures-io` stream into hyper's I/O traits and hyper's own I/O, an upgraded
//! connection, out to `futures-io`'s.
//!
//! # Supported
//!
//! - Any runtime the app is given, through its `ulo::Runtime` and `ulo::Timer`.
//! - Any number of listeners per server, plain or TLS, each accepting on its own task.
//! - TLS handshakes on the connection's task, bounded by the handshake timeout and abandoned at
//!   the drain.
//!
//! # Not supported
//!
//! - Protocols: this crate speaks none. The closure drives hyper's builders; HTTP/3 is outside
//!   hyper.
//! - A per-server connection cap: every accepted connection gets a task.
//!
//! Nothing here starts or names a runtime. hyper itself depends on tokio with its `sync` feature,
//! for a channel inside its upgrade future, so tokio's synchronisation primitives are in every
//! hyper server's tree, this crate's included; its executor, reactor and timers are not.

#![warn(missing_docs)]

mod compat;
mod listener;
mod rt;
mod serve;

pub use compat::FuturesIo;
pub use listener::{Incoming, Io, Listener, ReadCount, tls_info};
pub use rt::{RuntimeExecutor, RuntimeTimer};
pub use serve::{ACCEPT_BACKOFF, Accepted, Draining, Serve, ServeConfig};
