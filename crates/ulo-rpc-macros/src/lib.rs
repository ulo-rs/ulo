//! The RPC handler attributes, `#[message("pattern")]` and `#[event("pattern")]`. Applications
//! use them through `ulo-rpc`, which re-exports both as `ulo_rpc::message` and `ulo_rpc::event`;
//! this crate is not a dependency an application names. Each goes on a method of a `#[handlers]`
//! impl and builds a `ulo_rpc::RpcHandler` for it through `ulo-handler-codegen`.
//!
//! ```ignore
//! # // reason: a proc-macro crate cannot depend on the crates the expansion names
//! #[handlers]
//! impl InvoicesController {
//!     #[ulo_rpc::message("invoices.create")]
//!     async fn create(&self, req: Payload<NewInvoice>) -> Result<Invoice, BillingError> { /* .. */ }
//!
//!     #[ulo_rpc::event("user.created")]
//!     async fn on_user(&self, evt: Payload<UserCreated>) -> Result<(), BillingError> { /* .. */ }
//!
//!     #[ulo_rpc::event("prices.changed", every_instance)]
//!     async fn on_prices(&self, evt: Payload<PricesChanged>) -> Result<(), BillingError> { /* .. */ }
//! }
//! ```
//!
//! The call shape is read from the signature's types, not their spelling: an `Inbound<T>`
//! parameter makes the request streamed, and a return type that is a `Stream`, bare or as the `Ok`
//! side of a `Result`, makes the reply streamed. A type alias or an `impl Stream` counts as the
//! type it stands for.

#![warn(missing_docs)]

mod event;
mod message;

use proc_macro::TokenStream;

/// Declares a request-reply RPC handler for `pattern`: a call's reply goes back to its caller, in
/// any of the four call shapes.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates the expansion names
/// #[handlers]
/// impl InvoicesController {
///     #[ulo_rpc::message("invoices.create")]
///     async fn create(&self, req: Payload<NewInvoice>, h: CallHeaders) -> Result<Invoice, BillingError> { /* .. */ }
///
///     #[ulo_rpc::message("invoices.watch")]
///     async fn watch(self: Arc<Self>, req: Payload<InvoiceId>) -> impl Stream<Item = Result<Status, BillingError>> { /* .. */ }
///
///     #[ulo_rpc::message("invoices.import")]
///     async fn import(&self, rows: Inbound<Row>) -> Result<usize, BillingError> { /* .. */ }
/// }
/// ```
///
/// # Where it goes
///
/// On a method of an impl that carries `#[ulo::handlers]`, for a type declared `#[ulo::controller]`.
/// Outside a `#[handlers]` impl it is a compile error. A method takes one transport attribute.
///
/// # Arguments
///
/// One string literal, the pattern: the NATS subject, Redis channel, AMQP queue, MQTT topic or
/// Kafka topic the handler listens on, and the name a TCP or UDP caller sends in a frame's `p`. It
/// must be non-empty and hold no whitespace or control character; anything else is a compile error.
/// A controller's route prefix does not apply to it. `#[message]` takes no other argument:
/// `every_instance` is an `#[event]` option and a compile error here.
///
/// # Signature rules
///
/// - The receiver is `&self`, or `self: Arc<Self>` for a streamed reply that must outlive the
///   borrow. `self`, `&mut self` and a free function are compile errors.
/// - The method may be `async` or not. A type or const parameter is a compile error.
/// - Each parameter is, in any order, a `FromCall<Rpc>` extractor (`Payload<T>`, `Bytes`,
///   `Inbound<T>`, `CallHeaders`, `RpcCx`, `Valid<P>`, `Option<P>`) or a container dependency
///   (`Dep<T>`, `Ext<T>`, `Many<T>`, `ExecutionRef`). The payload is read once: two parameters that
///   consume it, such as `Payload<A>` and `Inbound<B>`, fail to compile naming both.
/// - Parameters are extracted after every guard admits, in the order written. A failed
///   extraction fails the call with the extractor's `ExtractError`, which the error handlers
///   see, and the handler does not run.
/// - The return type is `T` or `Result<T, E>`. `T` is `()` (an empty reply), any `Serialize` value
///   (one reply, encoded by the link's codec), `Bytes` (a binary reply), a hand-built
///   `ulo_rpc::Reply` or `ulo_rpc::Data` or another `IntoReply<Rpc>` type, or a
///   `Stream<Item = Result<U, E>>` with `U: Serialize` (a streamed reply). The `Result`'s `E`
///   implements `Classify`, and then keeps its kind on the wire, or is any
///   `Error + Send + Sync + 'static`, or `ulo::BoxError`. Another `E`, one that is only
///   `Serialize` or an error that is not `Send`, fails to compile, reported as the `Err` type not
///   being an error a reply can carry. A stream item's `E`
///   implements `Classify`, or is `ulo::BoxError`: an item error such as `std::io::Error` fails to
///   compile, reported as an unsatisfied `__ulo_into_reply` bound. A type that is both `Serialize`
///   and `IntoReply<Rpc>` is ambiguous and fails to compile.
/// - A `Bytes` parameter or reply needs a link whose codec is CBOR; the server refuses the
///   handler at startup on a JSON link. A reply that writes raw bytes without being typed `Bytes`,
///   `Option<Bytes>` or a struct holding `Bytes`, mounts on a JSON link and fails each call
///   `Internal` with the reason `binary_unsupported`.
///
/// # What it generates
///
/// The method stays as written, except that `+ use<>` (`+ use<T, ..>` on a generic controller) is
/// appended to each `impl Trait` in its return type that names no `use<..>` bound and no
/// lifetime but `'static`, an elided reference counting as one,
/// so a returned stream does not capture `self`'s borrow. A stream that borrows `self` needs
/// `self: Arc<Self>` instead. Beside it the attribute writes
/// hidden items `#[handlers]` collects into the controller's `Handlers::mount`, registering
/// a `ulo::HandlerSpec` named after the method with the pattern as its route and the call shape
/// read from the signature. None of them is meant to be named.
#[proc_macro_attribute]
pub fn message(attr: TokenStream, item: TokenStream) -> TokenStream {
    message::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Declares a fire-and-forget RPC handler for `pattern`: an event carries one payload and is
/// answered by nothing.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates the expansion names
/// #[handlers]
/// impl BillingController {
///     #[ulo_rpc::event("user.created")]
///     async fn on_user(&self, evt: Payload<UserCreated>) -> Result<(), BillingError> { /* .. */ }
///
///     #[ulo_rpc::event("prices.changed", every_instance)]
///     async fn on_prices(&self, evt: Payload<PricesChanged>) { /* .. */ }
/// }
/// ```
///
/// # Where it goes
///
/// On a method of a `#[ulo::handlers]` impl, as `#[message]` does.
///
/// # Arguments
///
/// - The pattern, a string literal, under `#[message]`'s rules.
/// - `every_instance`, optional and bare (`every_instance = true` is a compile error): the event
///   reaches every server instance listening on the pattern, each running the handler, for a
///   cache invalidation or a configuration reload. Without it the event reaches one instance, as
///   a request does. The server refuses it at startup on a link without the `every_instance`
///   capability, TCP and UDP. Any other option is a compile error.
///
/// # Signature rules
///
/// `#[message]`'s, with two differences. A return type that is a stream is a compile error,
/// reported at the return type. An `Inbound<T>` parameter compiles and the server refuses the
/// handler at startup, since an event carries one payload. The returned value is discarded. An
/// `Ok` acknowledges the event to its broker. An `Err` goes to the error handlers; one they do not
/// recover rejects the event without requeue and is logged at `warn`.
///
/// # What it generates
///
/// What `#[message]` generates, the handler value marked as an event and, with `every_instance`,
/// declared to reach every instance (`ulo_rpc::RpcHandler::event` and
/// `ulo_rpc::RpcHandler::every_instance`).
#[proc_macro_attribute]
pub fn event(attr: TokenStream, item: TokenStream) -> TokenStream {
    event::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}
