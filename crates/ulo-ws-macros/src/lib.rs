//! The WebSocket gateway attributes, `#[gateway(..)]` and `#[message("event")]`.
//!
//! Depend on `ulo-ws` rather than on this crate: it re-exports both as `ulo_ws::gateway` and
//! `ulo_ws::message`, and the expansion names `::ulo_ws` and `::ulo` paths, so both crates must be
//! dependencies of the crate writing the attributes. The handler and envelope types the
//! expansion uses, and runnable examples, are documented on `ulo-ws`.
//!
//! ```ignore
//! # // reason: a proc-macro crate cannot depend on the crates its expansion names; the
//! # // compiled form of this example is the `ulo_ws` crate root's
//! use ulo::{controller, handlers};
//! use ulo_ws::Payload;
//!
//! #[controller]
//! pub struct ChatGateway;
//!
//! #[handlers]
//! #[ulo_ws::gateway(path = "/chat", namespace = "lobby", subprotocols = ["chat.v1"],
//!                   session = ChatSession, connect_guards(TokenGuard))]
//! impl ChatGateway {
//!     #[ulo_ws::message("chat.send")]
//!     async fn send(&self, msg: Payload<ChatMessage>) -> Result<Ack, ChatError> {
//!         // ..
//!     }
//! }
//! ```

#![warn(missing_docs)]

mod gateway;
mod message;

use proc_macro::TokenStream;

/// Declares a gateway: the `#[handlers]` impl it sits on serves WebSocket connections at `path`.
///
/// Written on the inherent `#[handlers]` impl of a `#[controller]` type, beside `#[handlers]`,
/// and holding at least one `#[message("event")]` method. The impl passes through unchanged; the
/// attribute adds `impl ulo_ws::GatewayConfig` for the type, whose `settings()` is
/// `GatewaySettings::at(path)` followed by one builder call per argument written. That impl's
/// `mount_gateway` mounts the type's `OnConnect`, `OnDisconnect` and `AfterInit` impls where the
/// type has them, so a hook is written as a plain trait impl with no further attribute.
///
/// # Arguments
///
/// Every argument but `path` is optional, and an argument left out takes the setting's default,
/// documented on the `ulo_ws::GatewaySettings` field of the same name.
///
/// | Argument | Written as | Unset |
/// |---|---|---|
/// | `path` | a string literal starting with `/` | required |
/// | `namespace` | a string literal | none |
/// | `event` | a string literal: the envelope's event field | `"event"` |
/// | `codec` | `json` or `msgpack` | `json` |
/// | `subprotocols` | `["a.v1", "b.v1"]`, in preference order | none echoed |
/// | `refuse` | `close` (after the 101) or `handshake` (an HTTP status before it) | `close` |
/// | `overflow` | `close` or `drop_oldest` | `close` |
/// | `port` | `http` (the HTTP server's port) or `own` (a standalone server) | `http` |
/// | `max_message` | a `u64` expression, in bytes | the server's |
/// | `max_connections`, `max_inflight`, `max_outbound` | an integer literal, read as `Count::Max(n)`, or a `Count` expression | the server's |
/// | `ping_interval`, `pong_timeout` | a `Bound` expression | the server's |
/// | `session` | a type implementing `Default + Send + Sync` | no session |
/// | `session_with` | a closure whose parameters are typed container reads | no session |
/// | `connect_guards(..)` | the connection's guards | none |
///
/// `session = T` builds `T::default()` for each connection, and `session_with` calls the
/// closure, `session_with = |head: Dep<UpgradeHead>| Seen::from(head.headers())`, its body run as
/// `async move`; both run before the connect guards and are read by a
/// handler through `Session<T>`. `connect_guards(..)` lists `Guard<WsConnect>` entries, run in
/// order once per connection before `OnConnect`, each spelled as `#[guards]` spells one: a type
/// (`TokenGuard`), a value (`value = TokenGuard::new()`), or a closure (`with = |..| ..`, or
/// `with(singleton | execution | transient) = |..| ..` to declare its scope).
///
/// # Compile errors
///
/// - `path` missing, or not starting with `/`.
/// - An argument written twice, or both `session` and `session_with`.
/// - An unknown argument, or a word argument given a word outside its column above.
/// - A `connect_guards(..)` entry carrying a transport key: every entry is a connect guard.
/// - The attribute on a trait impl, or on an impl with no `#[message]` method. A gateway that
///   reads every message raw implements `ulo_ws::Gateway` by hand instead.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates its expansion names
/// #[handlers]
/// #[ulo_ws::gateway(path = "/feed", codec = msgpack, refuse = handshake, port = own,
///                   max_connections = 10_000, ping_interval = Bound::After(Duration::from_secs(15)),
///                   connect_guards(RateLimit, value = ApiKeyGuard::new(KEYS)))]
/// impl Feed {
///     #[ulo_ws::message("subscribe")]
///     fn subscribe(&self, topic: Payload<String>, cx: WsCx) { /* .. */ }
/// }
/// ```
#[proc_macro_attribute]
pub fn gateway(attr: TokenStream, item: TokenStream) -> TokenStream {
    gateway::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Declares a message handler: the method runs once per message whose event field is `event`.
///
/// Written on a method of a `#[handlers]` impl whose type is a gateway, one carrying
/// `#[gateway(..)]` or implementing `ulo_ws::GatewayConfig` by hand with a `mount_gateway` that
/// mounts through `ulo_ws::GatewayHooks`. The attribute's one argument is the event, a non-empty
/// string literal. Each message runs in its own execution. A gateway implementing
/// `ulo_ws::Gateway` by hand reads every message raw, and a `#[message]` handler on it is refused
/// when the server prepares.
///
/// The method may be `async` or not, and takes `&self` and any parameters `#[handlers]` accepts
/// on the WebSocket transport: `Payload<T>` (the envelope's `data`, deserialized by the gateway's
/// codec), `WsCx` (the message's context, holding its connection), and container reads such as
/// `Dep<T>`, `Session<T>` and `Ext<T>`. Its return value is the message's answer, written back
/// under the message's `id`:
///
/// - `()` answers `{"id","complete":true}`;
/// - a `T: Serialize` value is encoded by the gateway's codec as the answer's `data`;
/// - a `Frame` is the answer's `data` already encoded, text on a JSON gateway and binary on a
///   MessagePack one, and a `Reply` is answered as its variant states;
/// - a stream of `Result<T: Serialize, E: Into<ulo_ws::CallError>>` writes each `Ok` item as
///   `{"id","data"}` and ends with `{"id","complete":true}`, and an `Err` item ends the stream
///   with the `error` envelope;
/// - `Result<V, E>` with `V` one of the above answers `V`, or `E` as the `error` envelope, where
///   `E` converts into `ulo_ws::CallError` or into a boxed error. A boxed error is answered by
///   the kind of the `CallError` or framework error it holds, and as `Internal` otherwise.
///
/// An `E` that converts into neither does not compile, even when it implements `Serialize`: the
/// error names the `Err` type as not an error. A `Result` whose `E` is data would otherwise be
/// encoded whole and an `Err` answered as success.
///
/// A message sent without an `id` is answered only by a failure, written as the `error` envelope
/// without an `id`; a single answer or `()` writes nothing. A handler returning a stream, bare or
/// in a `Result`, declares a streamed answer, which has no frames to carry without an `id`: such a
/// message is refused `bad_request` before the handler runs. A `Reply` declares nothing, so a
/// `Reply::Many` it answers to a message without an `id` is dropped unwritten and the message
/// refused `bad_request` the same way.
///
/// # Compile errors
///
/// - No argument, an empty event, or the event `cancel`, which the envelope reserves for a
///   client cancelling a message.
/// - The method outside a `#[handlers]` impl.
/// - A return type that is none of the above.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates its expansion names
/// #[ulo_ws::message("chat.send")]
/// async fn send(&self, msg: Payload<ChatMessage>, cx: WsCx) -> Result<Ack, ChatError> {
///     cx.conn().join("chat").await;
///     self.history.append(msg.into_inner()).await
/// }
/// ```
#[proc_macro_attribute]
pub fn message(attr: TokenStream, item: TokenStream) -> TokenStream {
    message::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}
