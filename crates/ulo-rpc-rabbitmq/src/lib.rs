//! The RabbitMQ link for `ulo-rpc`, AMQP 0-9-1: [`RabbitMq`] carries calls through a queue per
//! pattern, replies through RabbitMQ's direct reply-to, and events through a fanout exchange per
//! pattern.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-rpc = "=0.1.0-alpha.6"
//! ulo-rpc-rabbitmq = "=0.1.0-alpha.6"
//! ulo-runtime-tokio = "=0.1.0-alpha.6"
//! ```
//!
//! No cargo feature is for applications: `integration` and `conformance-probe` build the crate's
//! own tests. `amqps://` selects TLS through lapin's default rustls support. The crate is
//! tokio-bound: the link spawns through `ulo-runtime-tokio`, so it needs a tokio runtime: the one
//! current where it is built, or else the one current where `RpcClient::new` takes it or the app's
//! `connect` or `listen` first reaches it, or one given with [`RabbitMq::with_handle`]. A server's
//! `listen` needs the app's `Timer`.
//!
//! A server binds the link through [`ulo_rpc::Server`], and a client calls through
//! [`ulo_rpc::RpcClient`] or [`ulo_rpc::RpcClientModule`]:
//!
//! ```
//! # fn f(app: ulo::App<ulo::Connected>) {
//! app.bind(ulo_rpc::Server::new(ulo_rpc_rabbitmq::RabbitMq::url("amqp://guest:guest@mq:5672/%2f")));
//! # }
//! # async fn g() -> Result<(), Box<dyn std::error::Error>> {
//! # use std::sync::Arc;
//! // Outside an app, on the tokio runtime current here.
//! let runtime = Arc::new(ulo_runtime_tokio::Tokio::current());
//! let billing = ulo_rpc::RpcClient::new(ulo_rpc_rabbitmq::RabbitMq::url("amqp://mq:5672/%2f"), runtime)?;
//! let total: u64 = billing.request("invoices.total", &"acme").await?;
//! # Ok(()) }
//! ```
//!
//! # Delivery
//!
//! At least once. A server settles a request or an event once its handler completes, so one whose
//! server dies mid-handler is delivered again to an instance still consuming, and handlers must be
//! idempotent. A request is acknowledged whether its handler answered or failed. An event is
//! acknowledged when its handler succeeds. One whose handler fails or passes its deadline is
//! rejected without requeueing, so the broker drops it, or dead-letters it where a policy on the
//! queue names a dead-letter exchange.
//!
//! The pattern queues and event exchanges are declared durable and requests and events published
//! persistent, so a broker restart keeps them; a server's `listen` is refused, naming the queue or
//! exchange and the fix, where the broker holds one of those names declared non-durable, and with
//! the broker's own text where it holds one declared otherwise, a quorum queue or an argument the
//! link does not send. A client publishes an event to an exchange the broker holds non-durable as
//! it stands, and logs the first at `warn` naming it; its connection is unaffected.
//!
//! One instance takes each request and each event left at its default
//! ([`DeliveryMode::Competing`](ulo_rpc::DeliveryMode::Competing)); an event declared
//! `every_instance` reaches each instance consuming when it is published, on a queue of the
//! instance's own, exclusive and auto-deleted, that does not outlive the instance's connection.
//! Ordered per queue with a single consumer. A request and its `cancel` travel separate queues, so
//! the broker may deliver the `cancel` first.
//!
//! Every pattern a server consumes shares one prefetch window following the server's
//! `max_inflight`, 1,024 unset, capped at 65,535, and 64 under
//! [`Count::Unlimited`](ulo_rpc::config::Count::Unlimited), so a request over the bound waits in
//! its queue rather than being refused.
//!
//! # Drain and close
//!
//! The drain cancels the server's consumers, and a message still in its queue goes to another
//! instance. A message the broker had already delivered under the prefetch window, and whose
//! handler has not started, does not run here: a request is answered `Unavailable` and
//! acknowledged, so no other instance runs it, and an event goes back to its queue. A server
//! stopped with a backlog refuses up to a prefetch window of requests this way. Such an answer is
//! sent at once, except for a request read after the last call in flight has ended, which waits
//! for `close`.
//!
//! A server's `close` answers every call it still holds `Unavailable` and closes its connection
//! once its writer has published those answers and every reply queued before them, from a task the
//! close does not hold, so a close cut short by a spent shutdown cap still delivers them; the task
//! lets go of the connection at the latest 2 s after the close began, on the app's `Timer`. Such a
//! call's request is acknowledged once its `Unavailable` is published, so the call runs at most
//! once: it is not handed to the next instance, whose caller would otherwise see the handler run
//! again after being told `Unavailable`. A request whose `Unavailable` could not be published stays
//! unacknowledged and is redelivered.
//!
//! # Reconnecting
//!
//! A server's serving connection runs lapin's auto-recovery: a dropped connection is reconnected
//! and its exchanges, queues, bindings and consumers are declared again under the same names, a
//! `warn` logged while it recovers. A broker restart is recovered the same way: the durable pattern
//! queues survive it, and the queues that do not, an `every_instance` event's queue of the
//! instance's own and the control queue, are declared again. A request published while the server
//! recovers waits in its pattern's queue.
//!
//! A client's connection does not recover, since a direct reply-to address dies with its channel:
//! when it drops, every call waiting on it fails `Unavailable`, and the next call connects again. A
//! client runs one connect at a time, which every call waits on and none cancels by giving up. A
//! server's `listen` and a client's connect wait for the broker at most
//! [`connect_within`](RabbitMq::connect_within), 30 s unset, and fail with [`ConnectTimedOut`]
//! when it runs out.
//!
//! # A pattern nothing handles
//!
//! A request is published `mandatory` through the default exchange to the queue named after its
//! pattern. With no such queue the broker returns it, and the call fails `Unavailable` with
//! `reason: "no_destination"`. A queue outlives the server that declared it, so a request to a
//! pattern a server once served and none consumes now waits in the queue, and the caller sees its
//! own `Timeout`; the next instance consuming the queue runs it. An event on a pattern no server
//! declared reaches no queue and is dropped by the broker, and the caller's `emit` succeeds.
//!
//! # Limits
//!
//! AMQP caps an exchange's name, a queue's, a routing key and a header's name at 255 bytes, so a
//! server serves a pattern of at most 241 bytes, whose event exchange `ulo.rpc.event.<pattern>` is
//! then 255, and an event declared `every_instance` on one of at most 208, whose queue of the
//! instance's own, `ulo.rpc.event.<pattern>.<uuid>`, is then 255. A server refuses a longer one in
//! `prepare`, a [`StartupError::Configure`](ulo::StartupError::Configure) naming each such
//! pattern, its length and the limit, before any server binds. A client fails a frame carrying a
//! longer name `BadRequest` with `reason: "name_too_long"` before publishing it, and the
//! connection carries the frames after it.
//!
//! A header value an AMQP publisher writes as text, a boolean, a number, a timestamp or UTF-8
//! bytes reaches a handler as text, and an array of them as the name repeated once per element;
//! a table, a decimal or bytes that are not UTF-8 does not reach a handler. A header name repeated
//! in a call is published as an array of its values. A request carrying a `reply_to` and no
//! `correlation_id` is answered to its `reply_to`, each held apart from the others.
//!
//! The link sets no frame limit of its own; the broker's `max_message_size` applies, 16 MiB by
//! default on RabbitMQ 4.1, and the broker closes the channel of a publisher that passes it:
//!
//! - A request, an event or a streamed request's item over it closes the client's channel. The
//!   send that carried it fails `Unavailable` with the broker's text, every other call waiting on
//!   that client fails `Unavailable` with it, and the next call connects again. The connection the
//!   channel was on stays open until the client closes.
//! - A reply over it closes the server's serving channel, which carries the consumer of every
//!   pattern. The server stays up and logs each consumer's failure at `warn`, but consumes no
//!   pattern from then on: requests wait in their queues and their callers time out, as do the
//!   callers of the requests in flight, until the server is restarted. The request that caused it
//!   was never acknowledged, so the broker delivers it to the next instance consuming its pattern,
//!   whose reply closes that instance's channel too. Remove the request from its queue, or raise
//!   the limit, before restarting.
//!
//! Bound a reply's size in the handler where it can approach the limit.
//!
//! # The wire
//!
//! A request is the payload published to the pattern's queue with `reply_to` and
//! `correlation_id`, and an event the payload without them, published to the pattern's event
//! exchange with the pattern as its routing key; call headers travel as AMQP headers. The client
//! receives replies through direct reply-to, each message one envelope frame, `res`, `err`, `item`
//! or `end`. A streamed request opens with an empty body and the header `ulo-t: open`; the server
//! answers it with `ulo-t: opened` before the caller sends anything more, and the request's items,
//! its end and every `cancel` travel through the fanout exchange `ulo.rpc.control`, which binds one
//! queue per server instance, carrying the call's `correlation_id`.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod link;

pub use link::RabbitMq;
pub use ulo_rpc::ConnectTimedOut;
