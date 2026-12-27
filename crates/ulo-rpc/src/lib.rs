//! The RPC transport for ulo: request-reply calls and fire-and-forget events between services,
//! carried over TCP, UDP or a message broker by a link crate, with the server, the client, and the
//! link SPI those crates implement.
//!
//! A controller declares its handlers with [`#[message("pattern")]`](message) and
//! [`#[event("pattern")]`](event); the app binds a [`Server`] over one link; another service calls
//! it through an [`RpcClient`], which [`RpcClientModule`] binds in an app. The link decides only
//! how frames travel: the same controller serves over every link that carries its call shapes.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-rpc = "=0.1.0-alpha.5"
//! ulo-rpc-tcp = "=0.1.0-alpha.5"        # or ulo-rpc-udp, -nats, -redis, -rabbitmq, -mqtt, -kafka
//! ulo-runtime-tokio = "=0.1.0-alpha.5"
//! serde = { version = "1", features = ["derive"] }
//! tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
//! ```
//!
//! ```no_run
//! use std::fmt;
//!
//! use ulo::{App, controller, handlers, module};
//! use ulo_rpc::{Classify, Payload};
//!
//! #[derive(serde::Deserialize)]
//! struct Divide {
//!     dividend: i64,
//!     divisor: i64,
//! }
//!
//! #[derive(Debug, Classify)]
//! enum CalcError {
//!     #[classify(unprocessable)]
//!     DivideByZero,
//! }
//!
//! impl fmt::Display for CalcError {
//!     fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
//!         f.write_str("the divisor is zero")
//!     }
//! }
//!
//! impl std::error::Error for CalcError {}
//!
//! #[controller]
//! struct Calculator;
//!
//! #[handlers]
//! impl Calculator {
//!     #[ulo_rpc::message("calc.divide")]
//!     async fn divide(&self, req: Payload<Divide>) -> Result<i64, CalcError> {
//!         req.0.dividend.checked_div(req.0.divisor).ok_or(CalcError::DivideByZero)
//!     }
//!
//!     #[ulo_rpc::event("calc.note")]
//!     async fn note(&self, text: Payload<String>) {
//!         println!("{}", text.0);
//!     }
//! }
//!
//! #[module(controllers = [Calculator])]
//! struct AppModule;
//!
//! #[tokio::main(flavor = "current_thread")]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let app = App::builder(AppModule)
//!         .runtime(ulo_runtime_tokio::Tokio::current())
//!         .wire()?
//!         .connect()
//!         .await?
//!         .bind(ulo_rpc::Server::new(ulo_rpc_tcp::Tcp::new("127.0.0.1:7000")))
//!         .listen()
//!         .await?;
//!     app.serve(ulo_runtime_tokio::shutdown_signal()).await?;
//!     Ok(())
//! }
//! ```
//!
//! # How the pieces fit
//!
//! - **Handlers.** The call shape comes from the signature: an [`Inbound<T>`] parameter is a
//!   streamed request, a stream return a streamed reply, giving unary, server-streaming,
//!   client-streaming and bidirectional calls. A handler reads the call through [`FromCall`]
//!   extractors ([`Payload<T>`], [`Bytes`], [`Inbound<T>`], [`CallHeaders`], [`RpcCx`]) and answers
//!   with a `Serialize` value, a stream, or a [`Reply`]. A request reaches one server instance, and
//!   so does an event unless its attribute says `every_instance`, which delivers it to each
//!   instance listening on its pattern ([`Instances`]); only the server side decides, and a client
//!   emits the same way under either. A controller written without the attributes builds the same
//!   [`RpcHandler`] in its `Handlers::mount`.
//! - **Server.** [`Server<L>`](Server) routes each delivery by pattern, runs one execution per call
//!   with the caller's `deadline-ms` as its deadline, and bounds calls in flight and queued request
//!   items.
//! - **Client.** [`RpcClient`] connects lazily and sends [`request`](RpcClient::request),
//!   [`emit`](RpcClient::emit), [`stream`](RpcClient::stream),
//!   [`send_stream`](RpcClient::send_stream) and [`duplex`](RpcClient::duplex) calls. Every failure
//!   is an [`RpcError`] with an [`ErrorKind`]; most of the framework's own refusals also carry a
//!   reason, [`RpcError::reason`].
//! - **Links.** The [`link`] module is the SPI a transport crate implements once: a [`Link`]
//!   declares its [`Capabilities`] and moves [`Frame`]s, encoded by its [`Codec`], JSON unless the
//!   link is set to CBOR. A link that carries raw bytes is needed for a [`Bytes`] payload.
//!
//! The error types every transport shares, [`CallError`], [`Classify`], [`ErrorKind`] and the
//! validation types, come from `ulo-transport` and are re-exported here. The links live in their
//! own crates: `ulo-rpc-tcp`, `ulo-rpc-udp`, `ulo-rpc-nats`, `ulo-rpc-redis`, `ulo-rpc-rabbitmq`,
//! `ulo-rpc-mqtt` and `ulo-rpc-kafka`.
//!
//! # Cargo features
//!
//! - `conformance-probe`: test support for `ulo-rpc-conformance` and the link crates' own tests.
//!   It builds hidden items outside the semver promise. An application leaves it off.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod client;
mod client_module;
mod codec;
mod dispatch;
mod extract;
mod frame;
mod handler;
mod held;
mod queue;
mod server;
mod trace;
mod transport;

pub mod link;

/// The types [`Server`]'s and [`RpcClientModule`]'s builders take that another `ulo` crate defines,
/// re-exported so an application configuring RPC imports them from one place, as `ulo_http::config`
/// does for HTTP. Each name is the defining crate's type, not a copy.
pub mod config {
    #[doc(no_inline)]
    pub use ulo::Bound;
    #[doc(no_inline)]
    pub use ulo_transport::Count;
}

/// The help link a [`Detail::Help`] carries, re-exported so code building one needs no
/// `ulo-transport` dependency. It sits in a module because the crate root's [`Link`] is the link
/// SPI trait.
pub mod details {
    #[doc(no_inline)]
    pub use ulo_transport::Link;
}

/// The JSON a [`Detail::Json`] carries, `serde_json`'s own type, re-exported so code building one
/// needs no `serde_json` dependency of its own.
pub mod json {
    #[doc(no_inline)]
    pub use serde_json::Value;
}

/// Support for the code `#[message]` and `#[event]` generate; not public API.
#[doc(hidden)]
pub mod __private;

/// What `#[derive(Classify)]` and `#[derive(Validate)]` expand to call when an application reaches
/// them through `ulo_rpc`; not public API.
#[doc(hidden)]
pub use ulo_transport::__derive;

pub use client::{Call, Emit, RpcClient, RpcError, RpcStream, StreamCall, UnusableLink, ZeroBytes, ZeroCount, ZeroTimeout};
pub use client_module::RpcClientModule;
pub use codec::Codec;
pub use extract::{Inbound, Payload};
pub use frame::{Data, ErrorBody, Frame, PayloadKind};
pub use handler::RpcHandler;
pub use link::{
    Ack, CallerGone, Capabilities, ConnectTimedOut, Delivery, DeliveryMode, FrameTooLarge, FrameUnencodable, Instances, Link, Misconfigured, NameInvalid, NameTooLong,
    NoDestination, NoTimer, Ordering, Outbound, Pattern, ReplyPath, ReplyTo, Subscription,
};
pub use server::Server;
pub use transport::{CallHeaders, LinkInfo, NoHandler, Reply, Rpc, RpcCx};
pub use ulo_rpc_macros::{event, message};
pub use bytes::Bytes;
pub use ulo_transport::{
    CallError, Classify, Detail, Details, ErrorBounds, ErrorKind, ExtractError, FieldViolation, FromCall, IntoReply, IntoReplyError, ParamNotes, Valid,
    Validate,
};
