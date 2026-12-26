//! The gRPC transport for ulo: handlers bound to the method markers `ulo-build` generates from a
//! `.proto`, an HTTP/2 [`Server`] answering them by path, `grpc.health.v1`, reflection, and client
//! modules for tonic-generated clients.
//!
//! Start from [`Server`], which an app binds, and [`method`](macro@method), the attribute that
//! makes a controller method a handler. A handler reads its request through [`Message`],
//! [`Request`] or [`Streaming`] and answers a message, a [`Response`] around one, or a stream of
//! them; an error it returns is rendered as a status by [`to_status`]. [`GrpcCx`] is the call's
//! context a guard, an interceptor or an error handler reads. [`GrpcHealth`] sets health
//! statuses, [`PreDispatch`] runs HTTP middleware ahead of routing, and [`GrpcClientModule`]
//! binds a client. The error type, the error kinds and the extractor trait every transport shares,
//! [`CallError`], [`ErrorKind`] and [`FromCall`], are re-exported from `ulo-transport`.
//!
//! The crate is tokio-bound: tonic is tokio-only, and the server accepts through
//! `ulo-listener-tokio`. It has no cargo features. An application adds:
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.4"
//! ulo-grpc = "=0.1.0-alpha.4"
//! ulo-runtime-tokio = "=0.1.0-alpha.4"
//! tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
//!
//! [build-dependencies]
//! ulo-build = "=0.1.0-alpha.4"
//! ```
//!
//! `build.rs` compiles the protos, and a module includes what it wrote:
//!
//! ```ignore
//! # // reason: build.rs and include_proto! need a .proto and cargo's OUT_DIR
//! // build.rs
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     ulo_build::configure().compile(&["proto/users.proto"], &["proto"])?;
//!     Ok(())
//! }
//!
//! // src/lib.rs
//! pub mod pb {
//!     ulo_grpc::include_proto!("users.v1");
//! }
//! ```
//!
//! For `service UserService { rpc GetUser(GetUserRequest) returns (User); }` in the package
//! `users.v1`, `pb` holds the messages, the client `pb::user_service_client::UserServiceClient`
//! and the marker `pb::user_service::GetUser`. A controller answers it:
//!
//! ```no_run
//! # mod pb {
//! #     #[derive(Clone, PartialEq, ulo_grpc::prost::Message)]
//! #     #[prost(prost_path = "ulo_grpc::prost")]
//! #     pub struct GetUserRequest {
//! #         #[prost(uint64, tag = "1")]
//! #         pub id: u64,
//! #     }
//! #     #[derive(Clone, PartialEq, ulo_grpc::prost::Message)]
//! #     #[prost(prost_path = "ulo_grpc::prost")]
//! #     pub struct User {
//! #         #[prost(uint64, tag = "1")]
//! #         pub id: u64,
//! #     }
//! #     pub mod user_service {
//! #         pub struct GetUser;
//! #         impl ulo_grpc::Method for GetUser {
//! #             const PATH: &'static str = "/users.v1.UserService/GetUser";
//! #             const SHAPE: ulo_grpc::Shape = ulo_grpc::Shape::Unary;
//! #             type Request = super::GetUserRequest;
//! #             type Response = super::User;
//! #         }
//! #     }
//! # }
//! use ulo::{App, controller, handlers, module};
//! use ulo_grpc::{CallError, ErrorKind, Message, Response, Server};
//! use ulo_runtime_tokio::{Tokio, shutdown_signal};
//!
//! #[controller]
//! pub struct UsersGrpc;
//!
//! #[handlers]
//! impl UsersGrpc {
//!     #[ulo_grpc::method(pb::user_service::GetUser)]
//!     async fn get_user(&self, req: Message<pb::GetUserRequest>) -> Result<Response<pb::User>, CallError> {
//!         if req.0.id == 0 {
//!             return Err(CallError::new(ErrorKind::NotFound, "no user 0"));
//!         }
//!         Ok(Response::new(pb::User { id: req.0.id }).metadata("x-cache", "miss"))
//!     }
//! }
//!
//! #[module(controllers = [UsersGrpc])]
//! pub struct AppModule;
//!
//! #[tokio::main(flavor = "current_thread")]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let app = App::builder(AppModule)
//!         .runtime(Tokio::current())
//!         .wire()?
//!         .connect()
//!         .await?
//!         .bind(Server::new("0.0.0.0:50051"))
//!         .listen()
//!         .await?;
//!     app.serve(shutdown_signal()).await?;
//!     Ok(())
//! }
//! ```
//!
//! tonic's generated service trait is never implemented: the attribute checks the handler's
//! signature against the marker's types and shape at compile time, and the server calls the
//! handler by the marker's path. A controller written without the attribute mounts the same
//! handler value, a [`GrpcHandler`]. gRPC serves on its own port; nothing routes an
//! `application/grpc` request arriving on the HTTP server's port to it.
//!
//! The code `ulo-build` writes reaches [`prost`], [`prost_types`], [`tonic`] and tonic-prost's
//! codec through this crate's re-exports, so an application's manifest names none of them. Code
//! calling a generated client names tonic's types from here: `ulo_grpc::tonic::Request`,
//! `ulo_grpc::tonic::Status`, `ulo_grpc::tonic::transport::Channel`.
//!
//! A status's message and the text in its details are passed through the app's redaction as they
//! are sent, whether a `CallError` or a bare `tonic::Status` carries them and whether it is
//! returned as an error or answered `Ok` through [`GrpcCx::reply_status`]: a registered `Secret`
//! reaches the caller as `[redacted]`, and [`from_status`] is no exception. A value that must reach
//! the caller verbatim goes in the status's metadata, which is sent as written, never in a message.
//! A trailers-only response an interceptor, an error handler or a pre-dispatch entry builds by
//! hand, through `tonic::Status::into_http` or header by header, has its `grpc-message` and
//! `grpc-status-details-bin` redacted the same way. A status in the trailers of a body built by
//! hand is sent as built.
//!
//! Message compression is gzip ([`Encoding`]): the server decompresses a gzip request unless
//! [`Server::accept_encodings`] says otherwise, and compresses a reply in gzip only when
//! [`Server::send_encodings`] lists it and the caller's `grpc-accept-encoding` does too. A reply
//! built from a [`Response`] marked [`uncompressed`](Response::uncompressed) is sent uncompressed
//! whatever the two agree.

#![warn(missing_docs)]

mod client;
mod compression;
mod dispatch;
mod extract;
mod handler;
mod health;
mod metadata;
mod method;
mod pre_dispatch;
mod reflection;
mod server;
mod status;
mod trace;
mod transport;

/// The types [`Server`]'s builder takes that another `ulo` crate defines, re-exported so an
/// application configuring gRPC imports them from one place: [`Bound`](config::Bound) for
/// timeouts, [`Count`](config::Count) for limits, [`Tls`](config::Tls) and the endpoint types.
/// Each name is the defining crate's type, not a copy.
pub mod config {
    #[doc(no_inline)]
    pub use ulo::Bound;
    #[doc(no_inline)]
    pub use ulo_net::{Endpoint, EndpointSpec, Tls};
    #[doc(no_inline)]
    pub use ulo_transport::Count;
}

/// The link a [`Detail::Help`] carries, `ulo-transport`'s own type, re-exported so a handler
/// building one needs no `ulo-transport` dependency of its own.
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

#[doc(hidden)]
pub mod __private;

#[doc(hidden)]
pub use ulo_transport::__derive;

pub use client::{ClientTls, GrpcClient, GrpcClientModule, GrpcEndpoint, outgoing};
pub use compression::Encoding;
pub use extract::{Message, Request, Streaming};
pub use handler::GrpcHandler;
pub use health::GrpcHealth;
/// The status [`GrpcHealth::set_named`] writes and [`GrpcHealth::status`] reads, tonic-health's
/// own type, re-exported so an application setting one needs no `tonic-health` dependency of its
/// own.
#[doc(no_inline)]
pub use tonic_health::ServingStatus;
pub use metadata::{MetadataEntry, MetadataError};
pub use method::{Method, Shape};
pub use pre_dispatch::PreDispatch;
pub use server::Server;
pub use status::{WithGrpcCode, call_error, code_for, code_for_http, from_status, to_status};
pub use transport::{Grpc, GrpcCx, GrpcMetadata, IntoGrpcItem, IntoGrpcReply, IntoGrpcStream, PeerAddr, Reply, Response};
/// What [`GrpcCx::tls`] answers, HTTP's own types: a guard authorising by client certificate names
/// them from here.
#[doc(no_inline)]
pub use ulo_http::{PeerCertificates, TlsInfo};
pub use http;
pub use prost;
pub use prost_types;
pub use tonic;
pub use ulo_grpc_macros::method;
pub use ulo_transport::{
    CallError, Classify, Detail, Details, ErrorBounds, ErrorKind, ExtractError, FieldViolation, FromCall, IntoReply, IntoReplyError, ParamNotes, Valid, Validate,
};

/// Includes the code `ulo-build` generated for the protobuf package `$package`: its messages, a
/// client module per service (`user_service_client`), a marker module per service
/// (`user_service`) holding one [`Method`] type per RPC, and `FILE_DESCRIPTOR_SET` when the build
/// step was given `ulo_build::Builder::file_descriptor_set_path`, for
/// [`Server::file_descriptor_set`].
///
/// `$package` is the proto's `package` name as written, a string literal, or `"_"` for protos that
/// declare none. The file is
/// `$OUT_DIR/$package.rs`: in a crate with no build script the macro fails to compile on
/// `OUT_DIR`, and in one whose build script did not compile that package, on the missing file.
/// The generated items are written at the invocation site, so it goes in a module of its own:
///
/// ```ignore
/// # // reason: needs the file ulo-build writes to OUT_DIR from a .proto
/// pub mod pb {
///     ulo_grpc::include_proto!("users.v1");
/// }
/// ```
#[macro_export]
macro_rules! include_proto {
    ($package:literal) => {
        include!(concat!(env!("OUT_DIR"), "/", $package, ".rs"));
    };
}
