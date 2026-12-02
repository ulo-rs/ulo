//! The transport-neutral half of every `ulo` transport (transports DESIGN §1, §2): how a handler
//! parameter is built from a call ([`FromCall`]), how a handler's answer becomes a reply
//! ([`IntoReply`]), the one error model ([`CallError`], [`ErrorKind`], [`Classify`], [`Details`]),
//! extraction failures ([`ExtractError`]) and decode failures described without their input
//! ([`decode_json`], [`Misfit`]), declarative validation ([`Valid`], [`Validate`]),
//! declared metadata ([`Metadata`]), load shedding ([`Admission`]), the count a server setting
//! bounds ([`Count`]), call spans ([`span`]), stream-end tracking ([`Tracked`]), the tasks a
//! server spawns ([`TaskSet`]), how long a link's connection outlives `close` ([`CUT_GRACE`]), the one way a server builds its `prepare` failure
//! ([`prepare`]), and the runtime-free primitives a link or host is built from ([`sync`]).
//!
//! Each transport says only how these look on its wire. A transport's `Cx` implements
//! `AsRef<ExecutionRef>`, which is how the impls here reach the call's execution.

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

/// What `#[derive(Classify)]` and `#[derive(Validate)]` call, under the same name in every crate
/// that re-exports the derives, so the generated code reaches it through whichever one the
/// deriving crate depends on.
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
