//! The runtime-free half of `ulo-rpc`'s TCP links, shared by `ulo-rpc-tcp` on tokio and
//! `ulo-rpc-tcp-smol` on `async-io`'s sockets.
//!
//! This is a crate for link authors. An application names `ulo_rpc_tcp::Tcp` or
//! `ulo_rpc_tcp_smol::Tcp` and does not depend on it. A TCP link over another runtime's sockets is
//! built on it, as those two are; its names and shapes follow what those links need and change
//! with them.
//!
//! ```toml
//! [dependencies]
//! ulo-net = "=0.1.0-alpha.3"
//! ulo-rpc-tcp-core = "=0.1.0-alpha.3"
//! ```
//!
//! The crate has no cargo features.
//!
//! # How a link uses it
//!
//! A link holds one [`Core`], forwards its builder methods to the `set_` setters, and maps each
//! `ulo_rpc::Link` method to the [`Core`] method of the same name:
//!
//! - `capabilities` to [`Core::capabilities`], `bound` to [`Core::bound`];
//! - a server's `prepare` to [`Core::prepare`], handing it the app's timer and the runtime a host
//!   name is resolved on, then `listen` to [`Core::listen`], whose `adopt` closure turns the
//!   [`BoundListener`](ulo_net::BoundListener) into the link's [`Accept`];
//! - a client's `usable` to [`Core::check_client`], and `connect` to [`Core::dial`], handing it a
//!   closure that connects one address, then, with [`Core::client_tls`] answering a configuration,
//!   through a TLS client's handshake on the socket, and to [`Core::connect`] with the socket's or
//!   the TLS stream's [`Reader`] and [`Writer`];
//! - `drain` and `close` to [`Core::drain`] and [`Core::close`].
//!
//! The link supplies the sockets and the runtime: every task the core starts is spawned on the
//! runtime the link hands it, and every wait goes through the app's `Timer`, that runtime's timer,
//! or a channel that needs none.
//!
//! ```
//! use ulo_rpc_tcp_core::Core;
//!
//! // What a link's `Tcp::new(endpoint).max_frame(4 MiB)` builds.
//! let mut core = Core::new(ulo_net::EndpointSpec::from("10.0.0.5:7000"));
//! core.set_max_frame(4 * 1024 * 1024);
//! assert_eq!(core.max_frame(), 4 * 1024 * 1024);
//! // An IP address and port, no TLS: a client may connect to it.
//! assert!(core.check_client().is_ok());
//! ```
//!
//! # The wire
//!
//! - Each frame is a 4-byte big-endian length, then the frame in the link's codec, bounded by
//!   `max_frame` ([`DEFAULT_MAX_FRAME`] unset). Calls are multiplexed by `id` over one connection,
//!   and a server maps each connection's ids to ids of its own.
//! - A frame over `max_frame` arriving at a server is read to its declared length and dropped, the
//!   body never buffered. When its first 4 KiB name a request or a streamed request's `open`, the
//!   server answers it `bad_request` with `payload_too_large`; an item of a streamed request in
//!   flight is delivered to the server as `in_too_large`, which the server answers; an event, or a
//!   frame whose first 4 KiB name no call, is dropped unanswered. The connection reads the next
//!   frame either way. A reply frame over `max_frame` arriving at a client is read to its declared
//!   length and dropped the same way, and the call its first 4 KiB name fails `bad_request` with
//!   `payload_too_large`, a streamed reply's item also sending the server `cancel` for it; the
//!   connection reads the next frame. A reply frame whose first 4 KiB name no call drops the
//!   client's connection.
//! - A server reads a connection's next frame only while that connection's writer has room, so a
//!   peer that does not read its answers stops being read.
//! - A server connection idle for `idle_timeout` ([`DEFAULT_IDLE_TIMEOUT`] unset) is sent `goaway`
//!   and closed. The accept loop stops accepting at `max_connections`, unlimited unset.
//! - Each connection's frames go out in the order their sends were called.
//! - At the drain every connection is sent `goaway`, one registered after it included, queued
//!   behind the replies its writer already holds. The inbound stream ends once the draining
//!   server holds no call, and the link answers a later request `unavailable` itself.
//! - Every connection, a server's and a client's, ends at `close`: its writer shuts its half once
//!   what was queued is written, and the connection reads and discards what the peer still sends
//!   until the peer closes its half, the whole connection dropped
//!   [`CUT_GRACE`](ulo_transport::CUT_GRACE) after `close` ends. A client connection ends the same
//!   way at the link's drop or its reply lane's, its grace counted from the drop.

#![warn(missing_docs)]

mod leading;
mod link;

pub use link::{ACCEPT_BACKOFF, Accept, Core, DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_FRAME, Incoming, Reader, Writer};
