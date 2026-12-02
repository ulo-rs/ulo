//! Injection points: the one rule every field, constructor parameter, factory parameter and
//! closure parameter follows (§3.2, §5).

mod dep;
mod ext;
mod handles;
mod many;
mod option;

use std::future::Future;

use crate::error::LookupError;
use crate::key::Key;
use crate::resolver::Resolver;
use crate::transport::controller::Controller;

pub use dep::Dep;
pub use ext::Ext;
pub use many::Many;

/// How every injection point is read. Its type decides what it reads: the container reads
/// `T @ Q` for `Dep<T, Q>`, whichever identifier or alias the user wrote.
///
/// The core implements it for [`Dep`], [`Many`], [`Ext`], `Option<S>`,
/// [`ModuleRef`](crate::ModuleRef) and [`ExecutionRef`](crate::ExecutionRef). An integration
/// crate adds its own, as `ulo-ws` does with `Session<T>`, by describing the keys it reads and
/// reading them through the [`Resolver`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be obtained from the container",
    label = "the container cannot provide this",
    note = "write `Dep<{Self}>` to share the container's instance",
    note = "or set it inside the #[construct] fn / mark the field #[construct(default)]"
)]
pub trait FromContainer: Sized + Send + 'static {
    /// Static description used by the wiring pass: key, kind, optional, needs-execution.
    fn describe(req: &mut Requirement);

    /// Read the value from the container.
    fn from_container(r: &Resolver<'_>) -> impl Future<Output = Result<Self, LookupError>> + Send;
}

/// What one injection point reads, written by [`FromContainer::describe`] and checked by the
/// wiring pass against the visibility of the module the injection point belongs to.
///
/// An injection point may read several keys. An execution input is described with
/// [`Requirement::dep`]: the graph knows which keys are inputs (§6.4).
#[derive(Clone, Default)]
pub struct Requirement {
    pub(crate) reads: Vec<Read>,
}

impl Requirement {
    /// A single binding, or an execution input, under `key`.
    pub fn dep(&mut self, key: Key) {
        self.reads.push(Read { kind: ReadKind::Single(key), optional: false, import: None });
    }

    /// A single binding under `key` that a module binds once the application imports it, `import`
    /// naming that module as the application writes the import, `"ulo_ws::WsModule::for_root()"`
    /// for one. Where the reading module sees no binding under `key`, `wire()` reports
    /// `WiringError::NotImported` naming the import to add, in place of `WiringError::Missing`.
    pub fn dep_imported(&mut self, key: Key, import: &'static str) {
        self.reads.push(Read { kind: ReadKind::Single(key), optional: false, import: Some(import) });
    }

    /// Every contribution to the collection under `key`, from every module (§8.2).
    pub fn many(&mut self, key: Key) {
        self.reads.push(Read { kind: ReadKind::Collection(key), optional: false, import: None });
    }

    /// The extension `T` of the current execution. Needs an execution.
    pub fn ext<T: 'static>(&mut self) {
        self.reads.push(Read { kind: ReadKind::Extension(std::any::TypeId::of::<T>()), optional: false, import: None });
    }

    /// The current execution itself. Needs an execution.
    pub fn execution(&mut self) {
        self.reads.push(Read { kind: ReadKind::Execution, optional: false, import: None });
    }

    /// The enclosing module.
    pub fn module(&mut self) {
        self.reads.push(Read { kind: ReadKind::Module, optional: false, import: None });
    }

    /// Everything `S` reads, marked optional: a key no module binds is not a wiring error, and
    /// the read answers `None` where `S` would fail with `LookupError::NotFound`.
    pub fn optional<S: FromContainer>(&mut self) {
        let start = self.reads.len();
        S::describe(self);
        for read in &mut self.reads[start..] {
            read.optional = true;
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Read {
    pub(crate) kind: ReadKind,
    pub(crate) optional: bool,
    /// The module whose import binds the key, for the report of a key no module binds.
    pub(crate) import: Option<&'static str>,
}

#[derive(Clone, Copy)]
pub(crate) enum ReadKind {
    Single(Key),
    Collection(Key),
    /// An extension of the current execution, by its type: the wiring pass reads only that it
    /// needs an execution, and the undeclared-read check compares the type.
    Extension(std::any::TypeId),
    Execution,
    Module,
}

/// The declared injection points of a binding, a hook closure, a readiness closure or an
/// enhancer closure: what [`Construct::dependencies`](crate::Construct::dependencies) and the
/// factory traits fill in, and what the wiring pass resolves. The wiring pass learns what a
/// binding reads from this list alone.
#[derive(Clone, Default)]
pub struct Dependencies {
    pub(crate) list: Vec<DependencyRecord>,
    /// The controllers [`mark`](Self::mark) recorded. A provider registration of a type reads it
    /// into `BindingRecord::controller_type` when it holds that type, so a hand-written
    /// `dependencies` that calls a controller's records the controller and not its own type.
    pub(crate) marked: Vec<std::any::TypeId>,
}

impl Dependencies {
    /// Records `C` as a controller, so `wire()` refuses a provider registration of `C`, through
    /// `ModuleDef::provide`, `provide_with`, `try_provide_with` or `Contribute::provide`, as
    /// `WiringError::ControllerProvided`, even where the graph registers no controller of that
    /// type. The `Construct::dependencies` that `#[injectable]` and `#[controller]` write marks
    /// its type when it is a controller; a controller whose `Construct` impl is written by hand
    /// calls `d.mark::<Self>()` there.
    ///
    /// A registration reads the mark of its own type only, so a non-controller whose
    /// `dependencies` delegates to a controller's is not refused. The `C: Controller` bound keeps
    /// a type that is not a controller from being marked.
    ///
    /// ```
    /// use ulo::{Construct, ConstructError, Controller, Dependencies, Resolver};
    ///
    /// struct Health;
    ///
    /// impl Construct for Health {
    ///     type Scope = ulo::scope::Auto;
    ///
    ///     fn dependencies(d: &mut Dependencies) {
    ///         d.mark::<Self>();
    ///     }
    ///
    ///     async fn construct(_: &Resolver<'_>) -> Result<Self, ConstructError> {
    ///         Ok(Health)
    ///     }
    /// }
    ///
    /// impl Controller for Health {}
    /// ```
    pub fn mark<C: Controller>(&mut self) -> &mut Self {
        self.marked.push(std::any::TypeId::of::<C>());
        self
    }

    /// A struct field, named in diagnostics as ``field `name` ``.
    pub fn field<S: FromContainer>(&mut self, name: &'static str) -> &mut Self {
        self.push::<S>(DependencyLabel::Field(name))
    }

    /// A constructor parameter, named in diagnostics as ``param `name` ``.
    pub fn param<S: FromContainer>(&mut self, name: &'static str) -> &mut Self {
        self.push::<S>(DependencyLabel::Param(name))
    }

    /// An unnamed injection point, such as a closure parameter, named in diagnostics by its
    /// position.
    pub fn add<S: FromContainer>(&mut self) -> &mut Self {
        let position = self.list.len();
        self.push::<S>(DependencyLabel::Position(position))
    }

    /// Everything `declare` adds, named in diagnostics as the handler parameter ``param `name` ``
    /// whatever label `declare` gave each read. A parameter built from the call declares its
    /// container reads unnamed, in `FromCall::dependencies`, and a handler written without the
    /// attributes names them after its parameter here, as the attributes do:
    ///
    /// ```
    /// use ulo::{Dep, Dependencies};
    /// # struct Mailer;
    ///
    /// // A parameter type's own declaration, as a `FromCall` impl writes it.
    /// fn reads(d: &mut Dependencies) {
    ///     d.add::<Dep<Mailer>>();
    /// }
    ///
    /// let mut d = Dependencies::default();
    /// d.handler_param("mailer", reads);
    /// ```
    ///
    /// A wiring report then reads ``SignupController::create (param `mailer`)`` where it would
    /// read `param #1`. A `FromContainer` parameter needs no closure: `d.param::<Dep<Mailer>>("mailer")`
    /// labels it the same way.
    pub fn handler_param(&mut self, name: &'static str, declare: impl FnOnce(&mut Dependencies)) -> &mut Self {
        self.relabel(DependencyLabel::Param(name), declare)
    }

    /// Runs `declare` and gives every record it added `label`.
    pub(crate) fn relabel(&mut self, label: DependencyLabel, declare: impl FnOnce(&mut Dependencies)) -> &mut Self {
        let start = self.list.len();
        declare(self);
        for record in &mut self.list[start..] {
            record.label = label;
        }
        self
    }

    fn push<S: FromContainer>(&mut self, label: DependencyLabel) -> &mut Self {
        let mut requirement = Requirement::default();
        S::describe(&mut requirement);
        self.list.push(DependencyRecord { label, type_name: std::any::type_name::<S>(), requirement });
        self
    }
}

#[derive(Clone)]
pub(crate) struct DependencyRecord {
    pub(crate) label: DependencyLabel,
    /// `type_name` of the injection point's type, for the `Dep<RequestHead> (field `head`)` step
    /// of a path.
    pub(crate) type_name: &'static str,
    pub(crate) requirement: Requirement,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum DependencyLabel {
    Field(&'static str),
    Param(&'static str),
    Position(usize),
}
