//! A handler's answer, converted per transport: [`IntoReply`] and its failure, [`IntoReplyError`].

use std::borrow::Cow;
use std::error::Error;
use std::fmt;

use ulo::{BoxError, Transport};

use crate::details::Details;
use crate::error::{Classify, ErrorKind};

/// A handler's answer on transport `T`: `()`, a value, a stream.
///
/// `IntoReply` is the value side. A handler returning a `Result` has its `Ok` converted through
/// this trait and its `Err` sent to the error handlers, whatever the return type is spelled as,
/// an alias of `Result` included: a `CallError`, a [`Classify`] error and any `Into<BoxError>`
/// error are all accepted. The handler attribute generates that dispatch; a transport writes only
/// the value side.
///
/// A transport implements it for its reply types: `Json<T>`, `Sse<S>`, a protobuf message, a
/// stream, and so on.
///
/// ```
/// use ulo::Transport;
/// use ulo_transport::{IntoReply, IntoReplyError};
///
/// struct Demo;
/// impl Transport for Demo {
///     const KEY: &'static str = "demo";
///     type Cx = ();
///     type Reply = Vec<u8>;
/// }
///
/// /// A reply written as UTF-8 text.
/// struct Text(String);
///
/// impl IntoReply<Demo> for Text {
///     fn into_reply(self, _cx: &()) -> Result<Vec<u8>, IntoReplyError> {
///         Ok(self.0.into_bytes())
///     }
/// }
///
/// assert_eq!(Text("hi".into()).into_reply(&()).unwrap(), b"hi");
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot answer a `{T}` call",
    note = "a transport implements `IntoReply` for the replies its wire can carry"
)]
pub trait IntoReply<T: Transport>: Send + 'static {
    /// The transport's reply for this value, built while the call's `cx` is live.
    ///
    /// # Errors
    ///
    /// An [`IntoReplyError`] when the value cannot be encoded, which reaches the error handlers
    /// as an `Internal` `CallError` with its message withheld.
    fn into_reply(self, cx: &T::Cx) -> Result<T::Reply, IntoReplyError>;
}

/// The conversion's own failure: a serializer refusing a value, for example. Classified
/// `Internal`, with the cause kept as its source and the caller reading `internal error`.
pub struct IntoReplyError {
    source: BoxError,
    details: Details,
}

const _: () = assert!(size_of::<IntoReplyError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl IntoReplyError {
    /// A failure caused by `source`, which the caller never reads.
    pub fn new(source: impl Into<BoxError>) -> Self {
        IntoReplyError { source: source.into(), details: Details::default() }
    }

    /// The same error with `details` for the caller to read beside the withheld message: a
    /// transport's reason for a refusal the caller can act on.
    pub fn with_details(mut self, details: Details) -> Self {
        self.details = details;
        self
    }
}

impl fmt::Display for IntoReplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the reply could not be encoded: {}", self.source)
    }
}

impl fmt::Debug for IntoReplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IntoReplyError").field("source", &self.source).field("details", &self.details).finish()
    }
}

impl Error for IntoReplyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&*self.source as &(dyn Error + 'static))
    }
}

/// `Internal`, with the cause withheld from the caller.
impl Classify for IntoReplyError {
    fn classify(&self) -> ErrorKind {
        ErrorKind::Internal
    }

    fn public_message(&self) -> Cow<'_, str> {
        Cow::Borrowed("internal error")
    }

    fn details(&self) -> Details {
        self.details.clone()
    }
}
