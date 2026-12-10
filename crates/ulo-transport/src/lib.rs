//! The transport-neutral half of every `ulo` transport: how a handler parameter is built from a
//! call, how a handler's answer becomes a reply, the one error model every transport renders, and
//! the runtime-free kit a transport, link or host is built from. Each transport says only how
//! these look on its wire.
//!
//! An application seldom names this crate: `ulo-http`, `ulo-rpc`, `ulo-ws` and `ulo-grpc` each
//! re-export what a handler writes from it ([`CallError`], [`ErrorKind`], [`Classify`],
//! [`Valid`], [`Validate`] and the two derives). A crate that writes a transport, an extractor, a
//! link or a host depends on it directly:
//!
//! ```toml
//! [dependencies]
//! ulo-transport = "=0.1.0-alpha.3"
//! ```
//!
//! A pre-release is pinned with `=`: Cargo takes a later pre-release of the same version for a
//! requirement on an earlier one, and a pre-release may break the API.
//!
//! # Cargo features
//!
//! - `validator`: the `validator_bridge` module, which reads rules written for the `validator`
//!   crate as [`FieldViolation`]s. Off by default.
//!
//! # Where to start
//!
//! - Errors: a domain error derives [`Classify`] and converts into a [`CallError`] with `?`;
//!   [`CallError::from_boxed`] maps any boxed error to a kind; [`Details`] carries typed detail.
//! - Parameters: a transport implements [`FromCall`] for its extractors and fails with an
//!   [`ExtractError`]; [`decode_json`] and [`DecodeFailure`] decode a body without echoing it;
//!   [`Valid`] validates any extractor whose value implements [`Validate`].
//! - Replies: a transport implements [`IntoReply`] for what its handlers may return.
//! - Serving: [`Admission`] sheds load over an in-flight bound, [`Count`] spells that bound,
//!   [`span::call`] opens the call's span, [`Tracked`] reports how a streamed reply ended,
//!   [`TaskSet`] and [`Turns`] own the tasks a server spawns, [`prepare`] builds a server's
//!   configuration refusal, and [`CUT_GRACE`] bounds how long a link's connection outlives `close`.
//! - Links and hosts: [`sync::ordered`] and [`sync::Watch`], which need no runtime.
//!
//! A transport's `Cx` implements `AsRef<ExecutionRef>`, which is how the impls here, [`Injected`]
//! among them, reach the call's execution.
//!
//! ```
//! use ulo_transport::{CallError, Classify, ErrorKind};
//!
//! #[derive(Debug, Classify)]
//! #[classify(not_found)]
//! struct NoSuchTenant;
//! # impl std::fmt::Display for NoSuchTenant {
//! #     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("no such tenant") }
//! # }
//! # impl std::error::Error for NoSuchTenant {}
//!
//! fn tenant(name: &str) -> Result<u32, CallError> {
//!     match name {
//!         "acme" => Ok(7),
//!         _ => Err(NoSuchTenant)?,
//!     }
//! }
//!
//! let error = tenant("globex").unwrap_err();
//! assert_eq!(error.kind(), ErrorKind::NotFound);
//! assert_eq!(error.message(), "no such tenant");
//! assert!(error.source_as::<NoSuchTenant>().is_some());
//! ```

#![warn(missing_docs)]

mod admission;
mod count;
mod decode;
mod details;
mod error;
mod extract;
mod grace;
mod reply;
mod task_set;
mod tracked;
mod turns;
mod validate;

/// The JSON a [`Detail::Json`] carries, `serde_json`'s own type, re-exported so code building one
/// needs no `serde_json` dependency of its own.
pub mod json {
    #[doc(no_inline)]
    pub use serde_json::Value;
}
pub mod prepare;
pub mod span;
pub mod sync;

#[doc(hidden)]
pub mod __private;

/// What the code `#[derive(Classify)]` and `#[derive(Validate)]` generate calls. `ulo-http`,
/// `ulo-rpc`, `ulo-ws` and `ulo-grpc` re-export it under the same name, so the generated code
/// reaches it through whichever of them the deriving crate depends on. Not part of the public API.
#[doc(hidden)]
pub mod __derive {
    pub use crate::ErrorBounds;
    pub use crate::__private::{classify, validate};
}

pub use admission::{Admission, ConnectionAdmission, Permit, SHED_LOG_INTERVAL, ShedLog};
pub use count::Count;
pub use decode::{DecodeFailure, Misfit, ParsedValue, decode_json};
pub use details::{Detail, Details, FieldViolation, Link};
pub use error::{CallError, Classify, ErrorBounds, ErrorKind, SHUTDOWN_MESSAGE};
pub use extract::{ExtractError, FromCall, Injected, ParamNotes};
pub use grace::CUT_GRACE;
pub use reply::{IntoReply, IntoReplyError};
pub use task_set::TaskSet;
pub use tracked::Tracked;
pub use turns::{Turn, Turns};
pub use ulo::{MetaTier, Metadata};
pub use ulo_transport_macros::{Classify, Validate};
pub use validate::{Valid, Validate};

#[cfg(feature = "validator")]
pub use validate::validator_bridge;
