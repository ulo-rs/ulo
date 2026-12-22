use std::sync::Arc;

use serde::de::DeserializeOwned;
use ulo::{Module, ModuleDef, ModuleIdentity, ModuleSettings};

use crate::config::Config;
use crate::error::ConfigError;
use crate::problems::{Problem, Problems};
use crate::section::Section;

type Validate<T> = dyn Fn(&T, &mut Problems) + Send + Sync;

/// The module that reads the whole configuration as the application's type `T` and binds it, so
/// a provider takes `Dep<T>`.
///
/// It registers `T` through [`ModuleDef::try_value`](ulo::ModuleDef::try_value) and exports it. The
/// `Err` it records carries every source failure, every value missing, ill-typed or invalid in `T`,
/// and every finding of [`validate`](Self::validate), and
/// [`AppBuilder::wire`](ulo::AppBuilder::wire) reports it. `T` is read when the module is built, in
/// [`new`](Self::new), so a key it reads counts as read before any other module registers.
///
/// At `connect` its init hook logs at `warn` each leaf no section read, with its path and origin,
/// or refuses the start under [`deny_unread`](Self::deny_unread). `wire()` cannot do either: the
/// core runs no hook after every module has registered, and a lazily loaded module may read a key
/// later. A section another module reads after `connect` comes too late to count.
///
/// Its identity is its type, so two imports of `ConfigModule<T>` are one module, even over two
/// different `Config` values or with two different [`validate`](Self::validate) checks: the first
/// import registered is the one used, and `wire()` reports nothing about the second's value. Two
/// that differ in `deny_unread` are refused at `wire()` as `ulo::WiringError::DifferingSettings`.
///
/// ```
/// use serde::Deserialize;
/// use ulo_config::{Config, ConfigModule, Problems, Values};
///
/// #[derive(Clone, Debug, Deserialize)]
/// struct AppConfig {
///     workers: u32,
/// }
///
/// let config = Config::builder().source(Values::new().set("workers", 0)).load();
/// let module = ConfigModule::<AppConfig>::new(&config)
///     .validate(|c: &AppConfig, p: &mut Problems| {
///         if c.workers == 0 {
///             p.at("workers", "must be at least 1");
///         }
///     })
///     .deny_unread();
/// # drop(module);
/// ```
pub struct ConfigModule<T> {
    section: Section<T>,
    config: Config,
    validate: Option<Arc<Validate<T>>>,
    deny_unread: bool,
}

impl<T: DeserializeOwned> ConfigModule<T> {
    /// Reads `config` whole as `T` and keeps the outcome for registration; a failure is reported
    /// by `wire()`, not here.
    pub fn new(config: &Config) -> Self {
        ConfigModule {
            section: Section::read(config, ""),
            config: config.clone(),
            validate: None,
            deny_unread: false,
        }
    }
}

impl<T> ConfigModule<T> {
    /// Runs `check` on the value at registration, once it has read without a problem; every
    /// [`p.at(path, message)`](Problems::at) it records fails the registration with a
    /// [`ConfigError`] headed `configuration is invalid`. The paths are absolute, since the module
    /// reads from the root. A value that did not read is reported without running `check`.
    ///
    /// A later call replaces the earlier check.
    pub fn validate(mut self, check: impl Fn(&T, &mut Problems) + Send + Sync + 'static) -> Self {
        self.validate = Some(Arc::new(check));
        self
    }

    /// Refuses the start at `connect`, instead of warning, when a key was supplied that no section
    /// read: the init hook fails with a [`ConfigError`] listing each such key with its origin.
    ///
    /// A `T` with a `#[serde(flatten)]` field reads every key at that field's level, so a misspelt
    /// key there is neither refused nor warned about.
    ///
    /// Over a configuration with an [`Env::process()`](crate::Env::process) that has no prefix,
    /// `wire()` refuses the module instead: every process has variables nothing reads, so the start
    /// could not succeed. Give the `Env` a prefix.
    pub fn deny_unread(mut self) -> Self {
        self.deny_unread = true;
        self
    }
}

impl<T> Module for ConfigModule<T>
where
    T: DeserializeOwned + Clone + Send + Sync + 'static,
{
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn settings(&self) -> ModuleSettings {
        ModuleSettings::new().with("deny_unread", self.deny_unread)
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        let refused = self.deny_unread && self.config.loaded.unprefixed_process;
        let outcome = self.section.register(m).and_then(|value| match &self.validate {
            Some(check) => {
                let mut problems = Problems::new();
                check(&value, &mut problems);
                if problems.is_empty() {
                    Ok(value)
                } else {
                    Err(ConfigError { header: String::from("configuration is invalid"), problems, blocked: Default::default() })
                }
            }
            None => Ok(value),
        });
        m.try_value(if refused { Err(unprefixed_process(outcome)) } else { outcome });
        m.export::<T>();

        let config = self.config.clone();
        let deny = self.deny_unread;
        m.on_init(move || {
            let config = config.clone();
            async move { check_unread(&config, deny) }
        });
    }
}

/// The refusal of `deny_unread` over an `Env::process()` with no prefix, joined to whatever else
/// was already wrong. Every process has variables, `PATH` among them, that no section reads, so the
/// combination would refuse every start at `connect`; the refusal is made at `wire()` with the way
/// out.
fn unprefixed_process<T>(outcome: Result<T, ConfigError>) -> ConfigError {
    let mut error = match outcome {
        Ok(_) => ConfigError { header: String::from("configuration is invalid"), problems: Problems::new(), blocked: Default::default() },
        Err(error) => error,
    };
    error.problems.at("", "give `Env::process()` a prefix to combine it with `deny_unread`");
    error
}

/// Runs at `connect`, after every module has registered and read its sections.
fn check_unread(config: &Config, deny: bool) -> Result<(), ConfigError> {
    let unread = config.unread();
    if unread.is_empty() {
        return Ok(());
    }
    if !deny {
        for (path, origin) in &unread {
            tracing::warn!(key = %path, origin = %origin, "configuration key was supplied but no module reads it");
        }
        return Ok(());
    }
    let mut problems = Problems::new();
    for (path, origin) in unread {
        problems.list.push(Problem { path, origin: Some(origin), message: String::from("no module reads this key"), flattened: false, truncated: false });
    }
    Err(ConfigError { header: String::from("configuration holds keys nothing reads"), problems, blocked: Default::default() })
}
