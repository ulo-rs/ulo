use serde::de::DeserializeOwned;
use ulo::{ModuleDef, Secret};

use crate::config::{Config, ConfigRef};
use crate::error::ConfigError;
use crate::problems::Problems;

/// One section of the configuration read as `T`, the read every integration's `from_config`
/// makes at its own registration without knowing the application's type.
///
/// The read deserialises the section at `path` and keeps the secrets `T` holds. Each problem's path
/// is the full dotted path from the root, `database.pool` for the field `pool` of the section
/// `database`. A failure is kept inside the value; [`register`](Self::register) hands it to
/// `try_value`, so [`AppBuilder::wire`](ulo::AppBuilder::wire) reports it with every other wiring
/// error. Two sections are equal when their paths, their outcomes and the secrets they collected
/// are, so a module holding one keeps its identity by value. A section from
/// [`from_value`](Self::from_value) collected none and differs from one read with the same value
/// when that value holds a [`Secret`].
///
/// ```
/// use serde::Deserialize;
/// use ulo_config::{Config, Section, Values};
///
/// #[derive(Clone, Debug, PartialEq, Deserialize)]
/// struct Database {
///     url: String,
///     pool: u32,
/// }
///
/// let config = Config::builder().source(Values::new().set("database.url", "postgres://db/app")).load();
/// let section = Section::<Database>::read(&config, "database");
/// let error = section.value().expect_err("`pool` is missing");
/// assert_eq!(error.problems().iter().next().map(|p| p.path()), Some("database.pool"));
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Section<T> {
    pub(crate) path: String,
    pub(crate) outcome: Result<T, ConfigError>,
    pub(crate) secrets: Vec<Secret<String>>,
    config: ConfigRef,
}

impl<T: DeserializeOwned> Section<T> {
    /// Reads the section at `path`, dotted: `"database"`, `"http.limits"`, with `[n]` after a name
    /// selecting an array element, `"replicas[0]"`. The empty path is the whole configuration.
    ///
    /// A path no source supplied reads as an absent value: a struct reports each required field
    /// missing, an `Option` reads `None`. Every leaf the read consumes is marked read on the
    /// [`Config`] and its clones.
    pub fn read(config: &Config, path: &str) -> Section<T> {
        let (outcome, secrets) = crate::de::section::<T>(config, path);
        config.note_section(path);
        Section { path: path.to_owned(), outcome, secrets, config: ConfigRef(Some(config.clone())) }
    }
}

impl<T> Section<T> {
    /// A section that already holds its value, for a module built in code and a test that has no
    /// `Config`. Nothing is read, so it carries no secrets: register any the value holds with
    /// [`ModuleDef::secret`](ulo::ModuleDef::secret).
    pub fn from_value(path: impl Into<String>, value: T) -> Section<T> {
        Section { path: path.into(), outcome: Ok(value), secrets: Vec::new(), config: ConfigRef::default() }
    }

    /// The dotted path the section was read at, or given to [`from_value`](Self::from_value).
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The value, or the error [`register`](Self::register) would record.
    pub fn value(&self) -> Result<&T, &ConfigError> {
        self.outcome.as_ref()
    }

    /// Registers every secret the section held with [`ModuleDef::secret`](ulo::ModuleDef::secret),
    /// so the graph's redaction replaces it in every error, and answers the value or the failure
    /// for [`ModuleDef::try_value`](ulo::ModuleDef::try_value).
    ///
    /// The secrets are the text of every [`Secret`] leaf the read met, whether the
    /// read succeeded or not.
    ///
    /// A failed source fails every section read from its configuration, and the report gives its
    /// problems once: the first section to register answers them with every section the
    /// configuration was read as, and each other section answers one problem naming the failed
    /// source, then its own problems.
    pub fn register(&self, m: &mut ModuleDef<'_>) -> Result<T, ConfigError>
    where
        T: Clone,
    {
        for secret in &self.secrets {
            m.secret(secret);
        }
        match &self.outcome {
            Ok(value) => Ok(value.clone()),
            Err(error) => Err(self.reported(error)),
        }
    }

    /// `error` with the failed sources' problems kept in the one section that reports them, which
    /// names every section blocked when it is printed: the others read after it registers.
    fn reported(&self, error: &ConfigError) -> ConfigError {
        let Some(config) = &self.config.0 else { return error.clone() };
        let sources = config.source_problems().min(error.problems.list.len());
        if sources == 0 {
            return error.clone();
        }
        let mut problems = error.problems.clone();
        if config.reports_failures(&self.path) {
            return ConfigError { header: error.header.clone(), problems, blocked: ConfigRef(Some(config.clone())) };
        }
        problems.list.drain(..sources);
        // The source is named here even though its problems are not: the section that carries them
        // may be one this report does not hold, its module having kept the error or being another
        // app's over the same `Config`.
        let mut blocked = Problems::new();
        blocked.at(self.path.as_str(), format!("blocked by {}, which failed to load", config.failed_sources().join(", ")));
        blocked.list.append(&mut problems.list);
        ConfigError { header: error.header.clone(), problems: blocked, blocked: ConfigRef::default() }
    }
}
