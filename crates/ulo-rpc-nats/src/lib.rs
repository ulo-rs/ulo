//! The NATS link for `ulo-rpc`: [`Nats`] carries an application's RPC calls over a NATS server,
//! each pattern a subject. Hand it to [`ulo_rpc::Server::new`] to serve the app's handlers, or to
//! [`ulo_rpc::RpcClientModule::for_root`] or [`ulo_rpc::RpcClient::new`] to call them.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-rpc = "=0.1.0-alpha.6"
//! ulo-rpc-nats = "=0.1.0-alpha.6"
//! ```
//!
//! The crate has no cargo feature for applications: `integration` and `conformance-probe` build its
//! own test suite. TLS is always compiled in. The crate is tokio-bound: the link spawns its
//! connections and tasks through `ulo-runtime-tokio`, so it needs a tokio runtime: the one current
//! where it is built, or else the one current where `RpcClient::new` takes it or the app's
//! `connect` or `listen` first reaches it, or one given with [`Nats::with_handle`].
//!
//! ```
//! use ulo::module;
//! use ulo_rpc::{RpcClientModule, Server};
//! use ulo_rpc_nats::Nats;
//!
//! // Serving: every handler the app mounts, each pattern subscribed as a subject.
//! # fn serve(app: ulo::App<ulo::Connected>) {
//! app.bind(Server::new(Nats::url("nats://bus:4222")));
//! # }
//!
//! // Calling: an `RpcClient` over the same NATS server, injected where this module is imported.
//! #[module(imports = [RpcClientModule::for_root(Nats::url("nats://bus:4222"))])]
//! pub struct BillingClientModule;
//! ```
//!
//! # Delivery
//!
//! - At most once. NATS core stores no message: a request published while no instance subscribes
//!   its subject reaches no one, and nothing acknowledges a request to NATS, so a server process
//!   that dies while handling one leaves its caller to its own `Timeout`.
//! - Ordered per publisher and subject.
//! - A request, and an event left at its default, reaches one instance: a server subscribes each
//!   pattern in a queue group, the application's root module's full type path unless
//!   [`Nats::group`] names one. An event whose handler is declared `every_instance` is a plain
//!   subscription and reaches every instance.
//! - A message is at most the server's `max_payload`, read from its `INFO`, 1 MiB on a NATS server
//!   left at its default. The client refuses a request, event or streamed item whose body alone is
//!   larger before publishing it, as `BadRequest` with `reason: "payload_too_large"`. NATS counts
//!   the headers, a call's own and the link's, toward the same limit and the client does not: a
//!   body that fits only without them is published, the NATS server closes the connection, and
//!   every call waiting on it fails `Unavailable`. Leave room for the headers below the limit.
//! - Over [`Server::max_inflight`](ulo_rpc::Server::max_inflight), 1,024 unset, a server answers a
//!   request `Unavailable` with a `RetryAfter` detail: NATS pushes each message as it is published,
//!   and the link holds none back.
//!
//! # When nothing handles a pattern
//!
//! - A request or streamed request on a subject no server subscribes is answered by NATS's
//!   no-responders status, which the client reports as `Unavailable` with
//!   `reason: "no_destination"`.
//! - An event on such a subject is dropped, and the emit succeeds.
//! - A server routes by the exact subject. A handler pattern holding a NATS wildcard, `*` or `>`,
//!   subscribes to every subject it matches, and a request on any subject other than the pattern
//!   as written is answered `Unavailable` with `reason: "pattern_unhandled"` unless a global error
//!   handler claims it.
//! - A request reaching a draining server can be lost: async-nats stops reading a drained
//!   subscription before the NATS server has stopped routing to it, and its caller sees its own
//!   `Timeout`.
//!
//! # Reconnects
//!
//! async-nats reconnects a lost connection with no limit on attempts, restoring its subscriptions.
//!
//! - A server keeps serving across the outage. A request published meanwhile reached another
//!   instance of its queue group, or no one.
//! - A client fails every call waiting on the lost connection `Unavailable`: the reply inbox is
//!   resubscribed, but what was published to it meanwhile is gone. The next call opens a new
//!   connection.
//! - The first connection is not retried. It tries the servers in the url in a random order, each
//!   at most once, passing over one that refuses the TCP connection. A host name that does not
//!   resolve, or a server that refuses the login, ends the attempt with the servers after it
//!   untried, so a list holding one such entry connects on some attempts and fails on others. A
//!   failed attempt fails a server's `listen`, and a client's call `Unavailable`. A connection that
//!   is accepted and never answered is bounded by [`Nats::connect_within`], 30 s unset, and fails
//!   with [`ConnectTimedOut`].
//!
//! # What the NATS server needs
//!
//! - Message headers, which NATS servers support from 2.2: call headers, the frame kind and
//!   no-responders travel in them.
//! - Subject permissions, where the account sets them. A server's connection subscribes to each
//!   pattern's subject and to `ulo.rpc.control`, publishes to the callers' `_INBOX.` subjects, and
//!   at `close` subscribes and publishes to an `_INBOX.` subject of its own. A client's connection
//!   publishes to the patterns' subjects and `ulo.rpc.control`, and subscribes to `_INBOX.`
//!   subjects of its own. The link does not report a permission the account lacks: a server denied
//!   a pattern's subject still listens and receives nothing on it, its callers answered
//!   `no_destination` where no other instance subscribes, and a client denied a pattern's subject or
//!   its `_INBOX.` subjects sees its own `Timeout`.
//! - Authentication: a user and password, or a token, written in the url's userinfo, or one of
//!   [`NatsAuth`]'s four logins, a token, a user and password, an NKey seed or a credentials file,
//!   set with [`Nats::auth`]. Both on one link is refused where the link is taken. A server
//!   denying the connection a subscription to its `_INBOX.` subjects ends a server's `close`
//!   after a bounded wait for the echo it confirms its last messages with, a `warn` logged.
//! - JetStream is not used.
//!
//! # TLS
//!
//! `tls://` requires TLS. On `nats://` async-nats upgrades the connection when the server's `INFO`
//! requires TLS. Either trusts the platform's root certificates: the process reads them once while
//! any link holds them, off the runtime's workers, and writes them to one PEM file in the OS temp
//! directory, removed once the last link and connection holding it have dropped it. A process
//! killed before then leaves that one file, uniquely named and holding public data.
//!
//! A server's `listen` waits for that load on either scheme, and a `tls://` client's connect waits for
//! it too, each for at most [`Nats::roots_timeout`], 30 s unset. A `nats://` client does not wait.
//! A `tls://` link whose load fails or outlasts the bound is refused; a `nats://` link connects
//! without the file. async-nats reconnects a connection with the options it was made with, so a
//! connection made without the file has none at its reconnects either, and if its server upgrades
//! it, async-nats reads the platform's store on the thread polling it.
//!
//! A process linking more than one rustls crypto provider must install one with
//! `CryptoProvider::install_default` before the app starts, or every `tls://` link is refused.
//!
//! # Shutdown
//!
//! The drain unsubscribes through NATS's drain protocol. A server's `close` answers every call it
//! still holds `Unavailable` with the shutdown phrase in its first poll, and drops a reply sent
//! after it. A request arriving once `close` has answered the calls it held is refused
//! `Unavailable` rather than held.
//!
//! A reply finding async-nats's command channel full waits for room, so a long streamed reply is
//! paced by the connection, and one still waiting when `close` runs is dropped. An answer of
//! `close`'s own that finds the channel full waits for room too, and reaches the caller only if
//! the `close` is not cut first.
//!
//! After `close`, completed or cut, a task holds the server's connection for up to two seconds on
//! the app's clock until what was queued before then is written: async-nats discards what it has
//! not written once its last handle drops. Against a NATS server that stopped reading, the
//! connection outlives that task until the server reads again, the connection is reported lost,
//! or the process exits.
//!
//! # Wire format
//!
//! A request is the payload published on the pattern's subject with a reply subject, an event the
//! same without one, so `nats req invoices.create '{..}'` reaches a handler. Each reply message
//! carries one envelope frame, `res`, `err`, `item` or `end`. A streamed request opens with an
//! empty body and the header `ulo-t: open`; the server answers it on the reply subject with
//! `ulo-t: opened` before the caller sends anything more, and the request's items, its end and
//! every `cancel` travel on `ulo.rpc.control`, which every server instance subscribes to, with the
//! call's reply subject as their reply subject.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod link;

pub use link::{Nats, NatsAuth};
pub use ulo_rpc::ConnectTimedOut;
