//! The SeaORM store for ulo: [`SeaOrm`] as a [`Store`](ulo_db::Store) binding
//! `sea_orm::DatabaseConnection`, over Postgres, MySQL or SQLite as the URL's scheme selects. A
//! provider takes `Dep<DatabaseConnection>` and queries it with SeaORM. The connect, retry, close,
//! health and migration-lock policy is `ulo-db`'s, and [`SeaOrmModule`] is its
//! [`StoreModule`](ulo_db::StoreModule).
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-config = "=0.1.0-alpha.5"
//! ulo-db-seaorm = { version = "=0.1.0-alpha.5", features = ["postgres"] }
//! sea-orm = "2"
//! sea-orm-migration = "2"
//! ```
//!
//! ```
//! use sea_orm::{DatabaseConnection, DbErr};
//! use sea_orm_migration::{MigrationTrait, MigratorTrait};
//! use ulo::{Dep, Module, ModuleDef, ModuleIdentity, injectable};
//! use ulo_config::Config;
//! use ulo_db_seaorm::{SeaOrmMigrations, SeaOrmModule};
//!
//! pub struct Migrator;
//!
//! impl MigratorTrait for Migrator {
//!     fn migrations() -> Vec<Box<dyn MigrationTrait>> {
//!         Vec::new()
//!     }
//! }
//!
//! #[injectable]
//! pub struct Status {
//!     db: Dep<DatabaseConnection>,
//! }
//!
//! impl Status {
//!     pub async fn reachable(&self) -> Result<(), DbErr> {
//!         self.db.ping().await
//!     }
//! }
//!
//! pub struct Root {
//!     config: Config,
//! }
//!
//! impl Module for Root {
//!     fn identity(&self) -> ModuleIdentity {
//!         ModuleIdentity::of_type::<Self>()
//!     }
//!
//!     fn register(&self, m: &mut ModuleDef<'_>) {
//!         // The section `database` holds `url` and, optionally, `max_connections`,
//!         // `min_connections` and `acquire_timeout_secs`: `SeaOrmOptions`.
//!         m.import(
//!             SeaOrmModule::from_config(&self.config, "database")
//!                 .migrate(SeaOrmMigrations::<Migrator>::new()),
//!         );
//!         m.provide::<Status>();
//!     }
//! }
//! ```
//!
//! # Features
//!
//! `postgres`, `mysql` and `sqlite` select the engines; with none on, the crate accepts no URL.
//! `tls`, on by default, is `ulo-db-sqlx`'s: SQLx over rustls with ring. The application depends on
//! `sea-orm` 2 itself for entities and queries, and Cargo unifies it with the SQLx the build
//! already holds.
//!
//! # URLs and secrets
//!
//! SeaORM's `Database::connect` writes the whole URL, password included, into its parse and
//! no-driver errors. The store therefore validates with SQLx's option parser, which SeaORM's SQL
//! drivers use underneath, after the scheme check it shares with `ulo-db-sqlx`, so no malformed URL
//! reaches `Database::connect`. The URL's password is registered as a secret, and the options'
//! `Debug` writes the URL redacted.
//!
//! # Connecting
//!
//! The pool is lazy on all three engines, so the start waits on `ping` unless the module is
//! `.lazy()`. An unset `acquire_timeout_secs` is 5 s on all three engines, as `ulo-db-sqlx`'s
//! pools wait, so against an unreachable server one attempt spends 5 s of `ulo-db`'s default 30 s
//! connect bound and `.retries` gets the attempts after it. An `acquire_timeout_secs` as long as
//! `connect_within` leaves one attempt the whole bound.
//!
//! SQLite is built through `ulo-db-sqlx`'s lazy pool and wrapped by
//! `SqlxSqliteConnector::from_sqlx_sqlite_pool`, because SeaORM's own SQLite connector queries
//! `sqlite_version()` while connecting (`sea-orm-migration` turns that feature on for every build)
//! and so would connect in `create`. The store's three pool options map onto SQLx's:
//! `max_connections` (1 when unset, as SeaORM's connector defaults it), `min_connections`, and
//! `acquire_timeout_secs` (5 s when unset, as `ulo-db-sqlx`'s pools). SeaORM's other
//! `ConnectOptions` knobs are not exposed and do not apply to the wrapped pool, so statement
//! logging follows SQLx's defaults. The store's `ping` makes the version check SeaORM's connector
//! would have made, and refuses a SQLite older than 3.35, which `RETURNING` needs, as `Permanent`.
//! An old SQLite therefore fails the start, or under `.lazy()` the first health check.
//!
//! Errors are classified by the table `ulo-db-sqlx` documents, read off the SQLx error SeaORM
//! carries.
//!
//! # Migrations
//!
//! [`SeaOrmMigrations`] runs `sea-orm-migration`'s `up` under `ulo-db`'s lock, taken with the
//! primitives `ulo-db-sqlx` supplies for each engine on the SQLx pool SeaORM holds. On Postgres and
//! MySQL the lock holds one pooled connection, so `max_connections` must be at least 2.
//!
//! # TLS
//!
//! A root certificate the URL names is read by `create` under the modes that verify the server,
//! as in `ulo-db-sqlx`, and one that cannot be read is `Permanent`. No test exercises a TLS
//! connection through this store: on Postgres and MySQL SeaORM builds its own SQLx pool, over the
//! SQLx and TLS features `ulo-db-sqlx` shares.
//!
//! # A pooled connection moved off the runtime
//!
//! SeaORM holds an SQLx pool, so what `ulo-db-sqlx` documents applies. An SQLx `PoolConnection`
//! dropped on a thread with no tokio context, such as one user code moved to a plain
//! `std::thread`, panics in its `Drop` with "this functionality requires a Tokio context" when SQLx
//! is built with `runtime-tokio` alone. If another crate in the build compiles SQLx's
//! `runtime-smol` in beside it, the connection returns to its pool through a task spawned on smol's
//! global executor, which starts threads the application did not ask for. The remedy is to drop
//! the connection on a tokio thread, or to hold it in a task spawned on the app's runtime.

// Both drop behaviours were measured by `ulo-db-sqlx-smol-probe`'s `tests/smol_drop.rs`.
// `tests/root_cert_env.rs` covers the classification of a certificate file that cannot be read,
// over a host and port and over a socket, against stubs that stop at the TLS opening.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(all(doctest, feature = "sqlite"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod migrate;
mod options;
mod store;

pub use migrate::{SeaOrmLock, SeaOrmMigrations};
pub use options::SeaOrmOptions;
pub use store::SeaOrm;

/// The store module for [`SeaOrm`].
///
/// A name for [`ulo_db::StoreModule`], whose page documents the builder: `from_config`,
/// `from_options`, `connect_within`, `retries`, `backoff`, `lazy`, `without_health_check`,
/// `migrate` and `migrate_within`.
pub type SeaOrmModule = ulo_db::StoreModule<SeaOrm>;
