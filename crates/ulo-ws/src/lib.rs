//! The WebSocket transport for ulo: gateways, their connection hooks and sessions, the message
//! envelope, and rooms and broadcast across processes.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-ws = "=0.1.0-alpha.6"
//! # The HTTP server whose port the gateways share; `ulo-ws-hyper` serves a `port = own` gateway.
//! ulo-http-hyper = "=0.1.0-alpha.6"
//! # The runtime the example below runs on.
//! ulo-runtime-tokio = "=0.1.0-alpha.6"
//! serde = { version = "1", features = ["derive"] }
//! ```
//!
//! A gateway is a controller whose `#[handlers]` impl carries
//! [`#[gateway(..)]`](macro@gateway) and whose methods carry
//! [`#[message("event")]`](macro@message). Import [`WsModule::for_root()`] once: it serves the
//! gateways on the HTTP server's port and binds [`Rooms`].
//!
//! ```no_run
//! use serde::{Deserialize, Serialize};
//! use ulo::{Dep, controller, handlers, module};
//! use ulo_ws::{BroadcastError, Payload, Rooms, WsCx, WsModule};
//!
//! #[derive(Deserialize)]
//! struct Say {
//!     room: String,
//!     text: String,
//! }
//!
//! #[derive(Serialize)]
//! struct Said {
//!     text: String,
//! }
//!
//! #[controller]
//! pub struct ChatGateway {
//!     rooms: Dep<Rooms>,
//! }
//!
//! #[handlers]
//! #[ulo_ws::gateway(path = "/chat")]
//! impl ChatGateway {
//!     /// `{"event":"join","id":1,"data":"lobby"}` answers `{"id":1,"complete":true}`.
//!     #[ulo_ws::message("join")]
//!     async fn join(&self, room: Payload<String>, cx: WsCx) {
//!         cx.conn().join(room.0).await;
//!     }
//!
//!     /// Sends `{"event":"said","data":{"text":..}}` to every connection in the room.
//!     #[ulo_ws::message("say")]
//!     async fn say(&self, msg: Payload<Say>) -> Result<(), BroadcastError> {
//!         let Say { room, text } = msg.0;
//!         self.rooms.to_room(room).emit("said", &Said { text }).await
//!     }
//! }
//!
//! #[module(imports = [WsModule::for_root()], controllers = [ChatGateway])]
//! pub struct AppModule;
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     ulo_runtime_tokio::run(AppModule, ulo_http_hyper::Server::new("127.0.0.1:3000"))?;
//!     Ok(())
//! }
//! ```
//!
//! # How the pieces fit
//!
//! - Two transports. [`Ws`] runs one execution per message a `#[message]` handler answers.
//!   [`WsConnect`] runs one execution per connection, the connection phase: the gateway's
//!   connect guards, then [`OnConnect`]. Guards, interceptors and error handlers registered for
//!   the whole application attach to either. On a gateway's impl they reach its message handlers
//!   alone, and `connect_guards(..)` on the gateway attribute is the spelling for the connection
//!   phase.
//! - What a message sees: [`WsCx`], [`Payload<T>`], [`Session<T>`], and the execution inputs
//!   [`ConnectionInfo`] and [`UpgradeHead`]. What a handler may return: `()`, any `Serialize`
//!   value, a [`Frame`], a [`Reply`], or a stream of `Result<T, E>` with `E: Into<CallError>`,
//!   each optionally inside a `Result` whose error is an `Into<CallError>` or an
//!   `Into<BoxError>`. [The
//!   envelope](#the-envelope) gives the wire form.
//! - The connection's life: the hooks [`OnConnect`], [`OnDisconnect`] and [`AfterInit`], the
//!   handle [`Connection`], the refusal [`ConnectRefused`] and its [`CloseCode`].
//! - Addressing connections from anywhere: [`Rooms`] through `Dep<Rooms>`, carried between
//!   processes by a [`BroadcastAdapter`], [`InMemory`] unless [`WsModule::broadcast`] names
//!   another, such as `ulo_ws_redis::Redis`.
//! - A protocol that does not fit the envelope, graphql-transport-ws for one: implement
//!   [`Gateway`] by hand and read every data message raw.
//! - Where a gateway is served: on the HTTP server's port through the upgrade hand-off
//!   [`WsModule`] registers (the default), or with `port = own` on a standalone server,
//!   `ulo_ws_hyper::Server`. Both run the same [`GatewayTable`]; a server of your own calls
//!   [`GatewayTable::handshake`] and [`Switch::serve`].
//!
//! # The envelope
//!
//! ```text
//! → {"event":"chat.send","id":7,"data":{...}}
//! ← {"id":7,"data":{...}}                                  single answer
//! ← {"id":7,"data":{...}} ... {"id":7,"complete":true}     streamed answer
//! ← {"id":7,"complete":true}                               a handler answering nothing
//! ← {"id":7,"error":{"kind":"forbidden","message":"...","details":[...]}}
//! → {"event":"cancel","id":7}                              cancels message 7
//! ← {"event":"said","data":{...}}                          a broadcast
//! ```
//!
//! A message without an `id` is fire-and-forget: a single answer or no answer writes nothing, and
//! a failure writes the `error` envelope without an `id`. A streamed answer is told apart only by
//! its `id`, so a message without one to a handler whose return type is a stream is refused
//! `bad_request`, written without an `id`, before the handler runs; a stream from a handler that
//! declares none, one returning `Reply`, is dropped unwritten and refused the same way once the
//! handler has run. `cancel` is reserved; `id` and `data` cannot be the event field. The event
//! field's name is `event` unless the gateway's `event` setting names another.
//! Under `codec = msgpack` the same keys travel as a MessagePack map in a binary frame. An event
//! no handler answers is `unimplemented`, and a message the envelope cannot read `bad_request`.
//!
//! # Runtime
//!
//! The crate depends on no async runtime and owns no socket. Every task it starts runs on the
//! app's runtime, and every clock it reads is the app's `Timer`.
//!
//! # Features
//!
//! - `conformance-probe`: test support for the conformance suites, not an application feature.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod broadcast;
mod close;
mod codec;
mod connection;
mod envelope;
mod gateway;
mod handler;
mod handoff;
mod module;
mod origin;
mod rooms;
mod session;
mod table;
mod trace;
mod transport;

/// The limit types [`WsModule`]'s, [`GatewayDefaults`]' and [`GatewaySettings`]' builders take:
/// [`Count`](config::Count) for a count and [`Bound`](config::Bound) for a duration. Each is the
/// defining crate's type, re-exported so configuring WebSocket needs no other import.
pub mod config {
    #[doc(no_inline)]
    pub use ulo::Bound;
    #[doc(no_inline)]
    pub use ulo_transport::Count;
}

/// The link a [`Detail::Help`] carries, re-exported so an error's details can be built without
/// another import.
pub mod details {
    #[doc(no_inline)]
    pub use ulo_transport::Link;
}

/// `serde_json`'s types this crate's API names: the JSON a [`Detail::Json`] carries and the error
/// [`Frame::json`] fails with. Each is `serde_json`'s own type, re-exported so code naming one needs
/// no `serde_json` dependency of its own.
pub mod json {
    #[doc(no_inline)]
    pub use serde_json::{Error, Value};
}

#[doc(hidden)]
pub mod __private;

#[doc(hidden)]
pub use ulo_transport::__derive;

pub use broadcast::{Audience, BroadcastAdapter, InMemory, NodeId, Target, wire};
pub use close::{CloseCode, CloseCodeError, WithCloseCode};
pub use codec::Codec;
pub use connection::{ConnId, Connection, Handshake, Refusal, Switch};
pub use envelope::{Frame, MessageId, Payload};
pub use gateway::{
    AfterInit, ConnectRefused, DisconnectReason, Gateway, GatewayConfig, GatewayRef, GatewaySettings,
    OnConnect, OnDisconnect, Overflow, Port, Refuse, call_error,
};
pub use handler::{GatewayHooks, WsHandler};
pub use module::WsModule;
pub use origin::Origins;
pub use rooms::{Broadcast, BroadcastError, Rooms, RoomsIn};
pub use session::{Session, SessionFactory, SessionHandle};
#[doc(hidden)]
#[cfg(feature = "conformance-probe")]
pub use table::{AnswerHold, MessagesRead};
pub use table::{GatewayDefaults, GatewayTable};
pub use transport::{ConnectCx, ConnectReply, ConnectionInfo, NoHandler, Reply, UpgradeHead, Ws, WsConnect, WsCx};
pub use bytes::Bytes;
/// The `http` crate, whose types [`UpgradeHead`], [`Refusal`] and [`Switch`] name.
pub use http;
pub use ulo_transport::{
    CallError, Classify, Detail, Details, ErrorBounds, ErrorKind, ExtractError, FieldViolation, FromCall, IntoReply, IntoReplyError, ParamNotes, Valid, Validate,
};
pub use ulo_ws_macros::{gateway, message};
