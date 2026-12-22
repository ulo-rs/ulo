//! The gRPC handler attribute, `#[method(Marker)]`, re-exported by `ulo-grpc` as
//! `ulo_grpc::method`: a thin layer over `ulo-handler-codegen`. An application depends on
//! `ulo-grpc` and never names this crate.
//!
//! ```ignore
//! # // reason: ulo-grpc, which the expansion names, is no dev-dependency here, and the markers come from a .proto
//! #[handlers]
//! impl UsersGrpc {
//!     #[ulo_grpc::method(pb::user_service::GetUser)]
//!     async fn get_user(&self, req: Message<pb::GetUserRequest>) -> Result<Response<pb::User>, UserError> { /* .. */ }
//! }
//! ```
//!
//! The marker's `Request`, `Response` and `SHAPE` are checked against the handler's signature
//! through trait bounds at the concrete site, so a mismatch fails to compile.

#![warn(missing_docs)]

mod method;

use proc_macro::TokenStream;

/// Makes a method of a `#[handlers]` impl the gRPC handler of one RPC method, named by its marker:
/// `#[ulo_grpc::method(pb::user_service::GetUser)]`.
///
/// # Where
///
/// On a method of an impl carrying `ulo::handlers`, on a controller. Anywhere else it fails to
/// compile, naming `#[handlers]`. A method takes one transport attribute.
///
/// # Argument
///
/// One type path, the method marker: a type implementing `ulo_grpc::Method`, which `ulo-build`
/// writes per RPC as `pb::<service_snake_case>::<MethodName>`. The attribute without an argument
/// fails to compile. The handler answers the marker's `PATH`, with its `SHAPE` as the call shape.
///
/// # Signature
///
/// - The receiver is `&self`, or `self: Arc<Self>` for a reply stream that reads the controller
///   after the handler returns. The method declares no type or const parameter. It may be `async`
///   or not.
/// - Every other parameter, in any order, is an extractor (`FromCall<Grpc>`) or a value the
///   container injects (`FromContainer`): at most one body extractor, `Message<T>` or
///   `Request<T>` for a unary or server-streaming method and `Streaming<T>` for a
///   client-streaming or bidi one, `T` being the marker's `Request`; and any of `GrpcMetadata`,
///   `GrpcCx`, `ExecutionRef`, `Dep<T>`, `Ext<T>`, and `Option<P>` over one of those. Two body
///   extractors fail to compile, naming both. A parameter that fails to extract answers the call
///   before the handler runs.
/// - `Valid<P>` takes an extractor `P` implementing `Validate`. None of the body extractors does,
///   so `Valid<Message<T>>` fails to compile, and a handler validates its message in its body.
/// - `T` is not checked against the marker under `Option`: `Option<Message<T>>` compiles with any
///   prost message and decodes the request as it.
/// - The return type is, for a unary or client-streaming method, the marker's `Response` message
///   or `Response<Message>`, the reply metadata wrapper; for a server-streaming or bidi method, a
///   `Stream` of `Result<Message, E>` or `Response<S>` around one. A stream item's `E` converts
///   into a `CallError`; a `tonic::Status` does not, and is wrapped as
///   `ulo_grpc::from_status(status)`.
/// - Either return type may be wrapped in `Result<_, E>`: an `E` that converts into a `CallError`,
///   a `Classify` error among them, keeps its kind; a `tonic::Status` is sent with its code and
///   metadata, its message and details redacted; any other error is read by
///   `CallError::from_boxed`, which sends one it does not recognise as INTERNAL with its message
///   withheld. The error handlers see each first.
/// - A message type or shape that differs from the marker's fails to compile with E0599 on
///   `__ulo_matches` (a parameter) or `__ulo_checked` (the return type), whose type spells what
///   the handler declares beside what the marker requires:
///   `Checked<(Shaped<true>, UserEvent), (Shaped<false>, User)>` is a stream of `UserEvent`
///   returned for a unary method replying `User`.
///
/// An `impl Trait` in the return type gains `+ use<>`, so the reply does not capture `&self`'s
/// lifetime; a stream that borrows `self` then fails to compile inside the handler, and takes
/// `self: Arc<Self>` instead.
///
/// # Enhancers and reports
///
/// `#[handlers]` reads the method's `#[guards(..)]`, `#[interceptors(..)]`,
/// `#[error_handlers(..)]` and `#[meta(..)]` as the method tier. The handler's name in reports is
/// the method's identifier without `r#`, and the call span's `ulo.handler` field reads
/// `<Controller>::<name>`, `UsersGrpc::get_user`.
///
/// # Generated
///
/// The method stays as written. Beside it the attribute writes a `#[doc(hidden)]` method,
/// `__ulo_grpc_<name>`, that carries the compile-time checks and calls the handler, and the items
/// through which `#[handlers]` mounts `ulo_grpc::GrpcHandler::new::<Marker, _, _>(..)` with the
/// marker's path as its route and its shape. Nothing it writes is meant to be named.
///
/// # Example
///
/// ```ignore
/// # // reason: ulo-grpc, which the expansion names, is no dev-dependency here, and the markers come from a .proto
/// use futures_util::{Stream, stream};
/// use ulo::{controller, handlers};
/// use ulo_grpc::tonic::Status;
/// use ulo_grpc::{CallError, Message, Streaming};
///
/// #[controller]
/// pub struct CatalogService;
///
/// #[handlers]
/// #[guards(grpc = TokenGuard)]
/// impl CatalogService {
///     #[ulo_grpc::method(pb::catalog::GetItem)]
///     async fn get_item(&self, req: Message<pb::GetItemRequest>) -> Result<pb::Item, ItemError> {
///         find(&req.0.id).ok_or(ItemError::Missing(req.0.id))
///     }
///
///     #[ulo_grpc::method(pb::catalog::ListItems)]
///     async fn list_items(&self, req: Message<pb::ListItemsRequest>) -> impl Stream<Item = Result<pb::Item, CallError>> {
///         stream::iter(first(req.0.limit).into_iter().map(Ok))
///     }
///
///     #[ulo_grpc::method(pb::catalog::Import)]
///     async fn import(&self, mut items: Streaming<pb::Item>) -> Result<pb::ImportSummary, Status> {
///         let mut count = 0;
///         while let Some(item) = futures_util::StreamExt::next(&mut items).await {
///             store(item?);
///             count += 1;
///         }
///         Ok(pb::ImportSummary { count })
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn method(attr: TokenStream, item: TokenStream) -> TokenStream {
    method::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}
