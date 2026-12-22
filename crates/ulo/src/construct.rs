use std::error::Error;
use std::fmt;
use std::future::Future;

use crate::dependency::Dependencies;
use crate::error::LookupError;
use crate::hooks::Hooks;
use crate::resolver::Resolver;
use crate::scope::Scope;
use crate::timer::{BoxError, Bound};

/// A type the container builds, with its dependencies read from its injection points.
///
/// `#[injectable]` writes this impl from a struct's fields or from a constructor's parameters,
/// and `#[controller]` for a controller; a hand-written impl declares the same injection points
/// in [`dependencies`](Construct::dependencies) and reads them in
/// [`construct`](Construct::construct). A module binds the type with
/// [`ModuleDef::provide`](crate::ModuleDef::provide) or contributes it with
/// [`Contribute::provide`](crate::Contribute::provide). Registration cannot override
/// [`Construct::Scope`], which is what keeps the compile-time hook check sound.
///
/// The two lists must agree. The resolver `construct` reads through refuses a key or the execution
/// that `dependencies` did not declare, and an extension of a type it did not declare (`Ext<A>`
/// declared does not cover a read of `Ext<B>`), at the type's first construction and in
/// every build: `Errored` holding a `Permanent` [`UndeclaredRead`](crate::UndeclaredRead) that
/// names the key and the type, even when the body discards the read's error. A `ModuleRef` or an
/// `ExecutionRef` reads freely, inside `construct` or kept past it: its reads are runtime lookups.
///
/// ```
/// use ulo::scope::Auto;
/// use ulo::{App, Construct, ConstructError, Dep, Dependencies, Module, ModuleDef, ModuleIdentity, Resolver};
///
/// struct Config {
///     url: String,
/// }
///
/// struct Pool {
///     url: String,
/// }
///
/// impl Construct for Pool {
///     type Scope = Auto;
///
///     fn dependencies(d: &mut Dependencies) {
///         d.field::<Dep<Config>>("config");
///     }
///
///     async fn construct(r: &Resolver<'_>) -> Result<Self, ConstructError> {
///         let config = r.dep::<Config>().await?;
///         if config.url.is_empty() {
///             return Err(ConstructError::failed("the database url is empty"));
///         }
///         Ok(Pool { url: config.url.clone() })
///     }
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
///         m.value(Config { url: "postgres://db".into() });
///         m.provide::<Pool>();
///     }
/// }
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let app = App::builder(DbModule).wire()?.connect().await?;
/// assert_eq!(app.get::<Pool>().await?.url, "postgres://db");
/// # Ok(())
/// # }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a type the container can construct",
    label = "the container cannot build this",
    note = "add #[injectable] to the type, #[controller] to a controller, or bind it with a factory"
)]
pub trait Construct: Sized + Send + Sync + 'static {
    /// The declared scope: [`Auto`](crate::scope::Auto), [`Singleton`](crate::scope::Singleton),
    /// [`PerExecution`](crate::scope::PerExecution) or [`Transient`](crate::scope::Transient).
    /// `#[injectable]` writes `Auto` unless a scope is named. Lifecycle hooks compile only on
    /// `Auto` and `Singleton`.
    type Scope: Scope;

    /// How long `construct` may take. `Default`, the default, takes the builder's
    /// `construct_timeout`, thirty seconds unset, when the app has a [`Timer`](crate::Timer) and no
    /// bound otherwise.
    /// `#[injectable(timeout = ..)]` writes `After`, which needs a `Timer`.
    ///
    /// It bounds `construct` wherever the instance is built: during `connect` for a singleton,
    /// and inside the call for an execution-scoped or transient binding. Expiry reports as
    /// `FailureReason::TimedOut`.
    const CONSTRUCT_TIMEOUT: Bound = Bound::Default;

    /// Declares every injection point `construct` reads, in order, for the wiring pass:
    /// `d.field::<Dep<Config>>("config")`. `#[injectable]` generates it from the fields or the
    /// constructor's parameters. Called during registration, more than once; it does no I/O
    /// and declares the same list on every call.
    fn dependencies(d: &mut Dependencies);

    /// Builds the instance, reading the declared injection points through `r`. Async and
    /// fallible.
    ///
    /// A failed read propagates as the dependency's own error through `?`; the
    /// constructor's own error goes through [`ConstructError::failed`]:
    /// `.map_err(ConstructError::failed)?`. A singleton's failure fails `connect` as
    /// [`ConnectError::Construct`](crate::ConnectError::Construct); a per-execution or transient
    /// binding's fails the read as [`LookupError::Construct`]. A panic is caught and reported as
    /// `FailureReason::Panicked`. The future is dropped when the bound expires.
    fn construct(r: &Resolver<'_>) -> impl Future<Output = Result<Self, ConstructError>> + Send;

    /// Registers the lifecycle hooks this type implements: `OnModuleInit`, `OnModuleDestroy` and
    /// the rest. `#[injectable]` fills this in by probing; a hand-written impl calls the
    /// [`Hooks<Self>`](crate::Hooks) method for each hook trait it implements, or writes
    /// [`hooks!(h)`](crate::hooks!) to probe all five. Registers none by default.
    fn hooks(_h: &mut Hooks<Self>) {}
}

/// Whether `T`'s `dependencies` marks it as a `Controller` ([`Dependencies::mark`]), which the
/// impl `#[injectable]` and `#[controller]` write does by probing the type
/// (`__private::controller_entry`).
pub(crate) fn marked_controller<T: Construct>() -> bool {
    let mut dependencies = Dependencies::default();
    T::dependencies(&mut dependencies);
    dependencies.marked.contains(&std::any::TypeId::of::<T>())
}

/// Why a [`Construct::construct`] did not return its instance.
///
/// `Failed` becomes `Construct { reason: Errored(..) }`, redacted when the core stores it. A
/// `Dependency` error passes through unchanged and names the deeper key, with one exception: a
/// singleton whose read failed for another reason than a deeper construction fails `connect` under
/// its own key, `Errored` holding the `LookupError`. Panics and timeouts
/// are not variants: the core observes them from outside the constructor and records them as
/// `FailureReason::{Panicked, TimedOut}`.
///
/// There is no blanket `From<E: Error>`: it would overlap `From<LookupError>`.
#[non_exhaustive]
pub enum ConstructError {
    /// A dependency read failed; propagated as the dependency's own error.
    Dependency(LookupError),
    /// The constructor's own error; redacted by the core when stored.
    Failed(BoxError),
}

const _: () = assert!(size_of::<ConstructError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl ConstructError {
    /// The constructor's own error, from anything that converts into a [`BoxError`]: a `&str`,
    /// a `String` or any `std::error::Error`.
    pub fn failed(e: impl Into<BoxError>) -> Self {
        ConstructError::Failed(e.into())
    }
}

impl From<LookupError> for ConstructError {
    fn from(e: LookupError) -> Self {
        ConstructError::Dependency(e)
    }
}

impl fmt::Debug for ConstructError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConstructError::Dependency(e) => f.debug_tuple("Dependency").field(e).finish(),
            ConstructError::Failed(e) => f.debug_tuple("Failed").field(e).finish(),
        }
    }
}

impl fmt::Display for ConstructError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConstructError::Dependency(e) => fmt::Display::fmt(e, f),
            ConstructError::Failed(e) => fmt::Display::fmt(e, f),
        }
    }
}

/// `Display` writes the wrapped error's own text, so `source` continues from that error's source
/// rather than repeating it to a reporter walking the chain.
impl Error for ConstructError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ConstructError::Dependency(e) => e.source(),
            ConstructError::Failed(e) => e.source(),
        }
    }
}
