//! `#[derive(Classify)]` and `#[derive(Validate)]`, the derives of `ulo-transport`'s `Classify` and
//! `Validate` traits.
//!
//! Nothing depends on this crate by name: `ulo-transport`, `ulo-http`, `ulo-rpc`, `ulo-ws` and
//! `ulo-grpc` each re-export both derives beside the trait of the same name, so
//! `use ulo_http::{Classify, Validate};` brings in trait and derive together. The generated impls
//! name the first of `ulo-transport`, `ulo-rpc`, `ulo-http`, `ulo-ws` and `ulo-grpc` that the
//! deriving crate's manifest lists, preferring `[dependencies]` over `[dev-dependencies]` and
//! following a renamed dependency, so a crate needs no dependency beyond the transport it already
//! uses. With none of them listed, the generated code names `ulo_transport` and the compiler
//! reports it missing at the derive.

#![warn(missing_docs)]

mod classify;
mod root;
mod validate;

use proc_macro::TokenStream;

/// `impl Classify` from `#[classify(<kind>)]`, the kind a snake-case `ErrorKind` variant:
/// `bad_request`, `unauthorized`, `forbidden`, `not_found`, `conflict`, `unprocessable`,
/// `too_many_requests`, `timeout`, `unavailable`, `unimplemented`, `internal`, `cancelled`.
///
/// On a struct, one `#[classify(..)]` on the type. On an enum, one on each variant, or one on the
/// enum as the default for variants that carry none, a variant's own winning. The helper attribute
/// is scoped to the derive, so it sits beside thiserror's `#[error]`.
///
/// The impl writes `classify` alone: `public_message` stays the error's `Display`, and `details`
/// stays empty. An error that needs either implements `Classify` by hand. Generic parameters are
/// copied onto the impl.
///
/// Compile errors, each spanned at its cause: a struct with no `#[classify]`, an enum variant left
/// with no kind, a word outside the list, a second `#[classify]` on one item, a union, and a type
/// that is not `std::error::Error + Send + Sync + 'static`, which names `ErrorBounds` and advises
/// deriving `Display` and `Error` through thiserror.
///
/// ```
/// use ulo_transport::{CallError, Classify, ErrorKind};
///
/// #[derive(Debug, thiserror::Error, Classify)]
/// #[classify(internal)]
/// pub enum UserError {
///     #[error("user not found")]
///     #[classify(not_found)]
///     NotFound,
///     #[error("email already registered")]
///     #[classify(conflict)]
///     Taken,
///     #[error("the user store failed")]
///     Store,
/// }
///
/// assert_eq!(UserError::Taken.classify(), ErrorKind::Conflict);
/// assert_eq!(UserError::Store.classify(), ErrorKind::Internal, "the enum's default");
/// assert_eq!(CallError::from(UserError::NotFound).message(), "user not found");
/// ```
#[proc_macro_derive(Classify, attributes(classify))]
pub fn derive_classify(input: TokenStream) -> TokenStream {
    classify::expand(input.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// `impl Validate` from `#[validate(..)]` on the fields of a struct with named fields.
///
/// The rules:
///
/// - `length(min = .., max = ..)`: on text, anything `AsRef<str>`, counted in characters; on a
///   collection whose borrowing iterator knows its length, counted in items. Bounds are `usize`.
/// - `email`: on anything `AsRef<str>`. A shape check: one `@`, a local part of 1 to 64 bytes with
///   no whitespace or control character, a domain of two or more dot-separated labels of letters,
///   digits and `-`, none starting or ending with `-`, 254 bytes in all. Letters and digits are
///   Unicode's alphabetic and numeric characters, so an internationalized domain such as
///   `user@exämple.com` passes as written, and so does a label holding `½`. Not the full RFC 5322
///   grammar.
/// - `range(min = .., max = ..)`: on a value compared with `>=` and `<=` against bounds of its own
///   type. A value no bound orders, a float's NaN, fails.
///
/// `length` and `email` check an `Option`'s value, and an `Option<Option<_>>`'s, the form a field
/// takes when absent and `null` are told apart; `None` at either layer passes, since a rule checks
/// a value and presence is the field's type. `range` reads the field as it is: on an `Option` the
/// bounds are compared with the `Option` itself, so `min = 1` fails to compile against an
/// `Option<u8>`.
///
/// Bounds are inclusive and either may be left out, not both. A bound is any expression,
/// evaluated once per check and written into the violation's description through `Display`.
/// Several rules go in one attribute or in several: `#[validate(length(max = 254), email)]`. A
/// field with no `#[validate]` is not checked.
///
/// Every failing rule is one `FieldViolation`, in field order, so a value is checked whole rather
/// than to its first failure. The violation names the field as the request does: serde's `rename`
/// (its `deserialize` side) or the container's `rename_all` when present, otherwise the field's
/// name. Descriptions: `length must be between 1 and 64`, `length must be at least 1`,
/// `must be at most 120`, `must be an email address`.
///
/// Compile errors: an enum, a union or a struct without named fields, an unknown rule, `email`
/// with arguments, `length` or `range` without parenthesised bounds or with neither bound, a bound
/// other than `min` or `max`, or one written twice.
///
/// ```
/// use ulo_transport::{FieldViolation, Validate};
///
/// #[derive(Validate)]
/// struct SignUp {
///     #[validate(length(min = 1, max = 64))]
///     display_name: String,
///     #[validate(length(max = 254), email)]
///     email: String,
///     #[validate(range(min = 13, max = 120))]
///     age: u8,
///     #[validate(length(max = 5))]
///     tags: Vec<String>,
/// }
///
/// let form = SignUp { display_name: "Ada".into(), email: "ada@".into(), age: 12, tags: vec![] };
/// assert_eq!(form.validate().unwrap_err(), [
///     FieldViolation::new("email", "must be an email address"),
///     FieldViolation::new("age", "must be between 13 and 120"),
/// ]);
/// ```
#[proc_macro_derive(Validate, attributes(validate))]
pub fn derive_validate(input: TokenStream) -> TokenStream {
    validate::expand(input.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}
