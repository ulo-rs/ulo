use std::any::{Any, TypeId, type_name};
use std::collections::HashMap;
use std::sync::Arc;

use crate::dependency::Dependencies;

/// Typed per-module metadata that a transport reads, written through
/// [`ModuleDef::meta`](crate::ModuleDef::meta). `ulo-http` stores its pre-dispatch middleware and
/// its upgrade handlers this way.
///
/// A transport crate implements it on its configuration type, and an application writes the
/// value through `m.meta::<T>()`. The module's first write builds the value,
/// `m.meta::<T>()` from `Default` and `m.meta_with(init)` from `init`, and every write configures
/// it in place. The transport reads the value back through
/// [`ModuleRef::meta`](crate::ModuleRef::meta) or the module a handler belongs to.
///
/// A lazily loaded module that writes any metadata is refused with `LoadRefusal::Middleware`:
/// transports read it when they bind.
///
/// ```
/// use ulo::{Dep, Dependencies, Meta};
/// # struct RequestLogger;
///
/// #[derive(Default)]
/// struct Middleware {
///     names: Vec<&'static str>,
///     declare: Vec<fn(&mut Dependencies)>,
/// }
///
/// impl Middleware {
///     fn apply_logger(&mut self) -> &mut Self {
///         self.names.push("logger");
///         self.declare.push(|d| { d.add::<Dep<RequestLogger>>(); });
///         self
///     }
/// }
///
/// impl Meta for Middleware {
///     fn dependencies(&self, d: &mut Dependencies) {
///         for declare in &self.declare {
///             declare(d);
///         }
///     }
/// }
/// ```
pub trait Meta: Send + Sync + 'static {
    /// Declares the bindings the value resolves later, such as the middleware types it names.
    /// `wire()` checks each against the visibility of the module that wrote the value, and
    /// refuses one that reads execution data, since the value is read outside any execution.
    /// Called once, at `wire()`, on the value as the module left it. Declares nothing by default.
    fn dependencies(&self, _d: &mut Dependencies) {}
}

/// The metadata values one module wrote, by type. Frozen into an `Arc` per value with the graph.
#[derive(Default)]
pub(crate) struct MetaMap {
    pub(crate) values: HashMap<TypeId, MetaEntry>,
}

pub(crate) struct MetaEntry {
    pub(crate) value: Box<dyn Any + Send + Sync>,
    /// `T::dependencies` over the value as written, captured at freeze.
    pub(crate) dependencies: fn(&(dyn Any + Send + Sync), &mut Dependencies),
    /// `type_name::<T>()`, for a wiring error naming the metadata whose dependency is missing.
    pub(crate) name: &'static str,
}

impl MetaMap {
    pub(crate) fn get_or_insert_with<T: Meta>(&mut self, init: impl FnOnce() -> T) -> &mut T {
        let entry = self.values.entry(TypeId::of::<T>()).or_insert_with(|| MetaEntry {
            value: Box::new(init()),
            dependencies: meta_dependencies::<T>,
            name: type_name::<T>(),
        });
        entry.value.downcast_mut::<T>().expect("a metadata value is stored under its own TypeId")
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

fn meta_dependencies<T: Meta>(value: &(dyn Any + Send + Sync), d: &mut Dependencies) {
    if let Some(value) = value.downcast_ref::<T>() {
        value.dependencies(d);
    }
}

/// The frozen form a `ModuleRef` and a mounted handler read.
pub(crate) type FrozenMeta = HashMap<TypeId, Arc<dyn Any + Send + Sync>>;
