//! Scope markers and the bounds the compiler checks against them. A scope says how long a built
//! instance lives and who shares it.
//!
//! Scope is one axis whatever builds the binding: a type, a factory, or a closure. [`Auto`] is the
//! default everywhere, and [`Singleton`], [`PerExecution`] and [`Transient`] override it. A type
//! names its scope as [`Construct::Scope`](crate::Construct::Scope), `#[injectable(execution)]`
//! for the attribute; a factory takes it from the [`ModuleDef`](crate::ModuleDef) method that
//! registers it.
//!
//! What `Auto` means depends on the binding's role. For a provider it behaves exactly like
//! [`Singleton`], and depending on execution data is refused at `wire()`. For a controller or an
//! enhancer it resolves to singleton when nothing below it needs an execution, and to
//! per-execution otherwise. Writing `#[controller(singleton)]` opts out of the inference, so a
//! controller declared that way that needs execution data is refused.
//!
//! A closure follows the same rule: [`Contribute::with`](crate::Contribute::with) and
//! [`EnhancerSpec::guard_with`](crate::EnhancerSpec::guard_with) declare `Auto`. Inference reads
//! what a closure's parameters read, not what its body does, so a closure that creates per-call
//! state from nothing per call, such as a timer started when it is built, is inferred built once.
//! That closure declares [`PerExecution`] explicitly.
//!
//! [`AllowedIn`] and [`HookCapable`] are the compile-time checks: an injection point that needs an
//! execution on an explicit singleton, and a hook on an explicit per-execution or transient type,
//! fail to compile. What only inference decides is checked at `wire()`.

/// Built once during `connect`, after everything it reads, and shared across the application.
/// Lifecycle hooks and a readiness check run on it. Reading execution data is refused.
pub struct Singleton;

/// Built once per execution and shared inside it.
///
/// A build that fails is kept for the execution as an instance is: every later reader in that
/// execution receives the same error without a build, and the next execution builds again. That holds
/// for state written later in the execution too: a binding whose construction reads an
/// [`Ext`](crate::Ext) before a middleware has inserted it fails for the rest of that execution,
/// so such a binding is read where the state is already written, or reads it at use through an
/// [`ExecutionRef`](crate::ExecutionRef).
pub struct PerExecution;

/// Built fresh for every injection point that reads it, never stored. A transient that reads
/// execution data passes that need to its readers. It carries no hooks.
pub struct Transient;

/// What `#[injectable]` means when no scope is written, and what a closure declares when no
/// scope is written. A provider is a singleton; a controller or an enhancer is a singleton unless
/// something it reads needs an execution, and is then built per execution.
pub struct Auto;

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::Singleton {}
    impl Sealed for super::PerExecution {}
    impl Sealed for super::Transient {}
    impl Sealed for super::Auto {}
}

/// The declared scope of a [`Construct`](crate::Construct) type or a factory binding: one of the
/// four markers in this module. Sealed.
pub trait Scope: sealed::Sealed + 'static {
    /// The scope as a value.
    const KIND: ScopeKind;
}

/// A scope as a runtime value, carried by the binding record and printed in diagnostics, such
/// as the declared scope in [`WiringError::ScopeViolation`](crate::WiringError::ScopeViolation).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopeKind {
    /// [`Singleton`].
    Singleton,
    /// [`PerExecution`].
    PerExecution,
    /// [`Transient`].
    Transient,
    /// [`Auto`].
    Auto,
}

impl Scope for Singleton {
    const KIND: ScopeKind = ScopeKind::Singleton;
}

impl Scope for PerExecution {
    const KIND: ScopeKind = ScopeKind::PerExecution;
}

impl Scope for Transient {
    const KIND: ScopeKind = ScopeKind::Transient;
}

impl Scope for Auto {
    const KIND: ScopeKind = ScopeKind::Auto;
}

/// The scopes a lifecycle hook may be declared on: [`Singleton`] and [`Auto`]. A hook on an
/// explicitly execution-scoped or transient type fails to compile; a hook on an `Auto` binding
/// that the wiring pass infers per-execution is refused at `wire()` as
/// [`WiringError::HooksOnPerExecution`](crate::WiringError::HooksOnPerExecution). Sealed through
/// [`Scope`].
#[diagnostic::on_unimplemented(
    message = "lifecycle hooks are only allowed on singleton and `Auto` types",
    label = "`{Self}` scope cannot have hooks",
    note = "remove the scope argument from #[injectable] or #[controller], or move the hook to a singleton"
)]
pub trait HookCapable: Scope {}

impl HookCapable for Singleton {}
impl HookCapable for Auto {}

/// The scopes a closure-built enhancer may name in place of `Auto`: [`Singleton`],
/// [`PerExecution`] and [`Transient`]. [`EnhancerSpec::guard_with_in`](crate::EnhancerSpec::guard_with_in)
/// and its siblings take one as a type parameter. Sealed through [`Scope`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not an explicit scope",
    label = "name `Singleton`, `PerExecution` or `Transient` here",
    note = "`Auto` is the default: write `guard_with`, `interceptor_with` or `error_handler_with` without a scope"
)]
pub trait ExplicitScope: Scope {}

impl ExplicitScope for Singleton {}
impl ExplicitScope for PerExecution {}
impl ExplicitScope for Transient {}

/// Implemented per injection-point type and scope: a type that needs an execution, [`Ext`](crate::Ext)
/// or [`ExecutionRef`](crate::ExecutionRef), is not `AllowedIn` [`Singleton`]. `#[injectable]`
/// asserts it once per field or parameter, so the error points at that field or parameter.
/// `{Self}` is the injection point's type; the type that cannot read it is the one declared `{S}`.
///
/// A custom [`FromContainer`](crate::FromContainer) type used as a field implements it for every
/// scope that may read it: `impl<S: Scope> AllowedIn<S> for MyPoint {}` when it needs no
/// execution. `Dep<T>` is allowed in every scope, since whether `T` needs an execution is decided
/// at `wire()`.
#[diagnostic::on_unimplemented(
    message = "a `{S}` type cannot read `{Self}`",
    label = "this injection point needs an execution",
    note = "declare the type #[injectable(execution)] or #[injectable(transient)]; a controller drops `singleton` from #[controller] and is then built per call"
)]
pub trait AllowedIn<S: Scope> {}
