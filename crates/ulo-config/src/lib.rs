//! Layered configuration for a ulo application: TOML, JSON, YAML, `.env` files, the environment
//! and values set in code, merged into one tree whose every value knows where it came from, and
//! read as typed sections that report every problem at once.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-config = "=0.1.0-alpha.6"
//! ulo-runtime-tokio = "=0.1.0-alpha.6"
//! serde = { version = "1", features = ["derive"] }
//! tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
//! ```
//!
//! The application builds a [`Config`] in `main` from sources it names, each overriding the ones
//! before it, and hands it to the modules that read it. [`ConfigBuilder::load`] never fails: a
//! source that cannot be read or parsed is recorded inside the value and reported by
//! [`AppBuilder::wire`](ulo::AppBuilder::wire), together with every missing, ill-typed or invalid
//! value, one problem per line with its path and origin.
//!
//! ```
//! # use ulo_config::{Config, Defaults, DotEnv, Env, File, Values};
//! # #[derive(Default, serde::Serialize)]
//! # struct AppConfig {}
//! let config = Config::builder()
//!     .source(Defaults::of::<AppConfig>())
//!     .source(File::toml("config/app.toml"))
//!     .source(DotEnv::file(".env").optional())
//!     .source(Env::process().prefix("APP_").separator("__"))
//!     .source(Values::new().set("http.port", 8080))
//!     .load();
//! ```
//!
//! No source is found on its own: the process environment is read only by [`Env::process`], and a
//! `.env` file is read into the layer and never into the process environment.
//!
//! # Reading it
//!
//! [`ConfigModule<T>`](ConfigModule) reads the whole tree as the application's type `T` and binds
//! it, so a provider takes `Dep<T>`. [`Section<T>`](Section) reads one dotted path as `T`, which is
//! how an integration's `from_config(&config, "database")` reads its own options without knowing
//! the application's type. Both read through serde: `T` is any `DeserializeOwned` type, and
//! `#[serde(default)]`, `rename`, `flatten` and `untagged` mean what they mean elsewhere. serde
//! buffers what `flatten` and `untagged` read, which has two effects here: a number or boolean from
//! [`Env`] or [`DotEnv`], which is text, is refused by a typed field behind them, and a `flatten`
//! field counts every key at its level as read, a misspelt one included.
//!
//! ```
//! use serde::Deserialize;
//! use ulo::{App, Module, ModuleDef, ModuleIdentity};
//! use ulo_config::{Config, ConfigModule, Env};
//! use ulo_runtime_tokio::Tokio;
//!
//! #[derive(Clone, Debug, Deserialize)]
//! struct AppConfig {
//!     http: Http,
//! }
//!
//! #[derive(Clone, Debug, Deserialize)]
//! struct Http {
//!     port: u16,
//! }
//!
//! struct Root {
//!     config: Config,
//! }
//!
//! impl Module for Root {
//!     fn identity(&self) -> ModuleIdentity {
//!         ModuleIdentity::of_type::<Self>()
//!     }
//!
//!     fn register(&self, m: &mut ModuleDef<'_>) {
//!         m.import(ConfigModule::<AppConfig>::new(&self.config));
//!     }
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // `Env::process()` in an application; a map here, so the example reads no real variable.
//! let env = Env::from_map([("APP_HTTP__PORT", "8080")]);
//! let config = Config::builder().source(env.prefix("APP_")).load();
//! let app = App::builder(Root { config }).runtime(Tokio::current()).wire()?.connect().await?;
//! assert_eq!(app.get::<AppConfig>().await?.http.port, 8080);
//! # Ok(())
//! # }
//! ```
//!
//! A key that a source supplied and no section read is logged at `warn` by `ConfigModule` at
//! `connect`, with its origin, or refused under [`ConfigModule::deny_unread`]. An
//! [`Env::process`] with no prefix supplies every variable of the process, so every one no section
//! reads is reported, and `deny_unread` over one is refused at `wire()`.
//!
//! # Cargo features
//!
//! - `yaml`: [`File::yaml`], YAML 1.2 through `saphyr`. Off by default.
//!
//! # What an error prints
//!
//! A type or value problem is rendered from the kind of the value found and never the value, under
//! every path, buffered content behind `#[serde(flatten)]` and `#[serde(untagged)]` included. A
//! leaf type's own `Error::custom` message is printed as that type wrote it, except under the path
//! of a [`Secret`](ulo::Secret), where only the path and kind are printed. Under `flatten` or
//! `untagged` a `Secret` is still registered, and no path is known to be a secret's, so a message
//! its inner type raises is checked afterwards against the text of every secret the section
//! collected: a message containing one is replaced by `invalid value`. The match is on the exact
//! text, so a message that quotes the secret lowercased or otherwise transformed is printed as
//! written. It holds only for a secret whose inner type read its input as a scalar before it
//! failed. The same pass reads the messages of failed sources, which a parser may write with the
//! offending line quoted. A secret shorter than four characters is registered but matched against
//! no message, these or the graph's: a text that short is contained in most of them.
//!
//! Under `flatten` serde gives an error in the buffered content no key. Such a problem is reported
//! at the path and origin of the struct that holds the `flatten`, never at a sibling field's, and
//! [`Problem::flattened`] is `true` for it; its rendering ends with `(inside a flattened
//! section)`.
//!
//! # What a report holds
//!
//! The top-level keys of the type being read are sections, and each is read on its own. Every
//! problem in every section is reported. Within a section the report holds the problems found up
//! to the first error raised by a leaf type's own `Deserialize` (an `IpAddr` or a `Url` refusing a
//! string): serde stops there, and nothing outside serde can resume it. A missing field is one
//! problem, however the field's type reads its input.
//!
//! A section that ended on a leaf-type error cannot be given a value, nor can a missing section
//! whose type refuses the placeholder of a field (an `IpAddr` or a `Url` refuses an empty string).
//! serde's derive stops at the first missing field in declaration order, and the leaf types that
//! fail here also refuse a placeholder, so three cases follow:
//!
//! - A top-level section written under a `#[serde(alias)]` key that ends on a leaf-type error is
//!   also reported as `missing required field` under the field's real name.
//! - A missing section whose type refuses a placeholder hides the missing fields declared after
//!   it: with `database` and `cache` both missing, one is reported.
//! - The fields of a `#[serde(flatten)]` struct after a failed section are not reported.
//!
//! ```
//! # use serde::Deserialize;
//! # use ulo_config::{Config, Section};
//! # #[derive(Deserialize)]
//! # struct Url(#[allow(dead_code)] std::net::IpAddr);
//! # #[derive(Deserialize)]
//! # struct Database { #[allow(dead_code)] host: Url }
//! # #[derive(Deserialize)]
//! # struct Cache { #[allow(dead_code)] host: Url }
//! #[derive(Deserialize)]
//! struct App { #[allow(dead_code)] database: Database, #[allow(dead_code)] cache: Cache }
//!
//! let config = Config::builder().load();
//! let section = Section::<App>::read(&config, "");
//! let error = section.value().err().expect("both sections are missing");
//! assert_eq!(error.problems().len(), 1);
//! ```
//!
//! # A report the pass cap cut
//!
//! At most 2048 sections and missing fields are reported together. A read with more ends its
//! report with one final problem, for which [`Problem::truncated`] is `true`: an empty path, no
//! origin, and the message `the report stopped after N problems; fix these and read again`, N being
//! the number of problems before it. The error's header counts only the problems before the notice
//! and says so, `(2048 problems, truncated)`. A report that holds everything has no such problem.
//!
//! # Failed sources
//!
//! A failed source belongs to the whole [`Config`], not to a path: every section read reports
//! every source failure, whatever path it reads. Two modules reading two sections of a config whose
//! file did not parse each report that file's failure. A failed source supplies no value, so a
//! required value only it held is also reported as missing.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod config;
mod de;
mod error;
mod format;
mod module;
mod problems;
mod section;
mod source;
mod tree;

pub use config::{Config, ConfigBuilder};
pub use error::ConfigError;
pub use module::ConfigModule;
pub use problems::{Problem, Problems};
pub use section::Section;
pub use source::{Defaults, DotEnv, Env, File, Layer, Scalar, Source, TypeDefaults, Values};
pub use tree::Origin;
