use std::any::TypeId;
use std::sync::Arc;

use crate::app::shared::AppShared;
use crate::dependency::Dep;
use crate::error::{Closed, LookupError};
use crate::execution::{ExecOptions, Execution, ExecutionRef};
use crate::graph::ModuleId;
use crate::module::ModuleName;
use crate::module::meta::Meta;
use crate::resolver::{Building, Purpose, Resolver};

/// A handle to one module, for runtime lookups limited to what that module sees: its own
/// bindings, its imports' exports and the globals'.
///
/// Reached through [`App::module`](crate::App::module), [`App::module_keyed`](crate::App::module_keyed),
/// [`App::module_of`](crate::App::module_of), [`AppHandle::load`](crate::AppHandle::load), or as an
/// injection point naming the enclosing module. Read inside an execution, it carries that
/// execution, so `get` reaches execution-scoped bindings too. Cloning is cheap; the handle keeps
/// the app's shared state alive.
///
/// ```
/// use ulo::{App, Module, ModuleDef, ModuleIdentity};
///
/// struct Mailer(&'static str);
///
/// struct MailModule;
///
/// impl Module for MailModule {
///     fn identity(&self) -> ModuleIdentity {
///         ModuleIdentity::of_type::<Self>()
///     }
///
///     fn register(&self, m: &mut ModuleDef<'_>) {
///         m.value(Mailer("smtp"));
///     }
/// }
///
/// struct AppModule;
///
/// impl Module for AppModule {
///     fn identity(&self) -> ModuleIdentity {
///         ModuleIdentity::of_type::<Self>()
///     }
///
///     fn register(&self, m: &mut ModuleDef<'_>) {
///         m.import(MailModule);
///     }
/// }
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let app = App::builder(AppModule).wire()?.connect().await?;
/// // `Mailer` is not exported, so only its own module sees it.
/// assert!(app.get::<Mailer>().await.is_err());
/// assert_eq!(app.module::<MailModule>()?.get::<Mailer>().await?.0, "smtp");
/// # Ok(())
/// # }
/// ```
///
/// While `connect` runs, `get` for a singleton it has not built yet is refused with
/// `LookupError::NotReady`. After it returns, only a module still being loaded by
/// [`AppHandle::load`](crate::AppHandle::load) answers that, until the load completes. A handle read during a
/// construction carries it: a `get` that comes back to an execution-scoped or transient binding
/// still being built further up the same reads is refused with `LookupError::Reentrant`, where it
/// would wait on its own build or recurse. A handle kept past its construction refuses nothing.
#[derive(Clone)]
pub struct ModuleRef {
    pub(crate) app: Arc<AppShared>,
    pub(crate) module: ModuleId,
    pub(crate) exec: Option<ExecutionRef>,
    /// The construction that read this handle, for one read at construction: see
    /// `Resolver::building`.
    pub(crate) building: Option<Arc<Building>>,
}

impl ModuleRef {
    pub(crate) fn new(app: Arc<AppShared>, module: ModuleId, exec: Option<ExecutionRef>) -> Self {
        ModuleRef { app, module, exec, building: None }
    }

    /// The single binding `T @ ()` as this module sees it, or the execution input under that key.
    ///
    /// # Errors
    ///
    /// [`LookupError::NotFound`] when this module sees no binding under the key,
    /// [`LookupError::Ambiguous`] when two of its sources export it,
    /// [`LookupError::WrongKind`] for a collection key,
    /// [`LookupError::ExecutionRequired`] for an execution-scoped binding read through a handle
    /// carrying no execution, [`LookupError::ExecutionEnded`] once that execution has ended,
    /// [`LookupError::NotReady`] for a singleton `connect` or a `load` under way has not built yet,
    /// [`LookupError::Reentrant`] for a binding the reading construction is still building,
    /// [`LookupError::Closed`] for a singleton once shutdown has reached the destroy hooks, and
    /// [`LookupError::Construct`] when building the binding fails.
    pub async fn get<T: ?Sized + Send + Sync + 'static>(&self) -> Result<Dep<T>, LookupError> {
        let exec = self.exec.as_ref().map(|exec| &exec.shared);
        let r = Resolver::new(&self.app, self.module, exec, Purpose::Lookup).within(self.building.clone());
        r.dep::<T>().await
    }

    /// Runs `f` inside a new standalone execution resolving with this module's visibility, for a
    /// job or a command outside any transport. Refused with [`Closed`] once shutdown has started
    /// draining. The execution ends when `f`'s future completes, which fires no cancellation; a
    /// stream built from the execution is consumed inside the closure, since it ends when `execute`
    /// returns. Opened through a handle read during a construction, the execution carries that
    /// construction as `get` does, so a read in it that comes back to a binding still being built
    /// is refused with `LookupError::Reentrant`.
    pub async fn execute<F, R>(&self, opts: ExecOptions, f: F) -> Result<R, Closed>
    where
        F: AsyncFnOnce(&Execution) -> R,
    {
        self.app.execute(self.module, opts, self.building.clone(), f).await
    }

    /// The module's name as reports print it.
    pub fn name(&self) -> ModuleName {
        self.app.graph().module(self.module).name.clone()
    }

    /// This module's handle carrying `exec`, so `get` resolves with this module's visibility
    /// inside that execution: a per-execution binding is built once in it, and a binding only
    /// this module sees resolves as `wire()` checked it. A transport resolves a pre-dispatch entry
    /// this way through the module that declared it.
    pub fn with_execution(&self, exec: &ExecutionRef) -> ModuleRef {
        ModuleRef { app: Arc::clone(&self.app), module: self.module, exec: Some(exec.clone()), building: self.building.clone() }
    }

    /// The metadata of type `T` this module wrote through [`ModuleDef::meta`](crate::ModuleDef::meta),
    /// or `None` when it wrote none of that type.
    pub fn meta<T: Meta>(&self) -> Option<Arc<T>> {
        let value = Arc::clone(self.app.graph().module(self.module).meta.get(&TypeId::of::<T>())?);
        value.downcast::<T>().ok()
    }
}
