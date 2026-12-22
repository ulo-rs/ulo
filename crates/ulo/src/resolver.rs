use std::any::{TypeId, type_name};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::app::shared::AppShared;
use crate::binding::{Coercion, Instance, Recipe, downcast_instance};
use crate::dependency::{Dep, Ext, Many, Read, ReadKind};
use crate::error::{FailureReason, LookupError, LookupKind, Permanent, UndeclaredRead};
use crate::error::UndeclaredWhat;
use crate::redact::redact;
use crate::execution::{ExecShared, ExecutionRef};
use crate::graph::{BindingId, Graph, ModuleId, Visible};
use crate::key::{BindingKind, Key, KeyName};
use crate::module::handle::ModuleRef;
use crate::type_name::TypeName;

/// The view an injection point reads through: the graph, the module whose visibility applies,
/// and the current execution when there is one.
///
/// The core hands one to [`Construct::construct`](crate::Construct::construct) and
/// [`FromContainer::from_container`](crate::FromContainer::from_container); nothing outside the
/// crate builds one. A binding is always built against its own module's resolver, so a read sees
/// what that module sees, whoever asked for the binding.
///
/// `Resolver` is `Sync`, which is what lets those two hold it across an await and still return
/// `Send` futures.
///
/// # Errors
///
/// Every read answers a [`LookupError`]:
///
/// - `NotFound` for a key the module does not see, an extension nobody inserted, or an input the
///   execution was not seeded with; `Ambiguous` for a key two sources export to it.
/// - `WrongKind` for a single read of a collection key or the reverse, `WrongType` for a type the
///   key does not hold.
/// - `ExecutionRequired` for execution data read with no execution, `ExecutionEnded` once it has
///   ended.
/// - `NotReady`, `Reentrant` and `Closed` from the binding's state, and `Construct` when building
///   it fails.
///
/// While a `Construct` type's `construct` runs, a read of a key, a collection, an extension type
/// or the execution its `dependencies` did not declare fails with `Construct` holding a
/// `Permanent` [`UndeclaredRead`], and the construction fails with it even
/// when the body discards the error.
pub struct Resolver<'a> {
    pub(crate) app: &'a Arc<AppShared>,
    /// A snapshot: `load` swaps the app's graph for an extended one and never mutates this one.
    pub(crate) graph: Arc<Graph>,
    pub(crate) module: ModuleId,
    pub(crate) exec: Option<&'a Arc<ExecShared>>,
    pub(crate) purpose: Purpose,
    /// Set while a hand-written or generated `Construct::construct` runs: the keys its
    /// `dependencies` declared. A read outside them is refused (see [`Reading`]).
    reading: OnceLock<Arc<Reading>>,
    /// The first undeclared read made through this resolver, kept so a body that swallows the
    /// refusal still fails its construction. A `OnceLock` rather than a `Mutex`: every
    /// construction pays for the slot whether or not a read goes wrong.
    violation: OnceLock<UndeclaredRead>,
    /// The construction this resolver reads for and the ones that started it, carried into the
    /// `ModuleRef` and `ExecutionRef` it hands out, so a read through either that comes back to a
    /// binding still being built is refused rather than waiting on itself or recursing.
    pub(crate) building: Option<Arc<Building>>,
}

/// One per-execution or transient construction under way, linked to the construction whose read
/// started it. A link is active until its construction ends; a handle kept past that carries an
/// inactive link, which refuses nothing.
pub(crate) struct Building {
    id: BindingId,
    key: KeyName,
    parent: Option<Arc<Building>>,
    active: AtomicBool,
}

impl Building {
    /// A link for `id`'s construction, started by a read for `parent`, active until the guard
    /// drops.
    pub(crate) fn start(id: BindingId, key: KeyName, parent: Option<Arc<Building>>) -> BuildingGuard {
        BuildingGuard(Arc::new(Building { id, key, parent, active: AtomicBool::new(true) }))
    }
}

/// Ends a construction's link when the construction ends, by return, failure or drop.
pub(crate) struct BuildingGuard(Arc<Building>);

impl BuildingGuard {
    pub(crate) fn link(&self) -> Arc<Building> {
        Arc::clone(&self.0)
    }
}

impl Drop for BuildingGuard {
    fn drop(&mut self) {
        self.0.active.store(false, Ordering::Release);
    }
}

/// The refusal of a read of `id` made while `id` is being built further up `chain`:
/// `LookupError::Reentrant` naming it and the innermost construction still under way, the one
/// that read it back. `None` when no active link builds `id`.
pub(crate) fn reentrant(chain: Option<&Arc<Building>>, id: BindingId, key: KeyName) -> Option<LookupError> {
    let mut reader = None;
    let mut link = chain;
    while let Some(current) = link {
        if current.active.load(Ordering::Acquire) {
            let innermost = *reader.get_or_insert(current.key);
            if current.id == id {
                return Some(LookupError::Reentrant { key, reader: Box::new(innermost) });
            }
        }
        link = current.parent.as_ref();
    }
    None
}

/// What one `Construct` type declared, held by its erased constructor and checked on every read
/// made while that type's `construct` runs.
///
/// The check is a scan of a short slice of `Copy` keys, made once per read. It rides on the
/// resolver the constructor is handed rather than a task-local or a parameter, because the
/// resolver is the one value every read already goes through and a nested construction gets its
/// own.
pub(crate) struct Reading {
    reader: Key,
    declared: Vec<Read>,
}

impl Reading {
    pub(crate) fn of<T: crate::construct::Construct>() -> Self {
        let mut d = crate::dependency::Dependencies::default();
        T::dependencies(&mut d);
        let declared = d.list.iter().flat_map(|record| record.requirement.reads.iter().copied()).collect();
        Reading { reader: Key::of::<T, ()>(), declared }
    }

    fn declares(&self, wanted: Wanted) -> bool {
        self.declared.iter().any(|read| match (read.kind, wanted) {
            (ReadKind::Single(a), Wanted::Single(b)) | (ReadKind::Collection(a), Wanted::Collection(b)) => a == b,
            (ReadKind::Extension(a), Wanted::Extension(b)) => a == b.id(),
            (ReadKind::Execution, Wanted::Execution) => true,
            _ => false,
        })
    }
}

#[derive(Clone, Copy)]
enum Wanted {
    Single(Key),
    Collection(Key),
    Extension(TypeName),
    Execution,
}

/// Who is reading. The lifecycle runner reads the bindings its own hooks name while the app is
/// Destroying, where every other singleton lookup answers `LookupError::Closed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Lookup,
    Lifecycle,
}

impl<'a> Resolver<'a> {
    pub(crate) fn new(
        app: &'a Arc<AppShared>,
        module: ModuleId,
        exec: Option<&'a Arc<ExecShared>>,
        purpose: Purpose,
    ) -> Self {
        Resolver { app, graph: app.graph(), module, exec, purpose, reading: OnceLock::new(), violation: OnceLock::new(), building: None }
    }

    /// The same view reading for the construction `link` names.
    pub(crate) fn within(mut self, link: Option<Arc<Building>>) -> Resolver<'a> {
        self.building = link;
        self
    }

    /// The same view with another module's visibility: a binding is always constructed against
    /// its origin module.
    pub(crate) fn in_module(&self, module: ModuleId) -> Resolver<'a> {
        Resolver {
            app: self.app,
            graph: Arc::clone(&self.graph),
            module,
            exec: self.exec,
            purpose: self.purpose,
            reading: OnceLock::new(),
            violation: OnceLock::new(),
            building: self.building.clone(),
        }
    }

    /// The same view outside any execution, where a read of execution data answers
    /// `ExecutionRequired`.
    pub(crate) fn without_execution(&self) -> Resolver<'a> {
        Resolver {
            app: self.app,
            graph: Arc::clone(&self.graph),
            module: self.module,
            exec: None,
            purpose: self.purpose,
            reading: self.reading.clone(),
            violation: OnceLock::new(),
            building: self.building.clone(),
        }
    }

    /// Checks every read made through this resolver against `reading`: what an erased
    /// `Construct` runs its `construct` against. Hands `reading` back when the resolver already
    /// carries one, which means it is serving another construction.
    pub(crate) fn arm(&self, reading: Arc<Reading>) -> Result<(), Arc<Reading>> {
        self.reading.set(reading)
    }

    /// The refusal recorded by this resolver, if a read went undeclared.
    pub(crate) fn take_violation(&self) -> Option<UndeclaredRead> {
        self.violation.get().cloned()
    }

    fn declared(&self, wanted: Wanted) -> Result<(), LookupError> {
        let Some(reading) = self.reading.get() else { return Ok(()) };
        if reading.declares(wanted) {
            return Ok(());
        }
        let what = match wanted {
            Wanted::Single(key) => UndeclaredWhat::Key(key.name(BindingKind::Single)),
            Wanted::Collection(key) => UndeclaredWhat::Key(key.name(BindingKind::Collection)),
            Wanted::Extension(name) => UndeclaredWhat::Extension(name),
            Wanted::Execution => UndeclaredWhat::Execution,
        };
        let refusal = UndeclaredRead::new(reading.reader.type_name(), what);
        let _ = self.violation.set(refusal.clone());
        let error = redact(&self.graph.secrets, Box::new(Permanent::new(refusal)));
        Err(LookupError::Construct { key: reading.reader.name(BindingKind::Single), reason: Box::new(FailureReason::Errored(error)) })
    }

    /// An instance of one binding in this resolver's context: the stored singleton, the
    /// execution's cached instance, or a fresh transient. `AppShared::obtain` holds the logic,
    /// since the stores and the phase it checks belong to the app.
    pub(crate) async fn instance(&self, id: BindingId) -> Result<Instance, LookupError> {
        self.app.obtain(self, id).await
    }

    /// The single binding `T @ ()` visible from this module, or the execution input under that
    /// key. A per-execution binding is built once per execution and a transient one on every
    /// read.
    ///
    /// # Errors
    ///
    /// A [`LookupError`], by the list on [`Resolver`]: `NotFound` or `Ambiguous` for the key,
    /// `WrongKind` for a collection key, `ExecutionRequired` for an execution-scoped binding with
    /// no execution, and `Construct` when building the binding fails.
    pub async fn dep<T: ?Sized + Send + Sync + 'static>(&self) -> Result<Dep<T>, LookupError> {
        self.dep_qualified::<T, ()>().await
    }

    /// The single binding `T @ Q`, as [`dep`](Self::dep) reads `T @ ()`. A separate method
    /// because a function's type parameters take no defaults, and `dep::<PgPool>()` reads the
    /// unqualified key.
    pub async fn dep_qualified<T: ?Sized + Send + Sync + 'static, Q: 'static>(&self) -> Result<Dep<T, Q>, LookupError> {
        self.single::<T>(Key::of::<T, Q>()).await.map(Dep::from_arc)
    }

    /// Every contribution to `T`, constructed now, one after another in collection order. The
    /// first construction that fails fails the read, and no later contribution is started.
    ///
    /// # Errors
    ///
    /// The [`LookupError`] of the first contribution that fails to build, or `WrongKind` when this
    /// module sees a single binding or an input under the key and nothing contributes to it.
    pub async fn many<T: ?Sized + Send + Sync + 'static>(&self) -> Result<Many<T>, LookupError> {
        self.many_qualified::<T, ()>().await
    }

    /// Every contribution to `T @ Q`, as [`many`](Self::many) reads `T @ ()`.
    pub async fn many_qualified<T: ?Sized + Send + Sync + 'static, Q: 'static>(&self) -> Result<Many<T, Q>, LookupError> {
        let key = Key::of::<T, Q>();
        self.declared(Wanted::Collection(key))?;
        let ids = self.contributions(key)?;
        let mut items = Vec::with_capacity(ids.len());
        // In order, one at a time: after a failure no later contribution has started.
        for &id in ids.iter() {
            let instance = self.instance(id).await?;
            let item = self.widen::<T>(id, &instance).ok_or_else(|| wrong_type::<T>(key, BindingKind::Collection))?;
            items.push(item);
        }
        Ok(Many::from_items(items.into()))
    }

    /// One unresolved entry per contribution to the unqualified collection `T`, in collection
    /// order. Each entry is built only when its [`Entry::resolve`] is awaited, which is how a
    /// transport walks a guard collection without building the guards after a refusal.
    ///
    /// # Errors
    ///
    /// `WrongKind` when this module sees a single binding or an input under the key and nothing
    /// contributes to it, and the undeclared-read refusal inside a `construct`. A collection nothing
    /// contributes to answers an empty iterator.
    pub fn entries<T: ?Sized + Send + Sync + 'static>(&self) -> Result<Entries<'_, T>, LookupError> {
        self.entries_qualified::<T, ()>()
    }

    /// One unresolved entry per contribution to the collection `T @ Q`, as
    /// [`entries`](Self::entries) walks `T @ ()`: the lazy counterpart of
    /// [`many_qualified`](Self::many_qualified), declared as a `Many<T, Q>` read.
    ///
    /// # Errors
    ///
    /// As [`entries`](Self::entries).
    pub fn entries_qualified<T: ?Sized + Send + Sync + 'static, Q: 'static>(&self) -> Result<Entries<'_, T>, LookupError> {
        let key = Key::of::<T, Q>();
        self.declared(Wanted::Collection(key))?;
        let ids = self.contributions(key)?;
        Ok(Entries { resolver: self, key, ids, next: 0, _t: PhantomData })
    }

    /// The extension `T` of the current execution, as a guard or middleware inserted it.
    ///
    /// # Errors
    ///
    /// `ExecutionRequired` with no execution, `ExecutionEnded` after it, `NotFound` with
    /// [`LookupKind::Extension`] when nothing inserted a `T`.
    pub fn ext<T: Send + Sync + 'static>(&self) -> Result<Ext<T>, LookupError> {
        let key = Key::of::<T, ()>();
        self.declared(Wanted::Extension(TypeName::of::<T>()))?;
        let exec = self.exec_for(key)?;
        exec.extensions.get::<T>().map(Ext::from_arc).ok_or_else(|| not_found(key, LookupKind::Extension))
    }

    /// The execution input `T`, as the transport seeded it, read without the visibility table.
    ///
    /// # Errors
    ///
    /// `ExecutionRequired` with no execution, `ExecutionEnded` after it. An execution that was not
    /// seeded with it, a standalone one included, answers `NotFound` with [`LookupKind::Input`].
    pub fn input<T: Send + Sync + 'static>(&self) -> Result<Dep<T>, LookupError> {
        let key = Key::of::<T, ()>();
        self.declared(Wanted::Single(key))?;
        let exec = self.exec_for(key)?;
        exec.inputs.get::<T>().map(Dep::from_arc).ok_or_else(|| not_found(key, LookupKind::Input))
    }

    /// A handle to the module this resolver reads for, carrying the current execution when there
    /// is one. Its reads are runtime lookups: they need no declaration and are not checked by
    /// `wire()`.
    pub fn module(&self) -> ModuleRef {
        let exec = self.exec.map(|shared| ExecutionRef { shared: Arc::clone(shared), building: self.building.clone() });
        let mut handle = ModuleRef::new(Arc::clone(self.app), self.module, exec);
        handle.building = self.building.clone();
        handle
    }

    /// A handle to the current execution: its cancellation, deadline and extensions.
    ///
    /// # Errors
    ///
    /// `ExecutionRequired` with no execution, `ExecutionEnded` after it.
    pub fn execution(&self) -> Result<ExecutionRef, LookupError> {
        self.declared(Wanted::Execution)?;
        let shared = self.exec_for(Key::of::<ExecutionRef, ()>())?;
        Ok(ExecutionRef { shared: Arc::clone(shared), building: self.building.clone() })
    }

    /// The binding under an erased `key`, asked for as `T`. The one lookup that can ask for a
    /// `T` the key does not hold, answered with `LookupError::WrongType` before anything is built.
    /// `T` must be the key's own type: a key reached through `also_as` is asked for under that
    /// key. A key this module does not see answers `NotFound` before the type is compared.
    ///
    /// # Errors
    ///
    /// As [`dep`](Self::dep), and `WrongType` for a `T` other than the key's type.
    pub async fn by_key<T: ?Sized + Send + Sync + 'static>(&self, key: Key) -> Result<Arc<T>, LookupError> {
        self.single::<T>(key).await
    }

    /// The single binding or input under `key`, as `T`. The key is located and its type checked
    /// before anything is built, so a wrong `T` constructs nothing.
    async fn single<T: ?Sized + Send + Sync + 'static>(&self, key: Key) -> Result<Arc<T>, LookupError> {
        self.declared(Wanted::Single(key))?;
        let found = self.locate(key)?;
        if key.type_id() != TypeId::of::<T>() {
            return Err(wrong_type::<T>(key, BindingKind::Single));
        }
        match found {
            Found::Binding(id) => {
                let instance = self.instance(id).await?;
                self.widen::<T>(id, &instance).ok_or_else(|| wrong_type::<T>(key, BindingKind::Single))
            }
            Found::Input(input) => self.seeded::<T>(input),
        }
    }

    /// What `key` names in this module's visibility table. A collection key read as a single is
    /// `WrongKind`. A key with several sources fails any read of it at `wire()`, but a
    /// runtime lookup in a module other than the root can still meet one; it answers
    /// `Ambiguous` with the modules that export the key.
    fn locate(&self, key: Key) -> Result<Found, LookupError> {
        match self.graph.lookup(self.module, key) {
            Some(Visible::Binding(id)) => Ok(Found::Binding(*id)),
            Some(Visible::Input(input)) => Ok(Found::Input(*input)),
            Some(Visible::Ambiguous(sources)) => Err(LookupError::Ambiguous {
                key: key.name(BindingKind::Single),
                sources: sources.iter().map(|(module, _)| self.graph.module(*module).name.clone()).collect(),
            }),
            None if !self.graph.collection(key).is_empty() => Err(LookupError::WrongKind {
                key: key.name(BindingKind::Collection),
                expected: BindingKind::Single,
                found: BindingKind::Collection,
            }),
            None => Err(not_found(key, LookupKind::Binding)),
        }
    }

    /// Every contribution to `key`, from every module. A collection nothing contributes to is
    /// empty, unless this module sees a single binding or input under the key, which is
    /// `WrongKind`.
    fn contributions(&self, key: Key) -> Result<Arc<[BindingId]>, LookupError> {
        let ids = self.graph.collection(key);
        if ids.is_empty() && self.graph.lookup(self.module, key).is_some() {
            return Err(LookupError::WrongKind {
                key: key.name(BindingKind::Single),
                expected: BindingKind::Collection,
                found: BindingKind::Single,
            });
        }
        Ok(ids)
    }

    /// The input under `input` as the transport seeded it. `Inputs` stores each input in the
    /// `Instance` shape, which is what lets an unsized-generic `T` downcast it.
    fn seeded<T: ?Sized + Send + Sync + 'static>(&self, input: Key) -> Result<Arc<T>, LookupError> {
        let exec = self.exec_for(input)?;
        let erased = exec.inputs.get_erased(input.type_id()).ok_or_else(|| not_found(input, LookupKind::Input))?;
        downcast_instance::<T>(&erased).ok_or_else(|| wrong_type::<T>(input, BindingKind::Single))
    }

    fn exec_for(&self, key: Key) -> Result<&'a Arc<ExecShared>, LookupError> {
        let exec = self.exec.ok_or(LookupError::ExecutionRequired { key: key.name(BindingKind::Single) })?;
        if exec.ended.load(Ordering::Acquire) {
            return Err(LookupError::ExecutionEnded { key: key.name(BindingKind::Single) });
        }
        Ok(exec)
    }

    /// `instance` as `T`. A binding is stored as the type it builds; a contribution's collection
    /// type and an `also_as` key are reached through the coercion the binding recorded.
    fn widen<T: ?Sized + Send + Sync + 'static>(&self, id: BindingId, instance: &Instance) -> Option<Arc<T>> {
        if let Some(arc) = downcast_instance::<T>(instance) {
            return Some(arc);
        }
        let coerce = self.coercion_to(id, TypeId::of::<T>())?;
        downcast_instance::<T>(&coerce(instance))
    }

    /// The coercion from binding `id`'s built type to `ty`: a contribution's own, or the
    /// `also_as` entry for `ty`. An alias has none of its own and defers to its target, located
    /// in the alias's module as its wiring edge was.
    fn coercion_to(&self, mut id: BindingId, ty: TypeId) -> Option<&Coercion> {
        // Bounded by the binding count, so an alias chain that loops ends here.
        for _ in 0..self.graph.bindings.len() {
            let binding = self.graph.binding(id);
            let record = &binding.record;
            if record.primary.type_id() == ty
                && let Some(coerce) = &record.into_primary
            {
                return Some(coerce);
            }
            if let Some(also) = record.also.iter().find(|also| also.key.type_id() == ty) {
                return Some(&also.coerce);
            }
            let Recipe::Alias { target } = &record.recipe else { return None };
            match self.graph.lookup(binding.origin, *target) {
                Some(Visible::Binding(next)) => id = *next,
                _ => return None,
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
enum Found {
    Binding(BindingId),
    Input(Key),
}

fn not_found(key: Key, kind: LookupKind) -> LookupError {
    LookupError::NotFound { key: key.name(BindingKind::Single), kind }
}

fn wrong_type<T: ?Sized>(key: Key, kind: BindingKind) -> LookupError {
    LookupError::WrongType { key: key.name(kind), requested: type_name::<T>() }
}

/// The contributions to one collection, unresolved, in collection order: what
/// [`Resolver::entries`] and [`Resolver::entries_qualified`] return. An iterator of [`Entry`]
/// whose length is known up front; iterating builds nothing.
pub struct Entries<'r, T: ?Sized> {
    pub(crate) resolver: &'r Resolver<'r>,
    /// The collection's key, qualifier included, which a wrong-type refusal names.
    pub(crate) key: Key,
    pub(crate) ids: Arc<[BindingId]>,
    pub(crate) next: usize,
    pub(crate) _t: PhantomData<fn() -> Box<T>>,
}

impl<'r, T: ?Sized + Send + Sync + 'static> Iterator for Entries<'r, T> {
    type Item = Entry<'r, T>;

    fn next(&mut self) -> Option<Entry<'r, T>> {
        let id = *self.ids.get(self.next)?;
        self.next += 1;
        Some(Entry { resolver: self.resolver, key: self.key, id, _t: PhantomData })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.ids.len() - self.next;
        (left, Some(left))
    }
}

impl<T: ?Sized + Send + Sync + 'static> ExactSizeIterator for Entries<'_, T> {}

/// One contribution to a collection, built on [`Entry::resolve`]: the shared singleton, the
/// value, or a per-execution build cached in the current execution.
pub struct Entry<'r, T: ?Sized> {
    pub(crate) resolver: &'r Resolver<'r>,
    pub(crate) key: Key,
    pub(crate) id: BindingId,
    pub(crate) _t: PhantomData<fn() -> Box<T>>,
}

impl<T: ?Sized + Send + Sync + 'static> Entry<'_, T> {
    /// The contribution's instance, widened to `T`. Building a per-execution contribution caches
    /// it in the execution, so a second `resolve` answers the same instance; a transient one is
    /// built on every call.
    ///
    /// # Errors
    ///
    /// The [`LookupError`] building the contribution produced, `Construct` among them.
    pub async fn resolve(&self) -> Result<Arc<T>, LookupError> {
        let instance = self.resolver.instance(self.id).await?;
        self.resolver
            .widen::<T>(self.id, &instance)
            .ok_or_else(|| wrong_type::<T>(self.key, BindingKind::Collection))
    }
}
