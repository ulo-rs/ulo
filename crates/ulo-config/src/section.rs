use serde::de::DeserializeOwned;
use ulo::{ModuleDef, Secret};

use crate::config::Config;
use crate::error::ConfigError;

/// One section of the configuration read as `T`, the read every integration's `from_config`
/// makes at its own registration without knowing the application's type.
///
/// The read deserialises the section at `path` and keeps the secrets `T` holds. Each problem's path
/// is the full dotted path from the root, `database.pool` for the field `pool` of the section
/// `database`. A failure is kept inside the value; [`register`](Self::register) hands it to
/// `try_value`, so [`AppBuilder::wire`](ulo::AppBuilder::wire) reports it with every other wiring
/// error. Two sections are equal when their paths and outcomes are, so a module holding one keeps
/// its identity by value.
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
        Section { path: path.to_owned(), outcome, secrets }
    }
}

impl<T> Section<T> {
    /// A section that already holds its value, for a module built in code and a test that has no
    /// `Config`. Nothing is read, so it carries no secrets: register any the value holds with
    /// [`ModuleDef::secret`](ulo::ModuleDef::secret).
    pub fn from_value(path: impl Into<String>, value: T) -> Section<T> {
        Section { path: path.into(), outcome: Ok(value), secrets: Vec::new() }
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
    pub fn register(&self, m: &mut ModuleDef<'_>) -> Result<T, ConfigError>
    where
        T: Clone,
    {
        for secret in &self.secrets {
            m.secret(secret);
        }
        self.outcome.clone()
    }
}
