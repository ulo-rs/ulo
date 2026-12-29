//! The MQTT v5 link for `ulo-rpc`: [`Mqtt`] carries an application's RPC calls over an MQTT 5
//! broker, each pattern a topic, each reply routed through the Response Topic and Correlation Data
//! properties. Hand it to [`ulo_rpc::Server::new`] to serve the app's handlers, or to
//! [`ulo_rpc::RpcClientModule::for_root`] or [`ulo_rpc::RpcClient::new`] to call them.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-rpc = "=0.1.0-alpha.6"
//! ulo-rpc-mqtt = "=0.1.0-alpha.6"
//! ```
//!
//! The crate has no cargo feature for applications: `integration` and `conformance-probe` build its
//! own test suite. TLS is always compiled in. The crate is tokio-bound: the link spawns its
//! connections and tasks through `ulo-runtime-tokio`, so it needs a tokio runtime: the one current
//! where it is built, or else the one current where `RpcClient::new` takes it or the app's
//! `connect` or `listen` first reaches it, or one given with [`Mqtt::with_handle`].
//!
//! ```
//! use ulo::module;
//! use ulo_rpc::{RpcClientModule, Server};
//! use ulo_rpc_mqtt::Mqtt;
//!
//! // Serving: every handler the app mounts, each pattern subscribed as a topic.
//! # fn serve(app: ulo::App<ulo::Connected>) {
//! app.bind(Server::new(Mqtt::url("mqtt://broker:1883")));
//! # }
//!
//! // Calling: an `RpcClient` over the same broker, injected where this module is imported.
//! #[module(imports = [RpcClientModule::for_root(Mqtt::url("mqtt://broker:1883"))])]
//! pub struct BillingClientModule;
//! ```
//!
//! # Delivery
//!
//! - Every publish and subscription uses one QoS, [`QoS::AtLeastOnce`] unset ([`Mqtt::qos`]).
//!   rumqttc acknowledges a publish as its event loop reads it, before the handler runs, so a
//!   server process that dies while handling a request leaves its caller to its own `Timeout`.
//! - Ordered per topic and QoS.
//! - A packet is at most the broker's Maximum Packet Size, read from its CONNACK. The client
//!   refuses a larger request, event or streamed item before publishing it, as `BadRequest` with
//!   `reason: "payload_too_large"`.
//! - A request, and an event left at its default, reaches one instance: a server subscribes each
//!   pattern through the shared subscription `$share/<group>/<pattern>`, the group the
//!   application's root module's full type path unless [`Mqtt::group`] names one. An event whose
//!   handler is declared `every_instance` is subscribed through the plain topic filter and reaches
//!   every instance.
//! - Over [`Server::max_inflight`](ulo_rpc::Server::max_inflight), 1,024 unset, a server answers a
//!   request `Unavailable` with a `RetryAfter` detail rather than leave it at the broker. MQTT 5
//!   only recommends that a broker pass an unacknowledged shared-subscription message to another
//!   member when its holder's session ends, and Mosquitto 2.0.18 does not, so work held at the
//!   broker would leave with the instance. The link has no setting to hold it there.
//! - A request published while no instance subscribes its pattern reaches no one. A reply
//!   published while the client's connection is down is lost with its clean session.
//!
//! # When nothing handles a pattern
//!
//! - At QoS 1 and 2, a broker may answer a request on a topic nothing subscribes with PUBACK or
//!   PUBREC reason 0x10, No Matching Subscribers, which the client reports as `Unavailable` with
//!   `reason: "no_destination"`. MQTT 5 does not require a broker to send that code, and one
//!   answering success instead leaves the caller to its own `Timeout`. Mosquitto 2.0.18 sends it at
//!   QoS 1 and answers success at QoS 2.
//! - At QoS 0 nothing is acknowledged, and the caller sees its own `Timeout`.
//! - An event on such a topic is dropped at any QoS, and the emit succeeds.
//! - A server routes by the exact topic. A handler pattern holding an MQTT wildcard, `+` or `#`,
//!   subscribes to every topic it matches, and a request on any topic other than the pattern as
//!   written is answered `Unavailable` with `reason: "pattern_unhandled"` unless a global error
//!   handler claims it. A client call, event or stream on a pattern holding `+` or `#` is refused
//!   before it is published, as `NameInvalid`, which `RpcClient` answers `BadRequest` with
//!   `reason: "name_invalid"`.
//!
//! # Reconnects
//!
//! Every connection starts a clean session, so the broker keeps nothing across a lost one.
//!
//! - A server's connection reconnects with no limit on attempts, half a second after each
//!   failure, and at each CONNACK subscribes again to the control topic, and to its patterns
//!   unless it is draining. A request published meanwhile reached another member of its group, or
//!   no one.
//! - A client fails every call waiting on the lost connection `Unavailable`. The next call opens a
//!   new connection, under a new client id.
//! - The first connection is not retried: a server's `listen` fails when the broker refuses or
//!   cannot be reached, and a client's call fails `Unavailable`. A connection that is accepted and
//!   never answered is bounded by [`Mqtt::connect_within`], 30 s unset, and fails with
//!   [`ConnectTimedOut`].
//!
//! # What the broker needs
//!
//! - MQTT 5.
//! - Shared subscriptions, for a server with any pattern reaching one instance. A CONNACK
//!   announcing Shared Subscription Available as 0 fails such a server's `listen` before it
//!   subscribes; one whose patterns are all events declared `every_instance` listens. The refusal
//!   has run against a scripted broker alone: Mosquitto 2.0.18 supports shared subscriptions.
//! - A server's connection subscribes to `$share/<group>/<pattern>` or `<pattern>` per handler
//!   and to `ulo/rpc/control`, and publishes to the callers' reply topics. A client's connection
//!   publishes to the patterns' topics and `ulo/rpc/control`, and subscribes to
//!   `ulo/rpc/reply/<client-id>`. Each connection's client id is `ulo-` and 16 hexadecimal
//!   characters. The link does not report a publish the broker refuses to authorize: the caller of
//!   a request sees its own `Timeout`, and an emit succeeds. Mosquitto 2.0.18 grants a subscription
//!   its access list denies the messages of, so a server denied a pattern's topic still listens and
//!   receives nothing on it.
//! - Credentials, where the broker asks for them, written in the url as
//!   `mqtt://user:password@host` and percent-decoded, so a password holding `/`, `?`, `#`, `:` or
//!   `@` is written `%2F`, `%3F`, `%23`, `%3A` or `%40` ([`Mqtt::url`]).
//!
//! The link announces a Receive Maximum of 65,535, MQTT 5's largest, so the broker holds back no
//! publish for its flow control until that many are unacknowledged; Mosquitto otherwise applies its
//! own `max_inflight_messages`, 20 unset.
//!
//! # TLS
//!
//! `mqtts://` selects TLS and trusts the platform's root certificates, read once per link on its
//! runtime's blocking pool, a server's in `prepare` and a client's at its first connect, and kept
//! for every connection after. A store that cannot be read or holds no root is a misconfiguration
//! no retry mends: it fails a server's `listen`, and each client call `Internal` with
//! `reason: "misconfigured_link"`. The crypto provider is the one the process installed, or
//! `aws-lc-rs` where none is.
//!
//! # Shutdown
//!
//! The drain unsubscribes and returns once the broker has acknowledged each UNSUBSCRIBE, after
//! every request it routed to the instance before. A request can still be lost at shutdown only
//! when more requests are outstanding to the instance than the broker's flow control allows, the
//! announced 65,535 or a smaller cap the broker applies itself: MQTT 5 §3.10.4 lets the broker
//! deliver a publish it held back after the UNSUBACK, and one read after `close` has queued the
//! DISCONNECT gets no answer, its caller seeing its own `Timeout`. Publishes the broker queued for
//! the instance behind a full window are dropped with its session as it ends.
//!
//! A server's `close` answers every call it still holds `Unavailable` with the shutdown phrase,
//! ahead of its DISCONNECT and in its first poll, and drops a reply sent after it: MQTT allows no
//! packet after the DISCONNECT. A reply finding rumqttc's request channel full waits for room, so
//! a long streamed reply is paced by the broker, and one still waiting when `close` runs is
//! dropped. An answer of `close`'s own that finds the channel full waits for room too, and reaches
//! the caller only if the `close` is not cut first.
//!
//! On either side the connection is kept for up to two seconds after `close`, completed or cut,
//! reading until the broker closes it: dropped with the broker's packets unread, the socket resets
//! the connection, and Mosquitto discards what it received and had not yet read. The two seconds
//! run on the app's `Timer`, and for a client built outside an app on the runtime it was given.
//!
//! # Wire format
//!
//! A request is the payload published on the pattern's topic with a Response Topic and
//! Correlation Data, an event the same without them. Call headers travel as user properties. Each
//! reply message carries one envelope frame, `res`, `err`, `item` or `end`. A streamed request
//! opens with an empty body and the user property `ulo-t: open`; the server answers it on the
//! Response Topic with `ulo-t: opened` before the caller sends anything more, and the request's
//! items, its end and every `cancel` travel on `ulo/rpc/control`, which every server instance
//! subscribes to outside the shared subscription, carrying the call's Correlation Data.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod link;

pub use link::{Mqtt, QoS};
pub use ulo_rpc::ConnectTimedOut;
