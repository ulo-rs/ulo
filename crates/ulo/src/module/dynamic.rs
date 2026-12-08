use std::hash::Hash;
use std::sync::Mutex;

use crate::module::def::ModuleDef;
use crate::module::{Module, ModuleIdentity, ModuleSettings};

type Register = Box<dyn FnOnce(&mut ModuleDef<'_>) + Send>;

/// A module whose registration is a closure, for an integration crate whose module is built by
/// a function from its configuration rather than written as a type.
///
/// Its identity is the owner type `O` plus the configuration value, as
/// [`ModuleIdentity::of_owner`] builds it: two calls with equal configurations are one module,
/// two with different ones are two, and `app.module::<O>()` finds it. Settings the closure
/// captures outside `config` go in [`with_settings`](Self::with_settings).
///
/// ```
/// # use ulo::{DynamicModule, ModuleDef};
/// # #[derive(Clone, PartialEq, Eq, Hash)]
/// # struct RedisConfig;
/// # struct RedisIntegration;
/// # struct RedisPool;
/// # impl RedisPool {
/// #     async fn connect(_: &RedisConfig) -> Self { RedisPool }
/// # }
/// pub fn redis_module(cfg: RedisConfig) -> DynamicModule {
///     DynamicModule::new::<RedisIntegration, _>(cfg.clone(), move |m| {
///         m.singleton(move || { let cfg = cfg.clone(); async move { RedisPool::connect(&cfg).await } });
///         m.export::<RedisPool>();
///     })
/// }
/// ```
///
/// The registration closure runs at most once: identities are deduplicated before `register` is
/// called, so a second import of an equal identity never reaches it, and a second `register` call
/// on the same value registers nothing.
pub struct DynamicModule {
    identity: ModuleIdentity,
    settings: ModuleSettings,
    register: Mutex<Option<Register>>,
}

impl DynamicModule {
    /// A module of owner type `O`, identified by `config` and registered by `register`. `O` is
    /// any type naming the integration, usually a unit struct it exports; it is never built.
    pub fn new<O: 'static, C: Eq + Hash + Clone + Send + Sync + 'static>(
        config: C,
        register: impl FnOnce(&mut ModuleDef<'_>) + Send + 'static,
    ) -> Self {
        DynamicModule {
            identity: ModuleIdentity::of_owner::<O, C>(&config),
            settings: ModuleSettings::new(),
            register: Mutex::new(Some(Box::new(register))),
        }
    }

    /// Sets the name reports print in place of the owner type's name, as
    /// [`ModuleIdentity::label`] does.
    pub fn label(self, name: &'static str) -> Self {
        DynamicModule { identity: self.identity.label(name), ..self }
    }

    /// The settings the registration closure captures outside `config`, which a second import of
    /// an equal identity must repeat ([`Module::settings`]). Replaces any settings set before.
    pub fn with_settings(self, settings: ModuleSettings) -> Self {
        DynamicModule { settings, ..self }
    }
}

impl Module for DynamicModule {
    fn identity(&self) -> ModuleIdentity {
        self.identity.clone()
    }

    fn settings(&self) -> ModuleSettings {
        self.settings.clone()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        // A poisoned slot still holds the closure, or `None` once taken; a panic elsewhere
        // under the lock does not change which.
        let register = match self.register.lock() {
            Ok(mut slot) => slot.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(register) = register {
            register(m);
        }
    }
}
