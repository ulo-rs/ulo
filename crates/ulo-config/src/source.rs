use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;

use crate::format::{Format, dotenv};
use crate::problems::{Problem, Problems};
use crate::tree::{Node, Origin, Tree, Value};

mod sealed {
    pub trait Sealed {}
}

/// One layer of configuration, read by [`ConfigBuilder::load`](crate::ConfigBuilder::load).
///
/// Sealed: the sources are this crate's [`File`], [`DotEnv`], [`Env`], [`Values`],
/// and [`Defaults::of`]'s [`TypeDefaults`]. There is no remote source: a network read before
/// anything serves is not one `load` bounds or retries.
pub trait Source: sealed::Sealed {
    /// Reads the source. Never fails; a failure is recorded in the layer.
    fn read(&self) -> Layer;
}

/// What one source read produced: its values, each with its origin, and the failures of the read.
///
/// Opaque: only [`Source::read`] makes one and only
/// [`ConfigBuilder::load`](crate::ConfigBuilder::load) reads it.
pub struct Layer {
    pub(crate) tree: Tree,
    pub(crate) failures: Vec<SourceFailure>,
    /// Whether the layer is the whole process environment, read with no prefix.
    pub(crate) unprefixed_process: bool,
}

pub(crate) struct SourceFailure {
    /// The source as the report names it: a file's path, `.env`, the environment.
    pub(crate) source: String,
    pub(crate) problems: Problems,
}

impl Layer {
    fn of(tree: Tree) -> Layer {
        Layer { tree, failures: Vec::new(), unprefixed_process: false }
    }

    fn failed(source: &str, message: impl Into<String>) -> Layer {
        let mut problems = Problems::new();
        problems.at("", message);
        Layer::failed_with(source, problems)
    }

    fn failed_with(source: &str, problems: Problems) -> Layer {
        Layer { tree: Tree::empty(), failures: vec![SourceFailure { source: source.to_owned(), problems }], unprefixed_process: false }
    }
}

/// Reads a file's text, or answers the layer that records why it could not: a missing file is no
/// failure when `optional`, in which case the layer is empty.
fn read_text(path: &std::path::Path, optional: bool) -> Result<(Arc<str>, String), Layer> {
    let name = path.to_string_lossy().into_owned();
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(if optional { Layer::of(Tree::empty()) } else { Layer::failed(&name, "file not found") });
        }
        Err(error) => return Err(Layer::failed(&name, format!("file cannot be read: {error}"))),
    };
    match String::from_utf8(bytes) {
        Ok(text) => {
            let text = if text.starts_with('\u{feff}') { text['\u{feff}'.len_utf8()..].to_owned() } else { text };
            Ok((Arc::from(name), text))
        }
        Err(_) => Err(Layer::failed(&name, "file is not valid UTF-8")),
    }
}

/// The path a `.env` key or an environment variable name stands for: the name without `prefix`,
/// split at `separator`, each segment lowercased so `APP_HTTP__PORT` is `http.port`.
fn segments(name: &str, prefix: Option<&str>, separator: &str) -> Option<Vec<String>> {
    let rest = match prefix {
        Some(prefix) => name.strip_prefix(prefix)?,
        None => name,
    };
    let segments: Vec<String> = if separator.is_empty() {
        vec![rest.to_lowercase()]
    } else {
        rest.split(separator).filter(|segment| !segment.is_empty()).map(str::to_lowercase).collect()
    };
    if segments.iter().all(String::is_empty) { None } else { Some(segments) }
}

/// The defaults source: [`Defaults::of`] builds the layer that carries a type's `Default`.
///
/// `Defaults` is not itself a [`Source`]: a layer needs the type whose `Default` it carries, so
/// `.source(Defaults)` does not compile.
///
/// ```compile_fail
/// use ulo_config::{Config, Defaults};
///
/// let _ = Config::builder().source(Defaults);
/// ```
///
/// A section that wants defaults either goes through [`Defaults::of`] or writes `#[serde(default)]`
/// on the type or its fields, which serde fills when no source supplied the value.
#[derive(Clone, Copy, Debug, Default)]
pub struct Defaults;

impl Defaults {
    /// `T::default()` as a layer, read through serde the way a file's value is, so each value it
    /// supplies carries the origin `default` in a problem message. Added first, it is the bottom
    /// layer; every source added after it overrides it.
    ///
    /// ```
    /// use serde::{Deserialize, Serialize};
    /// use ulo_config::{Config, Defaults, Section, Values};
    ///
    /// #[derive(Clone, Debug, Deserialize, Serialize)]
    /// struct Http { host: String, port: u16 }
    ///
    /// impl Default for Http {
    ///     fn default() -> Self {
    ///         Http { host: "0.0.0.0".into(), port: 8080 }
    ///     }
    /// }
    ///
    /// let config = Config::builder()
    ///     .source(Defaults::of::<Http>())
    ///     .source(Values::new().set("port", 9000))
    ///     .load();
    /// let http = Section::<Http>::read(&config, "").value().cloned().unwrap();
    /// assert_eq!((http.host.as_str(), http.port), ("0.0.0.0", 9000));
    /// ```
    ///
    /// `T` is the type at the path the layer is placed at, the whole configuration unless
    /// [`at`](TypeDefaults::at) names a section.
    ///
    /// A section holding a [`Secret`](ulo::Secret) cannot use this: `Secret` has no `Serialize`,
    /// so `T: Serialize` fails to hold. A separate defaults type that leaves the secret out serves
    /// instead, as long as it serializes to the same paths.
    ///
    /// ```compile_fail
    /// use serde::{Deserialize, Serialize};
    /// use ulo::Secret;
    /// use ulo_config::Defaults;
    ///
    /// #[derive(Deserialize, Serialize)]
    /// struct Db { password: Secret<String> }
    ///
    /// impl Default for Db {
    ///     fn default() -> Self {
    ///         Db { password: Secret::new(String::new()) }
    ///     }
    /// }
    ///
    /// let _ = Defaults::of::<Db>();
    /// ```
    ///
    /// Such a section writes `#[serde(default)]` instead. The value serde fills in is not in the
    /// tree and carries no origin, and needs none: it is the type's own `Default`, which cannot
    /// fail to parse.
    ///
    /// A value that cannot be written as a tree, a map keyed by something other than a string
    /// among them, is a failure of the layer reported by `wire()`, not a panic. A `None` field is
    /// written as a null leaf, which an `Option` reads as `None`.
    pub fn of<T: Default + Serialize>() -> TypeDefaults {
        let value = serde_json::to_value(T::default()).map_err(|error| format!("{}'s default cannot be read as configuration: {error}", std::any::type_name::<T>()));
        TypeDefaults { value, path: Vec::new() }
    }
}

/// The source [`Defaults::of`] builds: a type's `Default` value as the bottom layer.
#[derive(Clone)]
pub struct TypeDefaults {
    value: Result<serde_json::Value, String>,
    path: Vec<String>,
}

/// The path only: the defaults are caller-supplied values.
impl fmt::Debug for TypeDefaults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypeDefaults").field("path", &self.path).finish_non_exhaustive()
    }
}

impl TypeDefaults {
    /// Places the defaults at the dotted `path` of the section that reads `T`: `"database"`,
    /// `"http.limits"`. The empty path, the default, is the whole configuration.
    pub fn at(mut self, path: &str) -> Self {
        self.path = path.split('.').filter(|segment| !segment.is_empty()).map(str::to_owned).collect();
        self
    }
}

impl sealed::Sealed for TypeDefaults {}

impl Source for TypeDefaults {
    fn read(&self) -> Layer {
        let value = match &self.value {
            Ok(value) => value,
            Err(message) => return Layer::failed("default", message.clone()),
        };
        let node = default_node(value);
        let mut tree = Tree::empty();
        if self.path.is_empty() {
            tree.root = Some(node);
        } else {
            tree.set(&self.path, node);
        }
        Layer::of(tree)
    }
}

fn default_node(value: &serde_json::Value) -> Node {
    use serde_json::Value as Json;

    let value = match value {
        Json::Null => Value::Null,
        Json::Bool(flag) => Value::Bool(*flag),
        Json::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
            (Some(n), _, _) => Value::Integer(i128::from(n)),
            (None, Some(n), _) => Value::Integer(i128::from(n)),
            (None, None, Some(n)) => Value::Float(n),
            (None, None, None) => Value::Null,
        },
        Json::String(text) => Value::String(text.clone()),
        Json::Array(items) => Value::Array(items.iter().map(default_node).collect()),
        Json::Object(entries) => Value::Table(entries.iter().map(|(key, item)| (key.clone(), default_node(item))).collect()),
    };
    Node { value, origin: Origin::Default }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Toml,
    Json,
    #[cfg(feature = "yaml")]
    Yaml,
}

/// A configuration file, required unless [`optional`](Self::optional).
///
/// The file is read when [`ConfigBuilder::load`](crate::ConfigBuilder::load) runs, from the path
/// as given, relative to the process's working directory. It must be UTF-8; a leading byte-order
/// mark is skipped. Every value carries the file, line and column it was written at. A file that
/// is missing, unreadable, not UTF-8 or malformed is a failure of the layer, reported with every
/// problem the parser found, and supplies no value.
#[derive(Clone, Debug)]
pub struct File {
    path: PathBuf,
    kind: Kind,
    optional: bool,
}

impl File {
    /// TOML 1.0, read with the `toml` crate's spans. A date or time is read as text in RFC 3339's
    /// form, whatever spelling the file used: `1979-05-27 07:32:00Z` is `1979-05-27T07:32:00Z`. A
    /// `String` field takes that text. An integer outside the `i128` range is a problem.
    pub fn toml(path: impl Into<PathBuf>) -> Self {
        File { path: path.into(), kind: Kind::Toml, optional: false }
    }

    /// Strict JSON (RFC 8259): no comments, no trailing commas, line and column per value. The top
    /// level must be an object, and a key written twice in one object is a problem naming both
    /// positions.
    pub fn json(path: impl Into<PathBuf>) -> Self {
        File { path: path.into(), kind: Kind::Json, optional: false }
    }

    /// YAML 1.2 by the core schema, behind the `yaml` feature. Anchors and aliases are bounded at
    /// 100,000 expanded nodes and a merge key (`<<`) is a problem naming its line. The top level
    /// must be a mapping, a file of more than one document is refused, and an empty file supplies
    /// nothing. A key must be a string, an integer, a float or a boolean: a null key (`~`), a
    /// sequence or mapping used as a key, and a key written twice in one mapping are problems
    /// naming their line. An integer outside the `i64` range reads as a float.
    ///
    /// A core-schema tag resolves a plain scalar: `!!str 123` is the string `123`, and `!!int foo`
    /// is a problem. A quoted scalar stays a string under any tag, and an application's own tag,
    /// `!mine`, is ignored.
    #[cfg(feature = "yaml")]
    pub fn yaml(path: impl Into<PathBuf>) -> Self {
        File { path: path.into(), kind: Kind::Yaml, optional: false }
    }

    /// A missing file is no failure, and supplies nothing. A file that exists and does not parse
    /// still is.
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }
}

impl File {
    fn format(&self) -> Format {
        match self.kind {
            Kind::Toml => Format::Toml,
            Kind::Json => Format::Json,
            #[cfg(feature = "yaml")]
            Kind::Yaml => Format::Yaml,
        }
    }
}

impl sealed::Sealed for File {}

impl Source for File {
    fn read(&self) -> Layer {
        let (name, text) = match read_text(&self.path, self.optional) {
            Ok(read) => read,
            Err(layer) => return layer,
        };
        match self.format().read(&text, &name) {
            Ok(tree) => Layer::of(tree),
            Err(problems) => Layer::failed_with(&name, problems),
        }
    }
}

/// A `.env` file in the subset the crate's own parser reads: `KEY=VALUE` with an optional `export `
/// prefix, single quotes literal, `\n`, `\"` and `\\` escapes in double quotes, `#` comments, no
/// expansion and no multi-line values. A key written twice in one file is a problem naming both
/// lines. A key holds only ASCII letters, digits, `_`, `.` and `-`. In an unquoted value a `#`
/// begins a comment only after whitespace, so `KEY=a#b` keeps the `#`. The file is read into the
/// layer and never into the process environment.
///
/// Its keys map to paths as [`Env`]'s do, through [`prefix`](Self::prefix) and
/// [`separator`](Self::separator), the later line overriding when two keys map to one path, and its
/// values are text read as [`Env`]'s are. Each value's origin is the file and its line.
#[derive(Clone, Debug)]
pub struct DotEnv {
    path: PathBuf,
    optional: bool,
    prefix: Option<String>,
    separator: String,
}

impl DotEnv {
    /// The `.env` file at `path`, read at [`ConfigBuilder::load`](crate::ConfigBuilder::load);
    /// required unless [`optional`](Self::optional), with no prefix and the separator `__`.
    pub fn file(path: impl Into<PathBuf>) -> Self {
        DotEnv { path: path.into(), optional: false, prefix: None, separator: String::from("__") }
    }

    /// A missing file is no failure, and supplies nothing. A file that exists and does not parse
    /// still is.
    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }

    /// Only keys starting with `prefix` are read, with the prefix removed. The match is
    /// case-sensitive.
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    /// The text in a key that separates the segments of a path, `__` by default. An empty
    /// separator makes the whole key, lowercased, one segment.
    pub fn separator(mut self, separator: impl Into<String>) -> Self {
        self.separator = separator.into();
        self
    }
}

impl sealed::Sealed for DotEnv {}

impl Source for DotEnv {
    fn read(&self) -> Layer {
        let (name, text) = match read_text(&self.path, self.optional) {
            Ok(read) => read,
            Err(layer) => return layer,
        };
        let entries = match dotenv::parse(&text, &name) {
            Ok(entries) => entries,
            Err(problems) => return Layer::failed_with(&name, problems),
        };
        let mut tree = Tree::empty();
        for entry in entries {
            let Some(path) = segments(&entry.key, self.prefix.as_deref(), &self.separator) else { continue };
            let origin = Origin::File { path: name.clone(), line: entry.line, column: 0 };
            tree.set(&path, Node { value: Value::Text(entry.value), origin });
        }
        Layer::of(tree)
    }
}

/// Environment variables, read from the process by [`Env::process`] or from a map a test passes.
///
/// A name loses its [`prefix`](Self::prefix), is split at the [`separator`](Self::separator) and is
/// lowercased into a path: `APP_HTTP__PORT` under the prefix `APP_` is `http.port`. Empty
/// segments are dropped, so `APP___X` is `x`. A variable whose name or value is not UTF-8 is left
/// out. A field whose serde name holds an uppercase letter, as under `rename_all = "camelCase"`,
/// cannot be reached, and when two names map to one path the later in byte order is used.
///
/// A value is text, which a typed read parses as the number or boolean the field asks for:
///
/// - A boolean is exactly `true` or `false`, and no value is trimmed.
/// - A variable set to nothing is the empty string and not an absent value, so an `Option<u16>`
///   fails on it.
/// - A list has no spelling: `a,b` into a `Vec` is a problem.
/// - Behind `#[serde(flatten)]`, `#[serde(untagged)]` or an internally tagged enum serde buffers the
///   value before the field's type is known, so the text stays a string and a number or boolean
///   field refuses it.
///
/// [`Env::process`] without a prefix reads every variable, `PATH` and `HOME` included, and each one
/// no section reads is warned about by [`ConfigModule`](crate::ConfigModule) at `connect`. A
/// `ConfigModule` over it that is [`deny_unread`](crate::ConfigModule::deny_unread) is refused at
/// `wire()`, since every process has variables no section reads. An application reading the
/// process environment names a prefix.
///
/// ```
/// use ulo_config::{Config, Env, Section};
///
/// let env = Env::from_map([("APP_HTTP__PORT", "8080"), ("HOME", "/root")]).prefix("APP_");
/// let config = Config::builder().source(env).load();
/// let port = Section::<u16>::read(&config, "http.port");
/// assert_eq!(port.value().ok(), Some(&8080));
/// ```
#[derive(Clone)]
pub struct Env {
    vars: Option<BTreeMap<String, String>>,
    prefix: Option<String>,
    separator: String,
}

/// Names only: a variable's value is whatever the deployment put there, a credential included.
impl fmt::Debug for Env {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = self.vars.as_ref().map(|vars| vars.keys().collect::<Vec<_>>());
        f.debug_struct("Env")
            .field("vars", &names)
            .field("prefix", &self.prefix)
            .field("separator", &self.separator)
            .finish()
    }
}

impl Env {
    /// The process environment, read when the builder loads, with no prefix and the separator
    /// `__`.
    pub fn process() -> Self {
        Env { vars: None, prefix: None, separator: String::from("__") }
    }

    /// The variables in `vars` in place of the process's, for a test or a value assembled in
    /// code; no prefix and the separator `__`. A name given twice keeps its last value.
    pub fn from_map<K, V>(vars: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        let vars = vars.into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        Env { vars: Some(vars), prefix: None, separator: String::from("__") }
    }

    /// Only variables starting with `prefix` are read, with the prefix removed, and a variable
    /// beginning with it that no section reads is warned about at `connect`. The match is
    /// case-sensitive.
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    /// The text in a name that separates the segments of a path, `__` by default. An empty
    /// separator makes the whole name, lowercased, one segment.
    pub fn separator(mut self, separator: impl Into<String>) -> Self {
        self.separator = separator.into();
        self
    }

    /// One variable by its full name, from the map or the process, ignoring the prefix: how
    /// `ulo-otel` reads the standard `OTEL_*` names from the `Env` it is given. `None` for a
    /// variable that is unset or, from the process, not UTF-8.
    pub fn var(&self, name: &str) -> Option<String> {
        match &self.vars {
            Some(vars) => vars.get(name).cloned(),
            None => std::env::var(name).ok(),
        }
    }
}

impl sealed::Sealed for Env {}

impl Source for Env {
    fn read(&self) -> Layer {
        // A name or value that is not UTF-8 cannot be a path or a configuration value, and is left
        // out rather than aborting the read the way `std::env::vars` would.
        let vars: BTreeMap<String, String> = match &self.vars {
            Some(vars) => vars.clone(),
            None => std::env::vars_os()
                .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
                .collect(),
        };
        let mut tree = Tree::empty();
        for (name, value) in vars {
            let Some(path) = segments(&name, self.prefix.as_deref(), &self.separator) else { continue };
            tree.set(&path, Node { value: Value::Text(value), origin: Origin::Variable { name } });
        }
        let mut layer = Layer::of(tree);
        layer.unprefixed_process = self.vars.is_none() && self.prefix.as_deref().is_none_or(str::is_empty);
        layer
    }
}

/// A value of a type a [`Values`] entry accepts, converted from `bool`, every integer type up to
/// 64 bits, `isize`, `usize`, `f32`, `f64`, `&str` and `String` through `From`.
///
/// `i128` and `u128` have no conversion: pass [`Scalar::Integer`], which holds any `i128`. A number
/// written as text is [`Scalar::String`], which an integer field refuses. `Debug` prints the variant
/// alone.
#[derive(Clone, PartialEq)]
pub enum Scalar {
    /// A boolean.
    Bool(bool),
    /// An integer, read by any integer field it fits and by a float field.
    Integer(i128),
    /// A float, read by an `f32` or `f64` field.
    Float(f64),
    /// Text, read by a string field. Unlike a variable's value it is not parsed as a number or
    /// boolean.
    String(String),
}

/// The kind only: the value is caller-supplied and may be a credential.
impl fmt::Debug for Scalar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Scalar::Bool(_) => "Scalar::Bool(..)",
            Scalar::Integer(_) => "Scalar::Integer(..)",
            Scalar::Float(_) => "Scalar::Float(..)",
            Scalar::String(_) => "Scalar::String(..)",
        })
    }
}

macro_rules! scalar_from {
    ($($ty:ty => $variant:ident as $cast:ty),* $(,)?) => {
        $(impl From<$ty> for Scalar {
            fn from(v: $ty) -> Self {
                Scalar::$variant(v as $cast)
            }
        })*
    };
}

scalar_from! {
    i8 => Integer as i128,
    i16 => Integer as i128,
    i32 => Integer as i128,
    i64 => Integer as i128,
    isize => Integer as i128,
    u8 => Integer as i128,
    u16 => Integer as i128,
    u32 => Integer as i128,
    u64 => Integer as i128,
    usize => Integer as i128,
    f32 => Float as f64,
    f64 => Float as f64,
}

impl From<bool> for Scalar {
    fn from(v: bool) -> Self {
        Scalar::Bool(v)
    }
}

impl From<&str> for Scalar {
    fn from(v: &str) -> Self {
        Scalar::String(v.to_owned())
    }
}

impl From<String> for Scalar {
    fn from(v: String) -> Self {
        Scalar::String(v)
    }
}

/// Values set in code, each at a dotted path: `Values::new().set("http.port", 8080)`.
///
/// Usually the last source, for what `main` decides itself: a port from a command-line flag, a
/// value a test pins. Each value's origin is [`Origin::Explicit`] with the path as written.
/// `Debug` prints the paths alone.
#[derive(Clone, Default)]
pub struct Values {
    entries: Vec<(String, Scalar)>,
}

/// Paths only, for the reason [`Env`]'s `Debug` prints names only.
impl fmt::Debug for Values {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let paths: Vec<&str> = self.entries.iter().map(|(path, _)| path.as_str()).collect();
        f.debug_struct("Values").field("paths", &paths).finish()
    }
}

impl Values {
    /// No values.
    pub fn new() -> Self {
        Values { entries: Vec::new() }
    }

    /// Sets `value` at the dotted `path`, making the tables on the way. A later `set` of the same
    /// path replaces the earlier one. An empty path sets nothing.
    ///
    /// The path takes no `[n]` index: `Values` sets keys and not array elements, and a section read
    /// would take `hosts[0]` as an element, so a path with a `[` or `]` in it is a failure of the
    /// source, reported by every section read.
    pub fn set(mut self, path: impl Into<String>, value: impl Into<Scalar>) -> Self {
        self.entries.push((path.into(), value.into()));
        self
    }
}

impl sealed::Sealed for Values {}

impl Source for Values {
    fn read(&self) -> Layer {
        let mut tree = Tree::empty();
        let mut problems = Problems::new();
        for (key, scalar) in &self.entries {
            if key.contains(['[', ']']) {
                problems.list.push(Problem {
                    path: key.clone(),
                    origin: Some(Origin::Explicit { key: key.clone() }),
                    message: String::from(
                        "a `Values` path names keys and takes no `[n]` index; a section read would take it as an array element",
                    ),
                    flattened: false,
                    truncated: false,
                });
                continue;
            }
            let path: Vec<String> = key.split('.').filter(|segment| !segment.is_empty()).map(str::to_owned).collect();
            let value = match scalar {
                Scalar::Bool(flag) => Value::Bool(*flag),
                Scalar::Integer(number) => Value::Integer(*number),
                Scalar::Float(number) => Value::Float(*number),
                Scalar::String(text) => Value::String(text.clone()),
            };
            tree.set(&path, Node { value, origin: Origin::Explicit { key: key.clone() } });
        }
        let mut layer = Layer::of(tree);
        if !problems.is_empty() {
            layer.failures.push(SourceFailure { source: String::from("values set in code"), problems });
        }
        layer
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Deserializer, Serialize};

    use super::{Defaults, Env, Values};
    use crate::config::Config;
    use crate::section::Section;

    /// A type whose own `Deserialize` refuses the empty string, so a default holding one fails the
    /// read and the problem has to name where the value came from.
    #[derive(Debug, Clone, PartialEq, Serialize)]
    struct Named(String);

    impl<'de> Deserialize<'de> for Named {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let text = String::deserialize(deserializer)?;
            if text.is_empty() { Err(serde::de::Error::custom("must not be empty")) } else { Ok(Named(text)) }
        }
    }

    #[derive(Debug, Clone, Deserialize, Serialize)]
    struct Service {
        name: Named,
        port: u16,
        label: Option<String>,
    }

    impl Default for Service {
        fn default() -> Self {
            Service { name: Named(String::new()), port: 8080, label: None }
        }
    }

    fn read(config: &Config, path: &str) -> Result<Service, String> {
        Section::<Service>::read(config, path).value().cloned().map_err(ToString::to_string)
    }

    /// A default the type itself refuses is reported with the origin `default`.
    #[test]
    fn a_default_shows_its_origin_in_a_problem() {
        let config = Config::builder().source(Defaults::of::<Service>()).load();
        let problem = read(&config, "").expect_err("the default name is empty");
        assert!(problem.contains("default: must not be empty"), "{problem}");
    }

    /// A value layered over a default replaces it and carries its own origin; a sibling the layer
    /// does not name stays the default.
    #[test]
    fn a_value_over_a_default_wins_and_names_itself() {
        let vars = [("NAME", "api"), ("PORT", "seventy")];
        let config = Config::builder().source(Defaults::of::<Service>()).source(Env::from_map(vars).separator("__")).load();
        let problem = read(&config, "").expect_err("the port is not a number");
        assert!(problem.contains("port at variable PORT"), "{problem}");
        assert!(!problem.contains("at default"), "{problem}");

        let config = Config::builder().source(Defaults::of::<Service>()).source(Values::new().set("name", "api")).load();
        let service = read(&config, "").expect("the name is set");
        assert_eq!((service.name, service.port, service.label), (Named("api".into()), 8080, None));
    }

    /// A `[n]` in a `Values` path is a failure of the source, reported by a section the key is not
    /// in.
    #[test]
    fn a_bracketed_values_path_is_a_reported_failure() {
        let config = Config::builder().source(Values::new().set("hosts[0]", "a").set("port", 80)).load();
        let section = Section::<u16>::read(&config, "port");
        let text = section.value().expect_err("the source failed").to_string();
        assert!(text.contains("hosts[0]") && text.contains("takes no `[n]` index"), "{text}");
        assert!(text.contains("value set for hosts[0]"), "{text}");
    }

    /// `u64` and `usize` convert, at every value of the type.
    #[test]
    fn unsigned_64_bit_values_convert_whole() {
        let config = Config::builder()
            .source(Values::new().set("n", u64::MAX).set("workers", 4_usize).set("m", i64::MIN))
            .load();
        assert_eq!(Section::<u64>::read(&config, "n").value().ok(), Some(&u64::MAX));
        assert_eq!(Section::<usize>::read(&config, "workers").value().ok(), Some(&4));
        assert_eq!(Section::<i64>::read(&config, "m").value().ok(), Some(&i64::MIN));
    }

    /// `at` places the defaults under a section's path.
    #[test]
    fn defaults_at_a_path_fill_that_section() {
        let config = Config::builder().source(Defaults::of::<Service>().at("svc")).source(Values::new().set("svc.name", "api")).load();
        assert_eq!(read(&config, "svc").expect("the section reads").port, 8080);
    }

    /// A map keyed by something that is not text cannot be a tree; the layer reports it.
    #[test]
    fn a_default_that_cannot_be_a_tree_is_a_reported_failure() {
        #[derive(Deserialize, Serialize)]
        struct Keyed {
            by_pair: std::collections::BTreeMap<(u8, u8), u8>,
        }
        impl Default for Keyed {
            fn default() -> Self {
                Keyed { by_pair: [((1, 2), 3)].into() }
            }
        }
        let config = Config::builder().source(Defaults::of::<Keyed>()).load();
        let problem = Section::<Keyed>::read(&config, "").value().map(drop).expect_err("the default is not a tree").to_string();
        assert!(problem.contains("default cannot be read as configuration"), "{problem}");
    }

    /// A source that fails with a message quoting the line it choked on. None of the shipped
    /// parsers writes such a message, so the failure is built here.
    struct Quoting;
    impl super::sealed::Sealed for Quoting {}
    impl super::Source for Quoting {
        fn read(&self) -> super::Layer {
            super::Layer::failed("app.toml", "cannot read `password = hunter2-sentinel`")
        }
    }

    #[derive(Debug, Deserialize)]
    struct Credentials {
        #[allow(dead_code)]
        password: ulo::Secret<String>,
    }

    /// A failed source's message goes through the pass that scrubs the section's problems.
    #[test]
    fn a_source_failure_quoting_a_secret_is_scrubbed() {
        let config = Config::builder().source(Quoting).source(Values::new().set("password", "hunter2-sentinel")).load();
        let error = Section::<Credentials>::read(&config, "").value().map(drop).expect_err("the source failed").clone();
        let rendered = format!("{error}{error:?}");
        assert!(!rendered.contains("hunter2-sentinel"), "{rendered}");
        assert!(error.problems().iter().any(|p| p.message() == "invalid value"));

        // Without the secret in the section the message is reported as written.
        let config = Config::builder().source(Quoting).load();
        let error = Section::<Credentials>::read(&config, "").value().map(drop).expect_err("the source failed").clone();
        assert!(error.problems().iter().any(|p| p.message().contains("hunter2-sentinel")));
    }
}
