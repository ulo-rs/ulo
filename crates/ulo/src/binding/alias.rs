use std::marker::PhantomData;
use std::panic::Location;

use crate::binding::{BindingRecord, Qualifier, Recipe};
use crate::dependency::Dependencies;
use crate::key::{BindingKind, Key};
use crate::module::def::{InputRecord, ModuleNode};
use crate::scope::ScopeKind;
use crate::transport::Transport;
use crate::type_name::TypeName;

type KeyMarker<T, Q> = PhantomData<fn() -> (PhantomData<T>, Q)>;

/// The builder [`ModuleDef::alias::<T, Q>`](crate::ModuleDef::alias) returns: the new key
/// `T @ Q`, registered once [`of`](Alias::of) names the existing qualifier it reads. Dropped
/// without `of`, it registers nothing.
///
/// An alias keeps the type and changes the qualifier, and both keys reach the same object: an
/// alias builds nothing of its own, and every read goes to the target binding in the target's
/// scope. A second key under another type is a coercion, written with
/// [`Handle::also_as`](crate::Handle::also_as).
///
/// ```
/// use ulo::{App, Dep, Module, ModuleDef, ModuleIdentity, injectable};
///
/// struct Replica;
/// struct ReadOnly;
///
/// struct Pool(&'static str);
///
/// #[injectable]
/// struct Reports {
///     db: Dep<Pool, ReadOnly>,
/// }
///
/// struct DbModule;
///
/// impl Module for DbModule {
///     fn identity(&self) -> ModuleIdentity {
///         ModuleIdentity::of_type::<Self>()
///     }
///
///     fn register(&self, m: &mut ModuleDef<'_>) {
///         m.value(Pool("replica")).qualified::<Replica>();
///         m.alias::<Pool, ReadOnly>().of::<Replica>();
///         m.provide::<Reports>();
///     }
/// }
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let app = App::builder(DbModule).wire()?.connect().await?;
/// assert_eq!(app.get::<Reports>().await?.db.0, "replica");
/// # Ok(())
/// # }
/// ```
pub struct Alias<'m, T: ?Sized, Q> {
    node: &'m mut ModuleNode,
    _k: KeyMarker<T, Q>,
}

impl<'m, T: ?Sized + Send + Sync + 'static, Q: 'static> Alias<'m, T, Q> {
    pub(crate) fn new(node: &'m mut ModuleNode) -> Self {
        Alias { node, _k: PhantomData }
    }

    /// Registers the alias: `m.alias::<PgPool, ReadOnly>().of::<Replica>()` makes `PgPool @ ReadOnly`
    /// read the binding under `PgPool @ Replica`, and `.of::<()>()` the unqualified `PgPool`.
    ///
    /// The target is looked up in this module's visibility: its own bindings, its imports'
    /// exports and the globals'. A target nothing visible binds, or one that is an execution input,
    /// is refused at `wire()` as
    /// [`WiringError::DanglingAlias`](crate::WiringError::DanglingAlias), one two sources export
    /// as [`WiringError::Ambiguous`](crate::WiringError::Ambiguous). The alias key leaves the
    /// module only through an export naming it.
    #[track_caller]
    pub fn of<Existing: 'static>(self) {
        // An alias holds no instance of its own: every read goes to the target, whose scope
        // decides what is shared. Recorded as transient, so it is never built at `connect` and
        // passes the target's need for an execution up to its readers.
        let mut record = BindingRecord::new(
            Key::of::<T, ()>(),
            TypeName::of::<T>(),
            BindingKind::Single,
            ScopeKind::Transient,
            Recipe::Alias { target: Key::of::<T, Existing>() },
            Dependencies::default(),
            Location::caller(),
        );
        record.qualifier = Qualifier::of::<Q>();
        self.node.bindings.push(record);
    }
}

/// The builder [`ModuleDef::input::<T>`](crate::ModuleDef::input) returns: declares `T` as an
/// execution input, a value each execution of one transport carries, once
/// [`seeded_by`](Input::seeded_by) names that transport. Dropped without `seeded_by`, it declares
/// nothing.
///
/// An injection point reads an input as it reads a binding, `Dep<T>`, and only inside an
/// execution. Inputs are app-wide: every module sees them without an import. A transport usually
/// declares its inputs through its own `Transport::inputs` instead of a module.
///
/// A keyed module declaring an input is refused at `wire()` as
/// [`WiringError::KeyedInput`](crate::WiringError::KeyedInput), and a lazily loaded one with
/// `LoadRefusal::Input`. Two modules declaring one key, or a binding under an input's key, is
/// [`WiringError::DuplicateBinding`](crate::WiringError::DuplicateBinding).
pub struct Input<'m, T> {
    node: &'m mut ModuleNode,
    _t: PhantomData<fn() -> T>,
}

impl<'m, T: Send + Sync + 'static> Input<'m, T> {
    pub(crate) fn new(node: &'m mut ModuleNode) -> Self {
        Input { node, _t: PhantomData }
    }

    /// Declares the input, seeded by the transport `Tr` with `Execution::seed` on each of its
    /// executions. `wire()` refuses a handler of another transport that reaches a read of `T`
    /// without `Option`, through its parameters, its controller, its enhancers or the bindings
    /// built per call below them, as
    /// [`WiringError::InputNotSeeded`](crate::WiringError::InputNotSeeded): that handler's
    /// executions would not carry it.
    #[track_caller]
    pub fn seeded_by<Tr: Transport>(self) {
        self.node.inputs.push(InputRecord {
            key: Key::of::<T, ()>(),
            seeder: TypeName::of::<Tr>(),
            location: Location::caller(),
        });
    }
}
