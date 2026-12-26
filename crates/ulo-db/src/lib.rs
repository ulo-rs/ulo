//! The database policy every ulo store module shares: connecting, retrying, closing, the health
//! check and the migration lock, written once over the core's readiness API. A driver crate
//! supplies a [`Store`] and names [`StoreModule`] for it; this crate names no driver and no lock
//! primitive.
//!
//! An application depends on a driver crate, not on this one: `ulo-db-sqlx`, `ulo-db-diesel`,
//! `ulo-db-seaorm`, `ulo-db-mongodb` or `ulo-db-redis`. Each names `StoreModule<S>` for its stores
//! (`SqlxModule<Postgres>`, `RedisModule`), and this crate's documentation is where the module's
//! builder, its errors and the migration lock are described. A crate writing a store of its own
//! depends on this one and implements [`Store`], and [`MigrationLock`] to take migrations:
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-config = "=0.1.0-alpha.5"
//! ulo-db = "=0.1.0-alpha.5"
//! ```
//!
//! The crate has no cargo features. A store `Memory`, read from the section `database`:
//!
//! ```
//! # use ulo::{BoxError, BoxFuture};
//! # use ulo_db::{Problems, Store};
//! # #[derive(Clone)]
//! # pub struct Client;
//! # pub struct Memory;
//! # impl Store for Memory {
//! #     const NAME: &'static str = "memory";
//! #     type Options = String;
//! #     type Client = Client;
//! #     fn create_connects(_: &String) -> bool { false }
//! #     fn validate(_: &String) -> Result<(), Problems> { Ok(()) }
//! #     fn create(_: &String) -> BoxFuture<'static, Result<Client, BoxError>> { Box::pin(async { Ok(Client) }) }
//! #     fn ping(_: &Client) -> BoxFuture<'static, Result<(), BoxError>> { Box::pin(async { Ok(()) }) }
//! #     fn close(_: Client) -> BoxFuture<'static, ()> { Box::pin(async {}) }
//! # }
//! use std::time::Duration;
//!
//! use ulo::{Module, ModuleDef, ModuleIdentity};
//! use ulo_config::Config;
//! use ulo_db::StoreModule;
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
//!         // `S::Options` read from the section `database`; `Dep<S::Client>` for every provider.
//!         m.import(
//!             StoreModule::<Memory>::from_config(&self.config, "database")
//!                 .connect_within(Duration::from_secs(10))
//!                 .backoff(Duration::from_millis(500)),
//!         );
//!     }
//! }
//! ```
//!
//! # Phases
//!
//! | Phase | What a store module does |
//! | --- | --- |
//! | `wire` | validates its options, records every problem, registers the URL and its password as secrets, contributes its check |
//! | `connect` | checks the runtime's name; creates the client through `spawn_with`; pings under `.ready`; runs migrations under the lock when asked |
//! | destroy | closes the client through `spawn_with` under the hook's bound |
//!
//! An app on a runtime that does not answer `"tokio"` fails `connect` with [`UnsupportedRuntime`]
//! inside [`ulo::Permanent`], so [`ulo::is_permanent`] tells it from the retryable start failures:
//! an unreachable database, a wait for another replica's migration lock that reached the bound,
//! and a lock step the store does not call permanent.
//!
//! # Several instances
//!
//! [`Module::keyed::<Q>()`](ulo::Module::keyed) requalifies a store module's exports as `T @ Q`:
//! two keyed modules give `Dep<PgPool, Primary>` and `Dep<PgPool, Analytics>` and contribute two
//! checks. A module read from a section names its check after the store and the section,
//! `postgres@database`, and one built with `from_options` after the store alone, `postgres`. A
//! store module keyed by the nearest keyed module on its import path, its own
//! `Module::keyed::<Q>()` or an application module's that imports it, appends that qualifier
//! written short, `postgres @ Primary`, so two keyed instances print apart whichever way they are
//! built. Two qualifiers whose short names are equal, `a::Primary` and `b::Primary`, print in full
//! (the rule of [`TypeName::colliding`](ulo::TypeName::colliding), which the wiring report uses)
//! and stay apart. A module imported by several keyed importers is one instance and reads the key
//! of the path that reached it first.

#![warn(missing_docs)]

mod connect;
mod error;
mod given;
mod health;
mod migrate;
mod module;
mod store;

pub use given::{Scoped, given_runtime, scoped};
pub use error::{LazyWithMigrations, LockTimedOut, MigrationFailed, UnsupportedRuntime};
pub use migrate::{MIGRATION_LOCK_KEY, MigrationLock, Migrations, MigratorIdentity};
pub use module::StoreModule;
pub use store::Store;
/// What [`Store::validate`] fails with, `ulo-config`'s own type, re-exported so a driver crate
/// implementing [`Store`] needs no `ulo-config` dependency of its own.
#[doc(no_inline)]
pub use ulo_config::Problems;
