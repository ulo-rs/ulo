//! The runtime-free half of `ulo-rpc`'s TCP links (transports DESIGN §5.3), shared by `ulo-rpc-tcp`
//! on tokio and `ulo-rpc-tcp-smol` on `async-io`'s sockets.
//!
//! An implementation crate for link authors: a TCP link over another runtime's sockets is built on
//! it, as those two are. Application code does not depend on it; an application names
//! `ulo_rpc_tcp::Tcp` or `ulo_rpc_tcp_smol::Tcp`, which carry this wire. Its names and shapes follow
//! what the links need and change with them.
//!
//! What lives here is everything the wire decides: each frame a 4-byte big-endian length then the
//! frame, bounded by `max_frame`; a server answering a request or `open` over it `bad_request`
//! with `payload_too_large` where the frame's leading bytes name its call, and delivering an item
//! over it to the server as `in_too_large`, whose answer is the server's, reading the frame's
//! declared length and dropping it either way, and reading the next frame; a server mapping each
//! connection's call ids to ids of its own; a server reading a connection's next frame only while
//! that connection's writer has room; a server connection idle for `idle_timeout`, 60 s unset, sent
//! `goaway` and closed; the accept loop held at `max_connections`;
//! the writer queue each connection's frames go out through in the order their sends were called;
//! `goaway` at the drain, a connection registered after it included; the inbound stream ending
//! once the draining server holds no call, the link answering later requests `unavailable`; and
//! every connection, a server's and a client's, ending at `close` and reading what its peer still
//! sends until the peer closes its half, the whole connection dropped [`CUT_GRACE`](ulo_transport::CUT_GRACE) after `close`
//! ends; a client connection ends the same way at the link's drop or its reply lane's, its grace
//! counted from the drop. A link supplies its sockets: a listener adopted from `ulo-net`'s
//! [`BoundListener`](ulo_net::BoundListener) behind [`Accept`], each accepted connection's TLS
//! handshake in an [`Incoming`], and a connected client's two halves, all on `futures-io`'s
//! traits. Every task the core starts is spawned on the runtime the link hands it, and every wait
//! goes through the app's `Timer`, that runtime's timer, or a channel that needs none.

mod leading;
mod link;

pub use link::{ACCEPT_BACKOFF, Accept, Core, DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_FRAME, Incoming, Reader, Writer};
