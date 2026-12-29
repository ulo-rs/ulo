//! The Redis link for `ulo-rpc`: [`Redis`] carries calls over Redis Pub/Sub, a channel per
//! pattern, each message one whole frame, and each client's replies on a reply channel of its own.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-rpc = "=0.1.0-alpha.6"
//! ulo-rpc-redis = "=0.1.0-alpha.6"            # features = ["tls"] for `rediss://`
//! ulo-runtime-tokio = "=0.1.0-alpha.6"
//! ```
//!
//! Cargo features:
//!
//! - `tls`: `rediss://` URLs, through rustls with the webpki roots. Off by default; without it,
//!   and with no other crate in the build turning on the `redis` crate's TLS support
//!   (`ulo-ws-redis` does), a `rediss://` URL is refused where the link is taken: in a server's
//!   `prepare`, and by `RpcClient::new` as `UnusableLink`.
//! - `integration` and `conformance-probe` build the crate's own tests and are not for
//!   applications.
//!
//! The crate is tokio-bound: the link spawns through `ulo-runtime-tokio`, so it needs a tokio
//! runtime: the one current where it is built, or else the one current where `RpcClient::new` takes
//! it or the app's `connect` or `listen` first reaches it, or one given with
//! [`Redis::with_handle`].
//!
//! A server binds the link through [`ulo_rpc::Server`], and a client calls through
//! [`ulo_rpc::RpcClient`] or [`ulo_rpc::RpcClientModule`]:
//!
//! ```
//! # fn f(app: ulo::App<ulo::Connected>) {
//! app.bind(ulo_rpc::Server::new(ulo_rpc_redis::Redis::url("redis://cache:6379")));
//! # }
//! # async fn g() -> Result<(), Box<dyn std::error::Error>> {
//! # use std::sync::Arc;
//! // Outside an app, on the tokio runtime current here.
//! let runtime = Arc::new(ulo_runtime_tokio::Tokio::current());
//! let billing = ulo_rpc::RpcClient::new(ulo_rpc_redis::Redis::url("redis://cache:6379"), runtime)?;
//! let total: u64 = billing.request("invoices.total", &"acme").await?;
//! # Ok(()) }
//! ```
//!
//! # Delivery
//!
//! At most once: Pub/Sub keeps no message, so one published while no connection subscribes to
//! its channel reaches no one. Ordered per channel. Every server instance subscribed to a pattern
//! receives each message on it ([`DeliveryMode::FanOut`](ulo_rpc::DeliveryMode::FanOut)). A request runs its handler on each, and
//! the client answers the first reply and drops the rest; an event left at its default runs its
//! handler on each too. Such a pattern supports one server instance, and a server mounting its
//! handler logs a `warn` saying so. An event declared `every_instance` reaches every instance.
//!
//! # Reconnecting
//!
//! A server's Pub/Sub connection that drops is reconnected, an attempt every 500 ms until one
//! succeeds, each attempt ending at [`connect_within`](Redis::connect_within) when Redis accepts
//! the connection and does not answer, and its channels subscribed again; what was published
//! meanwhile is lost. Each side publishes through the redis crate's `ConnectionManager`, which
//! reconnects after a lost connection but does not retry the publish that found it lost: the first
//! publish on a connection Redis has closed fails with the connection's error. After a Redis
//! restart a server's first reply is lost and its caller waits out its own `Timeout`; a client's
//! first publish after Redis closed its publisher connection fails the call `Unavailable`. A
//! client's reply channel is never subscribed again: when the client's Pub/Sub connection drops,
//! every call waiting on it fails `Unavailable`, and the next call connects again under a new reply
//! channel. A server's `listen` and a client's connect wait for Redis at most
//! [`connect_within`](Redis::connect_within), 30 s unset, and fail with [`ConnectTimedOut`]
//! when it runs out.
//!
//! # A pattern nothing handles
//!
//! A server subscribes the channels of the patterns it routes and no others. A request on a
//! pattern no server subscribes to reaches no subscriber, and the `PUBLISH` receiver count of zero
//! fails the call `Unavailable` with `reason: "no_destination"`. An event on such a pattern is
//! lost and the caller's `emit` succeeds: the link reads no receiver count for an event. The count
//! is read on the node the client's connection reaches; across a Redis Cluster's nodes or a
//! replica it can be zero for a message other nodes deliver ([`Redis`]).
//!
//! # Limits
//!
//! The link sets no frame limit of its own, and Redis's limits on a frame apply to both sides:
//!
//! - `proto-max-bulk-len`, 512 MiB by default. A `PUBLISH` over it is refused with a protocol
//!   error and Redis closes the publisher's connection: the call that carried the frame fails
//!   `Unavailable` naming the error, and the next publish on that connection fails once more
//!   before the connection manager has reconnected. A reply over it is lost, and so is the next
//!   reply published on that connection, their callers waiting out their own `Timeout`.
//! - `client-output-buffer-limit` for `pubsub` clients, 32 MiB hard and 8 MiB over 60 s by
//!   default. Redis closes a subscriber whose queued messages pass it. A client's reply
//!   connection closed this way fails every call waiting on it `Unavailable` (the connection
//!   drop above); a server's request connection closed this way loses every message queued for it
//!   and whatever is published before the reconnect, whose callers wait out their own `Timeout`.
//!
//! A server's inbound queue is unbounded, and a request over the server's `max_inflight` is
//! refused `unavailable` with a `RetryAfter` detail rather than left in Redis.
//!
//! # The wire
//!
//! Every message is one whole frame in the link's codec. A `req` or `open` frame carries the
//! caller's reply channel, `ulo:rpc:reply:<uuid>`, in its headers as `ulo-reply`, which the server
//! removes before a handler reads them. `in`, `in_end` and `cancel` frames travel on
//! `ulo:rpc:control`, which every server subscribes to. A caller's frame ids are offset by a
//! random base of its own, so two callers never name the same call.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod link;

pub use link::Redis;
pub use ulo_rpc::ConnectTimedOut;
