//! A plain library of `syn` functions every transport's attribute macro calls, and `#[handlers]`
//! with them: parameter analysis, the body-consumer check, the reply probe, the `use<>` rewrite on
//! streaming returns, the `__handler` protocol, key and shared-value emission, the `#[meta]`
//! transport probe (X24), and the `cfg` gates `#[handlers]` copies from a handler (transports
//! DESIGN §1). Not a proc-macro crate, so a
//! user-written transport's macro crate depends on it as the shipped ones do. The code it writes
//! names doc-hidden items of `ulo` and of the transport crate; that protocol is versioned with
//! the workspace, any release may change it, and it carries no stability promise before 0.1.0.
//!
//! A transport attribute's expansion, in order:
//! 1. [`protocol::take_handler_attr`] removes and parses the `__handler` tokens `#[handlers]`
//!    appended; their absence means the attribute sits outside a `#[handlers]` impl.
//! 2. [`params::analyze`] reads the receiver and the parameters.
//! 3. [`reply::rewrite_opaque_returns`] appends `+ use<>` to the return position's opaque types.
//! 4. The transport builds its handler value around [`emit::call_closure`], and
//!    [`emit::MountFn::emit`] writes the three items the protocol owes.
//! 5. [`restore::restore_attrs`] puts the input's own attribute groups back into the expansion.

pub mod body;
pub mod cfg;
pub mod emit;
pub mod keys;
pub mod params;
pub mod paths;
pub mod protocol;
pub mod reply;
pub mod restore;
pub mod shared;
pub mod util;

pub use paths::Paths;
