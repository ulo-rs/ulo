use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;

use crate::dependency::{FromContainer, Requirement};
use crate::error::LookupError;
use crate::key::Key;
use crate::resolver::Resolver;
use crate::scope::{AllowedIn, Scope};

/// The injection point reading every contribution to `T @ Q`, in collection order, from every
/// module in the application. It dereferences to `[Arc<T>]`; a collection nothing contributes to
/// is empty.
///
/// Contributions are written with [`ModuleDef::contribute`](crate::ModuleDef::contribute) and need
/// no export or import: every module's contributions are in every reader's `Many`. Collection
/// order is depth-first post-order over imports from the root, imports in the order written, then
/// declaration order inside a module.
///
/// Reading a `Many` constructs every contribution, one after another; the first that fails
/// fails the read. A transport walking a role collection reads it lazily through
/// [`Resolver::entries`] instead, so a later guard is never built when an earlier one refuses.
/// A single binding under the same key is refused at `wire()` as
/// [`WiringError::KindMix`](crate::WiringError::KindMix). [`Contribute`](crate::Contribute) has
/// an example.
pub struct Many<T: ?Sized, Q = ()> {
    items: Arc<[Arc<T>]>,
    _q: PhantomData<fn() -> Q>,
}

impl<T: ?Sized, Q> Many<T, Q> {
    pub(crate) fn from_items(items: Arc<[Arc<T>]>) -> Self {
        Many { items, _q: PhantomData }
    }

    /// The contributions in collection order.
    pub fn iter(&self) -> std::slice::Iter<'_, Arc<T>> {
        self.items.iter()
    }
}

impl<T: ?Sized, Q> Clone for Many<T, Q> {
    fn clone(&self) -> Self {
        Many { items: Arc::clone(&self.items), _q: PhantomData }
    }
}

/// Writes the collection's key, `Many<dyn Plugin>`, never its contributions.
impl<T: ?Sized + 'static, Q: 'static> fmt::Debug for Many<T, Q> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        super::dep::write_key(f, "Many", Key::of::<T, Q>())
    }
}

impl<T: ?Sized, Q> Deref for Many<T, Q> {
    type Target = [Arc<T>];

    fn deref(&self) -> &[Arc<T>] {
        &self.items
    }
}

impl<'a, T: ?Sized, Q> IntoIterator for &'a Many<T, Q> {
    type Item = &'a Arc<T>;
    type IntoIter = std::slice::Iter<'a, Arc<T>>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

impl<T: ?Sized + Send + Sync + 'static, Q: 'static> FromContainer for Many<T, Q> {
    fn describe(req: &mut Requirement) {
        req.many(Key::of::<T, Q>());
    }

    async fn from_container(r: &Resolver<'_>) -> Result<Self, LookupError> {
        r.many_qualified::<T, Q>().await
    }
}

impl<T: ?Sized, Q, S: Scope> AllowedIn<S> for Many<T, Q> {}
