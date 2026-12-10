use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use crate::dependency::{FromContainer, Requirement};
use crate::error::LookupError;
use crate::key::Key;
use crate::resolver::Resolver;
use crate::scope::{AllowedIn, Auto, PerExecution, Transient};

/// The injection point reading per-execution data: the extension `T` a guard or middleware wrote
/// earlier in this execution through [`Extensions::insert`](crate::Extensions::insert). It
/// dereferences to `T`.
///
/// Needs an execution: a type declared `#[injectable(singleton)]` cannot have an `Ext` field,
/// which fails to compile, and an `Auto` provider reading one is refused at `wire()`. Declare the
/// reader `#[injectable(execution)]`; an `Auto` controller or enhancer reading one is built per
/// call.
///
/// An extension nothing has written fails with `LookupError::NotFound`; `Option<Ext<T>>` reads
/// it as `None`. A per-execution binding keeps a failed build for the rest of its execution, so
/// one that reads an extension before the middleware has inserted it fails until that execution
/// ends.
///
/// ```
/// use ulo::{Ext, injectable};
///
/// struct CurrentUser {
///     id: u64,
/// }
///
/// #[injectable(execution)]
/// struct AuditLog {
///     user: Ext<CurrentUser>,
/// }
///
/// impl AuditLog {
///     fn record(&self, action: &str) -> String {
///         format!("user {} did {action}", self.user.id)
///     }
/// }
/// ```
pub struct Ext<T>(Arc<T>);

impl<T> Ext<T> {
    pub(crate) fn from_arc(inner: Arc<T>) -> Self {
        Ext(inner)
    }
}

impl<T> Clone for Ext<T> {
    fn clone(&self) -> Self {
        Ext(Arc::clone(&self.0))
    }
}

/// Writes the extension's type, `Ext<RequestId>`, never its value.
impl<T: 'static> fmt::Debug for Ext<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        super::dep::write_key(f, "Ext", Key::of::<T, ()>())
    }
}

impl<T> Deref for Ext<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Send + Sync + 'static> FromContainer for Ext<T> {
    fn describe(req: &mut Requirement) {
        req.ext::<T>();
    }

    async fn from_container(r: &Resolver<'_>) -> Result<Self, LookupError> {
        r.ext::<T>()
    }
}

impl<T> AllowedIn<PerExecution> for Ext<T> {}
impl<T> AllowedIn<Transient> for Ext<T> {}
impl<T> AllowedIn<Auto> for Ext<T> {}
