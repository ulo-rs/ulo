//! The Kafka link for `ulo-rpc`: [`Kafka`] carries an application's RPC calls over a Kafka
//! cluster, each pattern a topic, each reply a record on a reply topic of the caller's. Hand it to
//! [`ulo_rpc::Server::new`] to serve the app's handlers, or to
//! [`ulo_rpc::RpcClientModule::for_root`] or [`ulo_rpc::RpcClient::new`] to call them.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-rpc = "=0.1.0-alpha.6"
//! ulo-rpc-kafka = "=0.1.0-alpha.6"
//! ```
//!
//! rdkafka compiles librdkafka from source, which needs a C toolchain. Cargo features:
//!
//! - `tls`: `ssl://` broker entries, which select `security.protocol=SSL`, and the SCRAM mechanisms
//!   of [`Kafka::sasl`], both through librdkafka built with OpenSSL, whose headers and libraries
//!   the build then needs. Without it an `ssl://` entry and a SCRAM mechanism are refused, naming
//!   the feature.
//! - `integration` and `conformance-probe` build the crate's own test suite.
//!
//! The crate is tokio-bound: the link spawns its tasks through `ulo-runtime-tokio`, so it needs a
//! tokio runtime: the one current where it is built, or else the one current where
//! `RpcClient::new` takes it or the app's `connect` or `listen` first reaches it, or one given with
//! [`Kafka::with_handle`]. librdkafka's own connections run on threads of its own.
//!
//! ```
//! use ulo::module;
//! use ulo_rpc::{RpcClientModule, Server};
//! use ulo_rpc_kafka::Kafka;
//!
//! // Serving: every handler the app mounts, each pattern a topic the server creates at `listen`.
//! # fn serve(app: ulo::App<ulo::Connected>) {
//! app.bind(Server::new(Kafka::brokers("kafka-1:9092,kafka-2:9092")));
//! # }
//!
//! // Calling: an `RpcClient` over the same cluster, injected where this module is imported.
//! #[module(imports = [RpcClientModule::for_root(Kafka::brokers("kafka-1:9092,kafka-2:9092"))])]
//! pub struct BillingClientModule;
//! ```
//!
//! # Delivery
//!
//! - A request's offset is stored once its handler completes and committed by librdkafka's next
//!   auto-commit, every five seconds, so a server that dies between the two leaves the request to
//!   be read again by the next owner of its partition. A request is not acknowledged to Kafka in
//!   any other way.
//! - Ordered per partition. A client keys its requests and events by an id of its connection, so
//!   one client's records on one topic share a partition.
//! - A request, and an event left at its default, reaches one instance: the server reads its
//!   patterns' topics as a member of a consumer group, the application's root module's full type
//!   path unless [`Kafka::group`] names one. An event whose handler is declared `every_instance` is
//!   read by a consumer of each instance's own, assigned every partition of its topic from the end
//!   `listen` read and committing nothing, so the broker records no group for it. A partition added
//!   to such a topic after `listen` is not read; the server logs a `warn` naming the topic once it
//!   sees the count change, checked every five minutes.
//! - A record is at most 1,000,000 bytes, the producer's `message.max.bytes`. The client refuses
//!   a larger one before producing it, and a broker configured lower refuses it the same way, as
//!   `BadRequest` with `reason: "payload_too_large"`.
//! - At [`Server::max_inflight`](ulo_rpc::Server::max_inflight), 1,024 unset, the server pauses its
//!   partitions until a request settles, so the requests over the bound wait in their topics rather
//!   than being refused.
//! - A request produced while no instance consumes its topic, or while a rebalance moves its
//!   partition, waits for the next owner. A reply produced while the client's
//!   brokers are out of its reach is read once librdkafka reconnects, if its call still waits. A
//!   client closed or restarted starts at its reply topic's end and does not read what was produced
//!   before.
//!
//! # When nothing handles a pattern
//!
//! - A server creates its handlers' topics at `listen`, so a topic outlives the server, and a request
//!   to a stopped server's pattern waits there; its caller sees its own `Timeout`.
//! - A request to a pattern no server ever created is a request to a topic that does not exist.
//!   A broker with `auto.create.topics.enable`, Kafka's default, creates the topic, and the caller
//!   sees its own `Timeout`. On a broker that does not create topics, librdkafka holds the record
//!   for up to its `topic.metadata.propagation.max.ms`, 30 s, then fails it as an unknown topic,
//!   which the client answers `Unavailable` with `reason: "no_destination"`. The producer's
//!   `message.timeout.ms` is 45 s, past that, so the unknown topic is what fails the record. A
//!   call whose timeout, five seconds unset, ends first sees its own `Timeout`. Once the topic is
//!   known not to exist, the client's next request to it fails without that wait.
//! - A pattern is a topic's name, so one Kafka names no topic, over 249 bytes or holding a
//!   character other than an ASCII letter, a digit, `.`, `_` or `-`, or `.` or `..` alone, is
//!   refused: by a server in `prepare`, as `StartupError::Configure` naming every such pattern,
//!   and by a client before the frame is produced, as `BadRequest` with `reason: "name_too_long"`
//!   or `"name_invalid"`. Two patterns alike once `.` and `_` are read as one character are refused
//!   at `prepare` too, as Kafka refuses the second topic.
//!
//! # Reconnects
//!
//! librdkafka reconnects to the brokers on its own, and neither side's consumers end when a
//! broker is lost: a failed read is logged at `warn` and retried every half second. A call waiting
//! meanwhile is answered when its reply is read, or ends at its own timeout.
//!
//! A server's `listen` returns once its group consumer is subscribed and the consumers of its own,
//! the control topic's and the every-instance events', are assigned, so a record produced to
//! either after `listen` returns is read. It fails with [`ConnectTimedOut`] when it has not returned
//! within [`Kafka::connect_within`], 30 s unset, timed on the app's `Timer`. A client's connect,
//! which creates its reply topic, is bounded by the call's own timeout rather than by
//! `connect_within`.
//!
//! # What the cluster needs
//!
//! - Topic creation: a server creates each handler's topic and `ulo.rpc.control` (one partition)
//!   at `listen`, and a client its reply topic at its connect, with [`Kafka::topic_partitions`] and
//!   [`Kafka::replication_factor`], 1 and 1 unset. A topic that already exists keeps its own
//!   settings.
//! - Consumer groups: the server's group; `<group>.control.<id>` and `<group>.every.<id>` per
//!   instance, which commit nothing; and the client's reply consumer, which belongs to no group:
//!   it reads the reply topic's partitions by assignment and commits nothing.
//! - A broker `message.max.bytes` of at least 1,000,000 for every frame size the link allows.
//! - A reply topic per client connection, `ulo.rpc.reply.<id>`, unless [`Kafka::reply_topic`]
//!   names one. The link never deletes a topic, so each connection of a client left at the default
//!   leaves its topic on the cluster.
//!
//! A broker entry is `[scheme://]host:port` ([`Kafka::brokers`]) and carries no credentials;
//! [`Kafka::sasl`] logs in with `PLAIN`, `SCRAM-SHA-256` or `SCRAM-SHA-512` ([`SaslMechanism`])
//! on every client the link creates, `security.protocol` being `sasl_ssl` over `ssl://` brokers and
//! `sasl_plaintext` over the rest. Under `sasl_plaintext` the password of `PLAIN` crosses the
//! network in clear. A broker that rejects the login fails a server's `listen` and a client's
//! connect with [`LoginRejected`], which holds neither the user nor the password nor librdkafka's
//! text for the refusal; the call waiting on that connect ends at its own timeout if that comes
//! first. A broker whose listener takes no SASL fails both with [`LoginRejected`] too, since
//! librdkafka reports the handshake that listener refuses as a rejected login.
//!
//! ## A group's first commit
//!
//! A server commits its group's offsets at the topics' end at `listen` where the group has none, so a
//! request produced while no instance consumes waits for the next owner rather than being skipped.
//! Kafka accepts that commit only while the group has no member, so it anchors a topic only when
//! the group's first instance listens. A handler added in a deployment that rolls out while the group
//! runs gets a topic with no committed offset: each assignment of its partitions starts at their
//! end until a handler there settles a record and the next auto-commit records it. A request
//! produced to that topic before its first assignment, or while a rebalance moves its partition, is
//! skipped and its caller sees its own `Timeout`. Stopping every instance before starting the new
//! version anchors it.
//!
//! # Shutdown
//!
//! The drain pauses the server's partitions and commits the offsets stored; `close` commits again,
//! synchronously, on a thread of its own.
//!
//! A librdkafka consumer's drop closes it, leaving the group it joined if it joined one, and polls
//! until the close is confirmed, so the link drops each consumer on a thread of its own rather than
//! on a runtime worker, a client's reply consumer included when its client is dropped unclosed.
//! `listen`'s blocking calls, the metadata and offset reads and the starting commit, run on threads
//! of their own the same way, and the wait between retries of an unready coordinator runs on the
//! app's `Timer`. The client's `close` waits for its reply consumer's drop, about a tenth of a
//! second with the broker up, and then for its producer's, which closes the client's last
//! connection. The server's group and control consumers are dropped when the last reference to them
//! goes, and `close` does not wait for them: with the broker up the drop ends as quickly, and once
//! the broker is gone it blocks without bound. That holds the thread and librdkafka's own threads,
//! never the tokio runtime, whose shutdown does not wait for them, nor the process's exit.
//!
//! # Wire format
//!
//! A request is the payload produced to the pattern's topic with the headers `ulo-reply-to` and
//! `ulo-correlation-id`, an event the same without them. Each record on the reply topic carries one
//! envelope frame, `res`, `err`, `item` or `end`, and the correlation id. A streamed request opens
//! with an empty body and the header `ulo-t: open`; the server answers it with `ulo-t: opened`
//! before the caller sends anything more, and the request's items, its end and every `cancel`
//! travel on the topic `ulo.rpc.control`, which every server instance reads in full, carrying the
//! call's correlation id. The three header names are the link's own and are not passed to a
//! handler as call headers.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod link;

pub use link::{Kafka, LoginRejected, SaslMechanism};
pub use ulo_rpc::ConnectTimedOut;
