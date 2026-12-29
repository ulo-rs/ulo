//! The HTTP transport of `ulo`: routing, extractors, responses, Server-Sent Events, the
//! pre-dispatch stage, and the two ways an application meets the network, a standalone [`Server`]
//! over a [`Backend`] or an [`embed`] inside another framework's server.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-http = "=0.1.0-alpha.6"
//! ulo-http-hyper = "=0.1.0-alpha.6"     # the standalone server backend
//! ulo-runtime-tokio = "=0.1.0-alpha.6"  # `run`, the runtime and signal handling
//! serde = { version = "1", features = ["derive"] }
//! ```
//!
//! The crate has no cargo features. `ulo-http-hyper` re-exports [`Server`] over its backend as
//! `ulo_http_hyper::Server`. To serve inside an existing axum, actix-web, poem, rocket or salvo
//! application instead, use that framework's `ulo-http-*` crate, built on [`embed`].
//!
//! # First use
//!
//! ```no_run
//! use ulo::{controller, handlers, module};
//!
//! #[controller]
//! struct HelloController;
//!
//! #[handlers]
//! impl HelloController {
//!     #[ulo_http::get("/")]
//!     fn hello(&self) -> &'static str {
//!         "Hello, ulo!"
//!     }
//! }
//!
//! #[module(controllers = [HelloController])]
//! struct AppModule;
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     ulo_runtime_tokio::run(AppModule, ulo_http_hyper::Server::new("127.0.0.1:3000"))?;
//!     Ok(())
//! }
//! ```
//!
//! # Handlers and extractors
//!
//! A handler is a method of a `#[handlers]` impl marked with one of [`get`], [`post`], [`put`],
//! [`patch`], [`delete`], [`head`] or [`options`]. Its parameters are extractors, read in the order
//! written after every guard admits and inside the interceptors; the first that fails ends the call
//! and the handler does not run. At most one parameter consumes the body, checked at compile time.
//! An unclaimed failure is answered as an `application/problem+json` document with the status
//! below, and reaches the error handlers first as the source of a [`CallError`].
//!
//! | Extractor | Body | Fails with |
//! | --- | --- | --- |
//! | [`Json<T>`] | consumes | 400 empty or not JSON, 415 media type, 413 over the limit, 422 shape |
//! | [`Form<T>`] | consumes | 400 empty, 415 media type, 413 over the limit, 422 shape |
//! | [`Bytes`] | consumes | 413 over the limit; an empty body is empty `Bytes` |
//! | [`BodyStream`] | consumes | 413 on a declared length over the limit; later errors arrive as items, and an empty body is a stream that ends at once |
//! | [`Multipart`] | consumes | 415 without `multipart/form-data` and a boundary, 413 on a declared length over the limit; later errors arrive from `next_field`, an empty body among them |
//! | [`Path<T>`] | none | 400 a value that does not parse or is not UTF-8; a shape the route lacks fails at startup |
//! | [`Query<T>`] | none | 400 missing field or a value that does not parse |
//! | [`Header<H>`] | none | 400 absent or unparsable |
//! | [`HeaderMap`], [`HttpCx`] | none | never |
//! | [`LastEventId`] | none | 400 absent or not UTF-8 |
//! | [`Host<T>`] | none | 500 when the hosting framework did not supply `T` |
//!
//! `Option<E>` is `None` where `E` finds its input absent and fails as `E` otherwise. For a body
//! extractor the input is absent when the body is empty: no body, `Content-Length: 0`, or a
//! streamed body that ends before its first byte. Absence is decided first, so an empty body is
//! `None` whatever its `Content-Type`; a body with bytes then gets the extractor's checks in a fixed
//! order, the media type before the content. Bare, [`Json<T>`] and [`Form<T>`] fail an empty body
//! with `Missing` (400), and [`Bytes`] and [`BodyStream`] read it as a value, zero bytes and a
//! stream that ends at once. A bare [`Multipart`] reaches its handler with an empty body, and the
//! first `next_field` fails, 400 `Malformed` when returned. [`Bytes`], [`BodyStream`] and
//! [`Multipart`] answer `None` for an empty body through their [`FromCall::from_call_optional`].
//! An extractor that hands its handler a stream, a bare [`BodyStream`] or [`Multipart`], reads none
//! of the body before its handler runs, and its `Option` reads a body of unknown length up to its
//! first byte. For a header extractor the input is absent when the header is missing.
//! [`Valid<E>`] runs [`Validate`] on what `E` read, failing with 422, and `Option<Valid<E>>` is
//! `None` where `Option<E>` is, validating only a value present.
//!
//! A path parameter that is not UTF-8 once percent-decoded fails the call with 400 after the
//! guards and interceptors admit, whatever the handler reads.
//!
//! Every body extractor also fails 500 when a guard or interceptor took the body first
//! ([`HttpCx::take_body`]), and 499 when the caller goes away mid-body. The body limit is the
//! route's [`MaxBody`], else the server's (2 MiB by default), and it holds every read of the body:
//! an extractor's, a guard's through [`HttpCx::take_body`], and a middleware's. A pre-dispatch entry
//! that runs before routing reads under the largest limit any route declares, the server's when
//! that is larger.
//!
//! # Handler example
//!
//! ```
//! # use serde::Serialize;
//! # use ulo::{guards, controller, injectable, handlers, BoxError, Dep, Guard};
//! # use ulo_http::{CallError, ErrorKind, Http, HttpCx, Json, Path};
//! # #[derive(Serialize)]
//! # struct User;
//! # #[derive(Debug, ulo_http::Classify)]
//! # #[classify(not_found)]
//! # struct UserError;
//! # impl std::fmt::Display for UserError {
//! #     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("no user") }
//! # }
//! # impl std::error::Error for UserError {}
//! # #[injectable]
//! # struct Users;
//! # impl Users {
//! #     async fn find(&self, _id: u64) -> Result<User, UserError> { Ok(User) }
//! # }
//! # #[injectable]
//! # struct AuthGuard;
//! # impl Guard<Http> for AuthGuard {
//! #     async fn can_activate(&self, _cx: &HttpCx) -> Result<bool, BoxError> { Ok(true) }
//! # }
//! # #[controller]
//! # struct UsersController {
//! #     users: Dep<Users>,
//! # }
//! #[handlers]
//! #[guards(http = AuthGuard)]
//! impl UsersController {
//!     #[ulo_http::get("/users/{id}")]
//!     async fn get(&self, Path(id): Path<u64>) -> Result<Json<User>, UserError> {
//!         Ok(Json(self.users.find(id).await?))
//!     }
//! }
//! ```
//!
//! The method attributes build an [`HttpHandler`] for each handler, and a controller written without
//! them builds the same value in its `Handlers::mount`.
//!
//! # Where things live
//!
//! - Requests through the server: [`AppService`] runs each one, [`Routing`] records the outcome.
//! - Before routing: [`PreDispatch`] holds [`Middleware`], [`Cors`] and tower layers, each a
//!   `tower::Layer` over [`Service`].
//! - Answers: [`Response`], [`Created`], [`NoContent`], [`WithHeaders`], [`Sse`]; a miss is one of
//!   [`NoRoute`], [`MethodNotAllowed`], [`MethodNotImplemented`], [`NotAcceptable`].
//! - Errors: [`status_for`] maps an [`ErrorKind`] to its status, and [`WithHttpStatus`] gives one
//!   [`CallError`] a status of its own.
//! - Route metadata: [`MaxBody`], [`Timeout`].
//! - WebSocket and other upgrades: [`Upgrades`], [`UpgradeHandler`].
//! - Writing a backend: [`Backend`], [`BackendLimits`], [`HttpConfig`], [`config`].
//!
//! `ulo-http` owns routing, so every backend routes identically; a backend crate converts between
//! its server and the `http` crate's types and maps the drain.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod backend;
mod body;
mod client_ip;
mod cors;
mod cx;
mod extract;
mod handler;
mod limits;
mod miss;
mod pre_dispatch;
mod render;
mod request;
mod response;
mod router;
mod routing;
mod server;
mod service;
mod sse;
mod tower_bridge;
mod trace;
mod transport;
mod upgrade;

pub mod config;
/// The link a [`Detail::Help`] carries, named by [`Details`] and so re-exported. It sits under a
/// module, as in `ulo_rpc`, where the crate root has a `Link` trait of its own.
pub mod details {
    #[doc(no_inline)]
    pub use ulo_transport::Link;
}
/// `serde_json`'s types this crate's API names: the JSON a [`Detail::Json`] carries and the error
/// [`Event::json`] fails with. Each is `serde_json`'s own type, re-exported so code naming one needs
/// no `serde_json` dependency of its own.
pub mod json {
    #[doc(no_inline)]
    pub use serde_json::{Error, Value};
}
pub mod embed;
pub mod middleware;

/// The `multer` types a [`Multipart`] read answers with: each part as a [`Field`](multipart::Field)
/// and a failed read as an [`Error`](multipart::Error). They are reached here and not at the
/// crate root, where `Error` would read as the crate's own:
///
/// ```compile_fail
/// use ulo_http::Field;
/// ```
pub mod multipart {
    pub use multer::{Error, Field};
}

/// The pre-dispatch stage as another transport runs it: `ulo-grpc` builds
/// [`Stage<Grpc>`](stage::Stage) from `mounted.module_meta::<PreDispatch<Grpc>>()` in `prepare`,
/// takes each method path's [`ScopedStage`](stage::ScopedStage), and runs both around its
/// dispatcher with a [`StageHost`](stage::StageHost) that renders a failure as a gRPC status.
pub mod stage {
    pub use crate::pre_dispatch::{Rest, ScopedStage, Stage, StageHost, shares_path, unreached_scope};
    pub use ulo_transport::prepare::Failure;
}

/// Support for generated code and sibling crates; see the module's own doc.
#[doc(hidden)]
pub mod __private;

/// The `Classify` and `Validate` derives' support, named as `::ulo_http::__derive` by the code
/// `ulo-transport-macros` writes in a crate whose manifest finds `ulo-http` before
/// `ulo-transport` and `ulo-rpc`.
#[doc(hidden)]
pub use ulo_transport::__derive;

pub use backend::{Backend, BackendLimits, HttpConfig};
pub use body::{Body, HttpBody};
pub use client_ip::{Cidr, CidrError, ProxyHeader};
pub use cors::{Cors, CorsError};
pub use cx::{HttpCx, PathParams};
pub use extract::{BodyStream, Form, Header, Host, Json, LastEventId, Multipart, Path, Query};
pub use handler::HttpHandler;
pub use limits::{KB, MB, MaxBody, Timeout};
pub use middleware::Middleware;
pub use miss::{MethodNotAllowed, MethodNotImplemented, NoRoute, NotAcceptable};
pub use pre_dispatch::PreDispatch;
pub use render::{WithHttpStatus, status_for};
pub use request::{ConnInfo, OnUpgrade, PeerCertificates, Request, TlsInfo, Upgraded};
pub use response::{Created, NoContent, Response, WithHeaders};
pub use routing::Routing;
pub use server::Server;
pub use service::AppService;
pub use sse::{Event, EventFieldError, EventId, EventName, Sse, SseItem};
pub use tower_bridge::Service;
pub use transport::{ClientAddr, Http, HttpCarried, ReceivedUri, RequestHead};
pub use upgrade::{UpgradeHandler, Upgrades};
pub use ulo_http_macros::{delete, get, head, options, patch, post, put};

/// `bytes::Bytes`, and as a handler parameter the whole request body, read up to the route's
/// [`MaxBody`] whatever its `Content-Type`. It consumes the body: a handler has at most one
/// body-consuming parameter, a second failing to compile. An empty body is empty `Bytes`, and
/// `Option<Bytes>` is `None` for one.
pub use bytes::Bytes;
pub use http::{HeaderMap, HeaderValue, Method, StatusCode};
pub use ulo_transport::{
    CallError, Classify, Detail, Details, ErrorBounds, ErrorKind, ExtractError, FieldViolation, FromCall, IntoReply, IntoReplyError, ParamNotes, Valid, Validate,
};
pub use {headers, http};
