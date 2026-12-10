//! The per-execution typed bag ([`Extensions`]) and the transport-seeded inputs (`Seeded`).

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::binding::{Instance, downcast_instance, instance_of};

/// The typed per-execution bag a guard or middleware writes and a handler or an
/// execution-scoped service reads as [`Ext<T>`](crate::Ext). Written through a shared reference,
/// so every clone of a transport's `Cx` writes the same bag.
///
/// One value per type: a second `insert` of a type replaces the first. Reached through
/// [`Execution::extensions`](crate::Execution::extensions) and
/// [`ExecutionRef::extensions`](crate::ExecutionRef::extensions); it lives as long as the
/// execution's shared state, so a handle kept past the execution's end still reads it.
/// Each call takes a lock held only for the map operation and never across an await.
///
/// ```
/// use ulo::Extensions;
///
/// struct UserId(u64);
///
/// let ext = Extensions::default();
/// ext.insert(UserId(7));
/// assert_eq!(ext.get::<UserId>().map(|id| id.0), Some(7));
/// assert!(ext.remove::<UserId>().is_some());
/// assert!(!ext.contains::<UserId>());
/// ```
#[derive(Default)]
pub struct Extensions {
    map: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl Extensions {
    /// Stores `value`, replacing any earlier value of the same type.
    pub fn insert<T: Send + Sync + 'static>(&self, value: T) {
        self.map().insert(TypeId::of::<T>(), Arc::new(value));
    }

    /// The value of type `T`, shared: the bag keeps its own `Arc`. `None` when none was
    /// inserted.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        let value = self.map().get(&TypeId::of::<T>()).cloned()?;
        value.downcast::<T>().ok()
    }

    /// Whether a value of type `T` is in the bag.
    pub fn contains<T: Send + Sync + 'static>(&self) -> bool {
        self.map().contains_key(&TypeId::of::<T>())
    }

    /// Takes the value of type `T` out of the bag; a later `Ext<T>` read fails with
    /// `LookupError::NotFound`. An `Ext<T>` read before the removal keeps its value.
    pub fn remove<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        let value = self.map().remove(&TypeId::of::<T>())?;
        value.downcast::<T>().ok()
    }

    fn map(&self) -> MutexGuard<'_, HashMap<TypeId, Arc<dyn Any + Send + Sync>>> {
        self.map.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The execution inputs a transport seeded, by type. Read as `Dep<T>` through the input's key.
///
/// Each input is held as an [`Instance`], the form every stored value takes, so a lookup by an
/// erased key reads it with `downcast_instance` like any binding's instance.
#[derive(Default)]
pub(crate) struct Seeded {
    map: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl Seeded {
    pub(crate) fn insert<T: Send + Sync + 'static>(&self, value: T) {
        self.map().insert(TypeId::of::<T>(), instance_of(Arc::new(value)));
    }

    pub(crate) fn get<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        let instance: Instance = self.map().get(&TypeId::of::<T>()).cloned()?;
        downcast_instance::<T>(&instance)
    }

    /// The input under `ty` erased, for a lookup by key: an [`Instance`] wrapping the `Arc<T>`.
    pub(crate) fn get_erased(&self, ty: TypeId) -> Option<Arc<dyn Any + Send + Sync>> {
        self.map().get(&ty).cloned()
    }

    fn map(&self) -> MutexGuard<'_, HashMap<TypeId, Arc<dyn Any + Send + Sync>>> {
        self.map.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
