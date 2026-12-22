//! The HTTP route attributes `ulo-http` re-exports: [`get`], [`post`], [`put`], [`patch`],
//! [`delete`], [`head`] and [`options`]. Depend on `ulo-http` and write them as
//! `#[ulo_http::get("/users/{id}")]`; this crate is not meant to be a direct dependency.
//!
//! Each goes on a method of a `#[handlers]` impl, takes the route pattern, and turns the method
//! into one route of the controller:
//!
//! ```ignore
//! # // reason: a proc-macro crate cannot depend on the crates the expansion names
//! #[handlers]
//! impl UsersController {
//!     #[ulo_http::get("/users/{id}")]
//!     async fn get(&self, Path(id): Path<u64>) -> Result<Json<User>, UserError> {
//!         Ok(Json(self.users.find(id).await?))
//!     }
//! }
//! ```
//!
//! The pattern is checked at compile time: a leading `/`, static segments, `{name}` segments and an
//! optional final `{*rest}`. A malformed literal, `/u/{id`, is a span error on it. Every attribute
//! reads its parameters and return type by the same rules, written out on each attribute.
//!
//! An attribute expands to the method as written and three doc-hidden items `#[handlers]` reads to
//! mount it (`__ULO_KEY_<name>`, `__ULO_CHECKS_<name>`, `__ulo_mount_<name>`). The handler value it
//! mounts is `ulo_http::HttpHandler`, which a controller written without the attributes builds by
//! hand.

#![warn(missing_docs)]

mod pattern;
mod route;

use proc_macro::TokenStream;

/// A `GET` route: `#[ulo_http::get("/users/{id}")]` on a method of a `#[handlers]` impl.
///
/// A `HEAD` request on the same path is answered by this handler with the body dropped and a known
/// length kept as `Content-Length`, unless a [`head`] route exists for the path.
///
/// # Argument
///
/// One string literal, the route pattern: a leading `/`, then static segments, `{name}` segments
/// and an optional final `{*rest}`, which takes one or more segments. A name starts with `_` or a
/// letter and continues with `_`, letters and digits, and appears once. One trailing slash is
/// insignificant. A segment starting with `:` or `*` is refused, since another router's spelling
/// would match only as literal text here; a missing or malformed literal is a span error. The
/// controller's `.at(..)` prefix is joined in front when the server prepares.
///
/// # Signature
///
/// - Written on a method inside a `#[handlers]` impl; anywhere else it is a compile error.
/// - The receiver is `&self`, or `self: Arc<Self>` for a reply that outlives the call, such as a
///   stream that reads the controller. No type or const parameter. `fn` and `async fn` alike.
/// - Every other parameter is an extractor, a `FromCall<Http>` type (`Path`, `Query`, `Json`,
///   `Form`, `Bytes`, `BodyStream`, `Multipart`, `Header`, `HeaderMap`, `LastEventId`, `Host`,
///   `HttpCx`, or `Option` or `Valid` around one), or a container type (`Dep`, `Ext`, ...).
/// - At most one parameter consumes the request body: `Json`, `Form`, `Bytes`, `BodyStream`,
///   `Multipart`, or `Option` or `Valid` around one. A second is a compile error naming both
///   parameters. A type alias consumes the body as the type it names.
/// - The return type is any `IntoReply<Http>` value, or a `Result` of one whose error converts
///   into `CallError` (a `Classify` error does) or into `BoxError`. An `impl Trait` return type
///   naming no lifetime and no `use<..>` gains `+ use<>`, the controller's type and const
///   parameters listed under a generic impl, so it does not capture `&self`.
///
/// # Extraction
///
/// The parameters are read in the order written, after every guard admits and inside the
/// interceptors, and the controller is resolved after them. The first parameter that fails ends
/// the call: the ones after it are not read and the method does not run. Its `ExtractError`
/// reaches the error handlers as the source of a `CallError`; unclaimed, it is answered as an
/// `application/problem+json` document: 400 for `Missing` and `Malformed`, 422 for `Mismatched`
/// and `Invalid`, 413 for `TooLarge`, 415 for `UnsupportedMediaType`, 500 for `BodyTaken` and
/// `HostMissing`, 499 for `Cancelled`. `Option<E>` is `None` where `E` fails with `Missing` or
/// `HostMissing`, and fails as `E` otherwise. For a body extractor it is `None` when the body is
/// empty, `Bytes`, `BodyStream` and `Multipart` included, though bare those three accept one.
///
/// # Checked when the server prepares
///
/// Each `Path<T>` parameter's `T` against the route's parameters, two handlers answering one method
/// on one pattern, two patterns that differ only in a parameter's name, whatever their methods, and
/// a `Host<T>` an embedding cannot supply: each is a startup error.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates the expansion names
/// #[handlers]
/// impl UsersController {
///     #[ulo_http::get("/users/{id}")]
///     async fn get(&self, Path(id): Path<u64>, Query(page): Query<Page>) -> Result<Json<User>, UserError> {
///         Ok(Json(self.users.find(id, page).await?))
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn get(attr: TokenStream, item: TokenStream) -> TokenStream {
    route::expand("GET", attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// A `POST` route: `#[ulo_http::post("/users")]` on a method of a `#[handlers]` impl.
///
/// # Argument
///
/// One string literal, the route pattern: a leading `/`, then static segments, `{name}` segments
/// and an optional final `{*rest}`, which takes one or more segments. A name starts with `_` or a
/// letter and continues with `_`, letters and digits, and appears once. One trailing slash is
/// insignificant. A segment starting with `:` or `*` is refused, since another router's spelling
/// would match only as literal text here; a missing or malformed literal is a span error. The
/// controller's `.at(..)` prefix is joined in front when the server prepares.
///
/// # Signature
///
/// - Written on a method inside a `#[handlers]` impl; anywhere else it is a compile error.
/// - The receiver is `&self`, or `self: Arc<Self>` for a reply that outlives the call, such as a
///   stream that reads the controller. No type or const parameter. `fn` and `async fn` alike.
/// - Every other parameter is an extractor, a `FromCall<Http>` type (`Path`, `Query`, `Json`,
///   `Form`, `Bytes`, `BodyStream`, `Multipart`, `Header`, `HeaderMap`, `LastEventId`, `Host`,
///   `HttpCx`, or `Option` or `Valid` around one), or a container type (`Dep`, `Ext`, ...).
/// - At most one parameter consumes the request body: `Json`, `Form`, `Bytes`, `BodyStream`,
///   `Multipart`, or `Option` or `Valid` around one. A second is a compile error naming both
///   parameters. A type alias consumes the body as the type it names.
/// - The return type is any `IntoReply<Http>` value, or a `Result` of one whose error converts
///   into `CallError` (a `Classify` error does) or into `BoxError`. An `impl Trait` return type
///   naming no lifetime and no `use<..>` gains `+ use<>`, the controller's type and const
///   parameters listed under a generic impl, so it does not capture `&self`.
///
/// # Extraction
///
/// The parameters are read in the order written, after every guard admits and inside the
/// interceptors, and the controller is resolved after them. The first parameter that fails ends
/// the call: the ones after it are not read and the method does not run. Its `ExtractError`
/// reaches the error handlers as the source of a `CallError`; unclaimed, it is answered as an
/// `application/problem+json` document: 400 for `Missing` and `Malformed`, 422 for `Mismatched`
/// and `Invalid`, 413 for `TooLarge`, 415 for `UnsupportedMediaType`, 500 for `BodyTaken` and
/// `HostMissing`, 499 for `Cancelled`. `Option<E>` is `None` where `E` fails with `Missing` or
/// `HostMissing`, and fails as `E` otherwise. For a body extractor it is `None` when the body is
/// empty, `Bytes`, `BodyStream` and `Multipart` included, though bare those three accept one.
///
/// # Checked when the server prepares
///
/// Each `Path<T>` parameter's `T` against the route's parameters, two handlers answering one method
/// on one pattern, two patterns that differ only in a parameter's name, whatever their methods, and
/// a `Host<T>` an embedding cannot supply: each is a startup error.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates the expansion names
/// #[handlers]
/// impl UsersController {
///     #[ulo_http::post("/users")]
///     async fn create(&self, Valid(Json(new)): Valid<Json<NewUser>>) -> Created<Json<User>> {
///         let user = self.users.add(new).await;
///         Created::at(format!("/users/{}", user.id), Json(user))
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn post(attr: TokenStream, item: TokenStream) -> TokenStream {
    route::expand("POST", attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// A `PUT` route: `#[ulo_http::put("/users/{id}")]` on a method of a `#[handlers]` impl.
///
/// # Argument
///
/// One string literal, the route pattern: a leading `/`, then static segments, `{name}` segments
/// and an optional final `{*rest}`, which takes one or more segments. A name starts with `_` or a
/// letter and continues with `_`, letters and digits, and appears once. One trailing slash is
/// insignificant. A segment starting with `:` or `*` is refused, since another router's spelling
/// would match only as literal text here; a missing or malformed literal is a span error. The
/// controller's `.at(..)` prefix is joined in front when the server prepares.
///
/// # Signature
///
/// - Written on a method inside a `#[handlers]` impl; anywhere else it is a compile error.
/// - The receiver is `&self`, or `self: Arc<Self>` for a reply that outlives the call, such as a
///   stream that reads the controller. No type or const parameter. `fn` and `async fn` alike.
/// - Every other parameter is an extractor, a `FromCall<Http>` type (`Path`, `Query`, `Json`,
///   `Form`, `Bytes`, `BodyStream`, `Multipart`, `Header`, `HeaderMap`, `LastEventId`, `Host`,
///   `HttpCx`, or `Option` or `Valid` around one), or a container type (`Dep`, `Ext`, ...).
/// - At most one parameter consumes the request body: `Json`, `Form`, `Bytes`, `BodyStream`,
///   `Multipart`, or `Option` or `Valid` around one. A second is a compile error naming both
///   parameters. A type alias consumes the body as the type it names.
/// - The return type is any `IntoReply<Http>` value, or a `Result` of one whose error converts
///   into `CallError` (a `Classify` error does) or into `BoxError`. An `impl Trait` return type
///   naming no lifetime and no `use<..>` gains `+ use<>`, the controller's type and const
///   parameters listed under a generic impl, so it does not capture `&self`.
///
/// # Extraction
///
/// The parameters are read in the order written, after every guard admits and inside the
/// interceptors, and the controller is resolved after them. The first parameter that fails ends
/// the call: the ones after it are not read and the method does not run. Its `ExtractError`
/// reaches the error handlers as the source of a `CallError`; unclaimed, it is answered as an
/// `application/problem+json` document: 400 for `Missing` and `Malformed`, 422 for `Mismatched`
/// and `Invalid`, 413 for `TooLarge`, 415 for `UnsupportedMediaType`, 500 for `BodyTaken` and
/// `HostMissing`, 499 for `Cancelled`. `Option<E>` is `None` where `E` fails with `Missing` or
/// `HostMissing`, and fails as `E` otherwise. For a body extractor it is `None` when the body is
/// empty, `Bytes`, `BodyStream` and `Multipart` included, though bare those three accept one.
///
/// # Checked when the server prepares
///
/// Each `Path<T>` parameter's `T` against the route's parameters, two handlers answering one method
/// on one pattern, two patterns that differ only in a parameter's name, whatever their methods, and
/// a `Host<T>` an embedding cannot supply: each is a startup error.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates the expansion names
/// #[handlers]
/// impl UsersController {
///     #[ulo_http::put("/users/{id}")]
///     async fn replace(&self, Path(id): Path<u64>, Json(user): Json<NewUser>) -> Result<Json<User>, UserError> {
///         Ok(Json(self.users.replace(id, user).await?))
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn put(attr: TokenStream, item: TokenStream) -> TokenStream {
    route::expand("PUT", attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// A `PATCH` route: `#[ulo_http::patch("/users/{id}")]` on a method of a `#[handlers]` impl.
///
/// # Argument
///
/// One string literal, the route pattern: a leading `/`, then static segments, `{name}` segments
/// and an optional final `{*rest}`, which takes one or more segments. A name starts with `_` or a
/// letter and continues with `_`, letters and digits, and appears once. One trailing slash is
/// insignificant. A segment starting with `:` or `*` is refused, since another router's spelling
/// would match only as literal text here; a missing or malformed literal is a span error. The
/// controller's `.at(..)` prefix is joined in front when the server prepares.
///
/// # Signature
///
/// - Written on a method inside a `#[handlers]` impl; anywhere else it is a compile error.
/// - The receiver is `&self`, or `self: Arc<Self>` for a reply that outlives the call, such as a
///   stream that reads the controller. No type or const parameter. `fn` and `async fn` alike.
/// - Every other parameter is an extractor, a `FromCall<Http>` type (`Path`, `Query`, `Json`,
///   `Form`, `Bytes`, `BodyStream`, `Multipart`, `Header`, `HeaderMap`, `LastEventId`, `Host`,
///   `HttpCx`, or `Option` or `Valid` around one), or a container type (`Dep`, `Ext`, ...).
/// - At most one parameter consumes the request body: `Json`, `Form`, `Bytes`, `BodyStream`,
///   `Multipart`, or `Option` or `Valid` around one. A second is a compile error naming both
///   parameters. A type alias consumes the body as the type it names.
/// - The return type is any `IntoReply<Http>` value, or a `Result` of one whose error converts
///   into `CallError` (a `Classify` error does) or into `BoxError`. An `impl Trait` return type
///   naming no lifetime and no `use<..>` gains `+ use<>`, the controller's type and const
///   parameters listed under a generic impl, so it does not capture `&self`.
///
/// # Extraction
///
/// The parameters are read in the order written, after every guard admits and inside the
/// interceptors, and the controller is resolved after them. The first parameter that fails ends
/// the call: the ones after it are not read and the method does not run. Its `ExtractError`
/// reaches the error handlers as the source of a `CallError`; unclaimed, it is answered as an
/// `application/problem+json` document: 400 for `Missing` and `Malformed`, 422 for `Mismatched`
/// and `Invalid`, 413 for `TooLarge`, 415 for `UnsupportedMediaType`, 500 for `BodyTaken` and
/// `HostMissing`, 499 for `Cancelled`. `Option<E>` is `None` where `E` fails with `Missing` or
/// `HostMissing`, and fails as `E` otherwise. For a body extractor it is `None` when the body is
/// empty, `Bytes`, `BodyStream` and `Multipart` included, though bare those three accept one.
///
/// # Checked when the server prepares
///
/// Each `Path<T>` parameter's `T` against the route's parameters, two handlers answering one method
/// on one pattern, two patterns that differ only in a parameter's name, whatever their methods, and
/// a `Host<T>` an embedding cannot supply: each is a startup error.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates the expansion names
/// #[handlers]
/// impl UsersController {
///     #[ulo_http::patch("/users/{id}")]
///     async fn rename(&self, Path(id): Path<u64>, Form(change): Form<Rename>) -> Result<NoContent, UserError> {
///         self.users.rename(id, change.name).await?;
///         Ok(NoContent)
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn patch(attr: TokenStream, item: TokenStream) -> TokenStream {
    route::expand("PATCH", attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// A `DELETE` route: `#[ulo_http::delete("/users/{id}")]` on a method of a `#[handlers]` impl.
///
/// # Argument
///
/// One string literal, the route pattern: a leading `/`, then static segments, `{name}` segments
/// and an optional final `{*rest}`, which takes one or more segments. A name starts with `_` or a
/// letter and continues with `_`, letters and digits, and appears once. One trailing slash is
/// insignificant. A segment starting with `:` or `*` is refused, since another router's spelling
/// would match only as literal text here; a missing or malformed literal is a span error. The
/// controller's `.at(..)` prefix is joined in front when the server prepares.
///
/// # Signature
///
/// - Written on a method inside a `#[handlers]` impl; anywhere else it is a compile error.
/// - The receiver is `&self`, or `self: Arc<Self>` for a reply that outlives the call, such as a
///   stream that reads the controller. No type or const parameter. `fn` and `async fn` alike.
/// - Every other parameter is an extractor, a `FromCall<Http>` type (`Path`, `Query`, `Json`,
///   `Form`, `Bytes`, `BodyStream`, `Multipart`, `Header`, `HeaderMap`, `LastEventId`, `Host`,
///   `HttpCx`, or `Option` or `Valid` around one), or a container type (`Dep`, `Ext`, ...).
/// - At most one parameter consumes the request body: `Json`, `Form`, `Bytes`, `BodyStream`,
///   `Multipart`, or `Option` or `Valid` around one. A second is a compile error naming both
///   parameters. A type alias consumes the body as the type it names.
/// - The return type is any `IntoReply<Http>` value, or a `Result` of one whose error converts
///   into `CallError` (a `Classify` error does) or into `BoxError`. An `impl Trait` return type
///   naming no lifetime and no `use<..>` gains `+ use<>`, the controller's type and const
///   parameters listed under a generic impl, so it does not capture `&self`.
///
/// # Extraction
///
/// The parameters are read in the order written, after every guard admits and inside the
/// interceptors, and the controller is resolved after them. The first parameter that fails ends
/// the call: the ones after it are not read and the method does not run. Its `ExtractError`
/// reaches the error handlers as the source of a `CallError`; unclaimed, it is answered as an
/// `application/problem+json` document: 400 for `Missing` and `Malformed`, 422 for `Mismatched`
/// and `Invalid`, 413 for `TooLarge`, 415 for `UnsupportedMediaType`, 500 for `BodyTaken` and
/// `HostMissing`, 499 for `Cancelled`. `Option<E>` is `None` where `E` fails with `Missing` or
/// `HostMissing`, and fails as `E` otherwise. For a body extractor it is `None` when the body is
/// empty, `Bytes`, `BodyStream` and `Multipart` included, though bare those three accept one.
///
/// # Checked when the server prepares
///
/// Each `Path<T>` parameter's `T` against the route's parameters, two handlers answering one method
/// on one pattern, two patterns that differ only in a parameter's name, whatever their methods, and
/// a `Host<T>` an embedding cannot supply: each is a startup error.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates the expansion names
/// #[handlers]
/// impl UsersController {
///     #[ulo_http::delete("/users/{id}")]
///     async fn remove(&self, Path(id): Path<u64>) -> Result<(), UserError> {
///         self.users.remove(id).await
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn delete(attr: TokenStream, item: TokenStream) -> TokenStream {
    route::expand("DELETE", attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// A `HEAD` route: `#[ulo_http::head("/files/{name}")]` on a method of a `#[handlers]` impl.
///
/// Without one, a [`get`] route on the same path answers `HEAD` with its body dropped. A `HEAD`
/// route answers in its place, for a handler that can give the headers without producing the
/// body. Whatever body it returns is not written.
///
/// # Argument
///
/// One string literal, the route pattern: a leading `/`, then static segments, `{name}` segments
/// and an optional final `{*rest}`, which takes one or more segments. A name starts with `_` or a
/// letter and continues with `_`, letters and digits, and appears once. One trailing slash is
/// insignificant. A segment starting with `:` or `*` is refused, since another router's spelling
/// would match only as literal text here; a missing or malformed literal is a span error. The
/// controller's `.at(..)` prefix is joined in front when the server prepares.
///
/// # Signature
///
/// - Written on a method inside a `#[handlers]` impl; anywhere else it is a compile error.
/// - The receiver is `&self`, or `self: Arc<Self>` for a reply that outlives the call, such as a
///   stream that reads the controller. No type or const parameter. `fn` and `async fn` alike.
/// - Every other parameter is an extractor, a `FromCall<Http>` type (`Path`, `Query`, `Json`,
///   `Form`, `Bytes`, `BodyStream`, `Multipart`, `Header`, `HeaderMap`, `LastEventId`, `Host`,
///   `HttpCx`, or `Option` or `Valid` around one), or a container type (`Dep`, `Ext`, ...).
/// - At most one parameter consumes the request body: `Json`, `Form`, `Bytes`, `BodyStream`,
///   `Multipart`, or `Option` or `Valid` around one. A second is a compile error naming both
///   parameters. A type alias consumes the body as the type it names.
/// - The return type is any `IntoReply<Http>` value, or a `Result` of one whose error converts
///   into `CallError` (a `Classify` error does) or into `BoxError`. An `impl Trait` return type
///   naming no lifetime and no `use<..>` gains `+ use<>`, the controller's type and const
///   parameters listed under a generic impl, so it does not capture `&self`.
///
/// # Extraction
///
/// The parameters are read in the order written, after every guard admits and inside the
/// interceptors, and the controller is resolved after them. The first parameter that fails ends
/// the call: the ones after it are not read and the method does not run. Its `ExtractError`
/// reaches the error handlers as the source of a `CallError`; unclaimed, it is answered as an
/// `application/problem+json` document: 400 for `Missing` and `Malformed`, 422 for `Mismatched`
/// and `Invalid`, 413 for `TooLarge`, 415 for `UnsupportedMediaType`, 500 for `BodyTaken` and
/// `HostMissing`, 499 for `Cancelled`. `Option<E>` is `None` where `E` fails with `Missing` or
/// `HostMissing`, and fails as `E` otherwise. For a body extractor it is `None` when the body is
/// empty, `Bytes`, `BodyStream` and `Multipart` included, though bare those three accept one.
///
/// # Checked when the server prepares
///
/// Each `Path<T>` parameter's `T` against the route's parameters, two handlers answering one method
/// on one pattern, two patterns that differ only in a parameter's name, whatever their methods, and
/// a `Host<T>` an embedding cannot supply: each is a startup error.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates the expansion names
/// #[handlers]
/// impl FilesController {
///     #[ulo_http::head("/files/{name}")]
///     async fn probe(&self, Path(name): Path<String>) -> Result<WithHeaders<()>, FileError> {
///         let len = self.files.len(&name).await?;
///         Ok(WithHeaders::new(()).header("x-file-length", len.to_string()))
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn head(attr: TokenStream, item: TokenStream) -> TokenStream {
    route::expand("HEAD", attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// An `OPTIONS` route: `#[ulo_http::options("/users")]` on a method of a `#[handlers]` impl.
///
/// Without one, `OPTIONS` on a path a route matches answers 204 with `Allow` listing the path's
/// methods. A CORS preflight that a `Cors` pre-dispatch entry answers never reaches this handler.
///
/// # Argument
///
/// One string literal, the route pattern: a leading `/`, then static segments, `{name}` segments
/// and an optional final `{*rest}`, which takes one or more segments. A name starts with `_` or a
/// letter and continues with `_`, letters and digits, and appears once. One trailing slash is
/// insignificant. A segment starting with `:` or `*` is refused, since another router's spelling
/// would match only as literal text here; a missing or malformed literal is a span error. The
/// controller's `.at(..)` prefix is joined in front when the server prepares.
///
/// # Signature
///
/// - Written on a method inside a `#[handlers]` impl; anywhere else it is a compile error.
/// - The receiver is `&self`, or `self: Arc<Self>` for a reply that outlives the call, such as a
///   stream that reads the controller. No type or const parameter. `fn` and `async fn` alike.
/// - Every other parameter is an extractor, a `FromCall<Http>` type (`Path`, `Query`, `Json`,
///   `Form`, `Bytes`, `BodyStream`, `Multipart`, `Header`, `HeaderMap`, `LastEventId`, `Host`,
///   `HttpCx`, or `Option` or `Valid` around one), or a container type (`Dep`, `Ext`, ...).
/// - At most one parameter consumes the request body: `Json`, `Form`, `Bytes`, `BodyStream`,
///   `Multipart`, or `Option` or `Valid` around one. A second is a compile error naming both
///   parameters. A type alias consumes the body as the type it names.
/// - The return type is any `IntoReply<Http>` value, or a `Result` of one whose error converts
///   into `CallError` (a `Classify` error does) or into `BoxError`. An `impl Trait` return type
///   naming no lifetime and no `use<..>` gains `+ use<>`, the controller's type and const
///   parameters listed under a generic impl, so it does not capture `&self`.
///
/// # Extraction
///
/// The parameters are read in the order written, after every guard admits and inside the
/// interceptors, and the controller is resolved after them. The first parameter that fails ends
/// the call: the ones after it are not read and the method does not run. Its `ExtractError`
/// reaches the error handlers as the source of a `CallError`; unclaimed, it is answered as an
/// `application/problem+json` document: 400 for `Missing` and `Malformed`, 422 for `Mismatched`
/// and `Invalid`, 413 for `TooLarge`, 415 for `UnsupportedMediaType`, 500 for `BodyTaken` and
/// `HostMissing`, 499 for `Cancelled`. `Option<E>` is `None` where `E` fails with `Missing` or
/// `HostMissing`, and fails as `E` otherwise. For a body extractor it is `None` when the body is
/// empty, `Bytes`, `BodyStream` and `Multipart` included, though bare those three accept one.
///
/// # Checked when the server prepares
///
/// Each `Path<T>` parameter's `T` against the route's parameters, two handlers answering one method
/// on one pattern, two patterns that differ only in a parameter's name, whatever their methods, and
/// a `Host<T>` an embedding cannot supply: each is a startup error.
///
/// ```ignore
/// # // reason: a proc-macro crate cannot depend on the crates the expansion names
/// #[handlers]
/// impl UsersController {
///     #[ulo_http::options("/users")]
///     fn options(&self) -> WithHeaders<NoContent> {
///         WithHeaders::new(NoContent).header("allow", "GET, POST, OPTIONS")
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn options(attr: TokenStream, item: TokenStream) -> TokenStream {
    route::expand("OPTIONS", attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}
