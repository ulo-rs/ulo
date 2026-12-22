//! Injection points: the one rule every field, constructor parameter, factory parameter and
//! closure parameter follows. Its type is a [`FromContainer`], which says what it reads
//! ([`FromContainer::describe`]) and reads it ([`FromContainer::from_container`]).
//!
//! [`Dep`], [`Many`] and [`Ext`] are the core's own injection points, beside `Option<S>`,
//! `ModuleRef` and `ExecutionRef`. [`Requirement`] is one injection point's description, and
//! [`Dependencies`] the list of them a binding or a closure declares, which the wiring pass reads
//! as the binding's edges.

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

/// A type an injection point may have: a field of an `#[injectable]` type, a constructor or
/// factory parameter, a hook or check closure's parameter. Its type decides what it reads: the
/// container reads `T @ Q` for `Dep<T, Q>`, whichever identifier or alias the user wrote.
///
/// The core implements it for [`Dep`], [`Many`], [`Ext`], `Option<S>`,
/// [`ModuleRef`](crate::ModuleRef) and [`ExecutionRef`](crate::ExecutionRef). An integration
/// crate adds its own, as `ulo-ws` does with `Session<T>`, by describing the keys it reads and
/// reading them through the [`Resolver`]. The two must agree: a read `describe` did not declare is
/// refused while a [`Construct`](crate::Construct) type is being built, and a key it declares but
/// never reads is still required by `wire()`.
///
/// A type used as a field of an `#[injectable]` type also implements
/// [`AllowedIn`](crate::AllowedIn) for each scope that may read it.
///
/// ```
/// use ulo::scope::Scope;
/// use ulo::{AllowedIn, Dep, FromContainer, Key, LookupError, Requirement, Resolver};
///
/// struct Clock;
/// struct Config;
///
/// /// Two bindings read as one parameter.
/// struct Env {
///     clock: Dep<Clock>,
///     config: Dep<Config>,
/// }
///
/// impl FromContainer for Env {
///     fn describe(req: &mut Requirement) {
///         req.dep(Key::of::<Clock, ()>());
///         req.dep(Key::of::<Config, ()>());
///     }
///
///     async fn from_container(r: &Resolver<'_>) -> Result<Self, LookupError> {
///         Ok(Env { clock: r.dep().await?, config: r.dep().await? })
///     }
/// }
///
/// impl<S: Scope> AllowedIn<S> for Env {}
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be obtained from the container",
    label = "the container cannot provide this",
    note = "write `Dep<{Self}>` to share the container's instance",
    note = "or set it inside the #[construct] fn / mark the field #[construct(default)]"
)]
pub trait FromContainer: Sized + Send + 'static {
    /// Writes what this injection point reads into `req`, one call per key: a single binding, a
    /// collection, an extension, the execution or the module. Called at registration; the wiring
    /// pass checks each read against the reading module's visibility and decides from them
    /// whether the reader needs an execution.
    fn describe(req: &mut Requirement);

    /// Reads the value through `r`, which applies the reading module's visibility and carries the
    /// current execution, if any.
    ///
    /// # Errors
    ///
    /// The [`LookupError`] of the first read that fails, unchanged.
    fn from_container(r: &Resolver<'_>) -> impl Future<Output = Result<Self, LookupError>> + Send;
}

/// What one injection point reads, written by [`FromContainer::describe`] and checked by the
/// wiring pass against the visibility of the module the injection point belongs to.
///
/// An injection point may read several keys. An execution input is described with
/// [`Requirement::dep`]: the graph knows which keys are inputs.
#[derive(Clone, Default)]
pub struct Requirement {
    pub(crate) reads: Vec<Read>,
}

impl Requirement {
    /// Declares a read of the single binding, or the execution input, under `key`. `wire()`
    /// refuses the reader as [`WiringError::Missing`](crate::WiringError::Missing) when its module
    /// sees no binding or input under `key`.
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

    /// Declares a read of every contribution to the collection under `key`, from every module. A
    /// collection nothing contributes to is no error.
    pub fn many(&mut self, key: Key) {
        self.reads.push(Read { kind: ReadKind::Collection(key), optional: false, import: None });
    }

    /// Declares a read of the extension `T` of the current execution. The reader needs an
    /// execution.
    pub fn ext<T: 'static>(&mut self) {
        self.reads.push(Read { kind: ReadKind::Extension(std::any::TypeId::of::<T>()), optional: false, import: None });
    }

    /// Declares a read of the current execution itself. The reader needs an execution.
    pub fn execution(&mut self) {
        self.reads.push(Read { kind: ReadKind::Execution, optional: false, import: None });
    }

    /// Declares a read of a handle to the reader's own module. Always satisfied.
    pub fn module(&mut self) {
        self.reads.push(Read { kind: ReadKind::Module, optional: false, import: None });
    }

    /// Declares everything `S` reads, marked optional: a key no module binds is not a wiring
    /// error, and the read answers `None` where `S` would fail with `LookupError::NotFound`, one
    /// raised by a binding below `S` included. What `Option<S>` describes.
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
///
/// Each entry is one injection point with the label a report prints for it: [`field`](Self::field),
/// [`param`](Self::param) or, by position, [`add`](Self::add). The order is the order written,
/// which the reports follow.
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
