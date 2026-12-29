//! Diesel stores for ulo: [`Postgres`], [`MySql`] and [`Sqlite`] as [`Store`](ulo_db::Store)s.
//! Each binds a deadpool pool of diesel-async connections, [`PgPool`], [`MySqlPool`] or
//! [`SqlitePool`], so a provider takes `Dep<PgPool>`, checks out a connection and queries it with
//! diesel-async's `RunQueryDsl`. SQLite's connection is diesel's own `SqliteConnection` inside
//! diesel-async's `SyncConnectionWrapper`. The connect, retry, close, health and migration-lock
//! policy is `ulo-db`'s, and [`DieselModule`] is its [`StoreModule`](ulo_db::StoreModule).
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-config = "=0.1.0-alpha.6"
//! ulo-db-diesel = { version = "=0.1.0-alpha.6", features = ["postgres"] }
//! diesel = "2"
//! diesel-async = "0.9"
//! diesel_migrations = "2"
//! ```
//!
//! ```
//! # #[cfg(feature = "postgres")]
//! # mod example {
//! use diesel_async::RunQueryDsl;
//! use ulo::{Dep, Module, ModuleDef, ModuleIdentity, injectable};
//! use ulo_config::Config;
//! use ulo_db_diesel::{DieselModule, PgPool, Postgres};
//!
//! #[injectable]
//! pub struct Maintenance {
//!     pool: Dep<PgPool>,
//! }
//!
//! impl Maintenance {
//!     pub async fn vacuum(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//!         let mut conn = self.pool.get().await?;
//!         diesel::sql_query("VACUUM").execute(&mut *conn).await?;
//!         Ok(())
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
//!         // The section `database` holds `url` and, optionally, `max_size` and
//!         // `wait_timeout_secs`: `DieselOptions`.
//!         m.import(DieselModule::<Postgres>::from_config(&self.config, "database"));
//!         m.provide::<Maintenance>();
//!     }
//! }
//! # }
//! ```
//!
//! Embedded migrations go through [`DieselMigrations`]:
//!
//! ```ignore
//! // reason: `embed_migrations!` reads a `migrations` directory beside the manifest at compile
//! // time, and this crate has none.
//! use diesel_migrations::{EmbeddedMigrations, embed_migrations};
//! use ulo::{Module, ModuleDef, ModuleIdentity};
//! use ulo_config::Config;
//! use ulo_db_diesel::{DieselMigrations, DieselModule, Postgres};
//!
//! const MIGRATIONS: EmbeddedMigrations = embed_migrations!();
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
//!         m.import(
//!             DieselModule::<Postgres>::from_config(&self.config, "database")
//!                 .migrate(DieselMigrations::new(MIGRATIONS)),
//!         );
//!     }
//! }
//! ```
//!
//! # Features
//!
//! `postgres`, `mysql` and `sqlite`, one per engine, each bringing its store. None is on by
//! default.
//!
//! # Runtime
//!
//! Every store needs the app to run on tokio, through `ulo-runtime-tokio`; any other runtime
//! fails `connect` with `ulo_db::UnsupportedRuntime` inside `ulo::Permanent`.
//!
//! diesel-async's Postgres and MySQL connections are async, so no query blocks a worker. SQLite
//! queries, the Postgres connect and the migrations run on the blocking pool of the runtime the
//! app was given: `ulo-db` hands that runtime to each store call (`ulo_db::given_runtime`), and the
//! store spawns through it rather than looking one up from the thread. The Postgres connect and the
//! migrations block on their futures with `futures_executor::block_on` on a thread of that pool,
//! never on a worker: a Postgres or MySQL future needs the runtime's workers to drive the
//! connection's I/O, and on a current-thread runtime the worker is the thread that would be parked,
//! so blocking there would deadlock. diesel-async's defaults for SQLite and for the migrations'
//! connection wrapper look a runtime up from the thread and build a hidden one wherever they find
//! none; this crate uses neither.
//!
//! # Errors
//!
//! deadpool's `build` connects nothing, so `create` makes no connection and `.lazy()` is
//! available. diesel-async's errors lose the SQLSTATE: wrong credentials and an unknown database
//! both arrive as `DatabaseError(Unknown, message)`, so the store tells a permanent failure from
//! a retryable one by the message. A server writing its messages in a language other than English
//! reports bad credentials in text the store does not recognise, and the start then retries them
//! to the connect bound.
//!
//! `validate` parses a Postgres URL with tokio-postgres's parser and a MySQL URL with
//! mysql_async's, the parsers diesel-async connects through. A SQLite location is a path,
//! `:memory:`, a `file:` URI or `sqlite://<path>`.
//!
//! # Migrations
//!
//! `.migrate(..)` runs `diesel_migrations`, which takes no lock, under `ulo-db`'s migration lock:
//! `pg_advisory_lock` and `GET_LOCK` on a session of their own, and for a SQLite file an OS lock
//! on `<file>.ulo-migrate.lock` beside it, which is left in place. The MySQL lock name is
//! `ulo-db-sqlx`'s, so a SQLx store and a Diesel store migrating one database take turns. A
//! migration using `CREATE INDEX CONCURRENTLY` can deadlock against a session waiting on the
//! advisory lock.
//!
//! The SQLite wait polls the file lock and makes its last attempt 10 ms before the bound, so that
//! its answer reaches `ulo-db`'s clock first. A lock freed in those last 10 ms is missed: the start
//! fails with the retryable lock timeout, and the restart takes the lock. A wait whose thread
//! panics is `Permanent` and logged at `error` with the panic's message.
//!
//! # TLS
//!
//! This store does not negotiate TLS. diesel-async connects Postgres with tokio-postgres's
//! `NoTls`, and this crate builds mysql_async without a TLS backend. `validate` therefore refuses
//! a Postgres URL that does not name `sslmode=disable`: `prefer` and an unset `sslmode`, which
//! reads as `prefer`, would connect in plain text even to a server that offers TLS. Write
//! `sslmode=disable` if plain text is intended. It also refuses a MySQL URL with
//! `require_ssl=true`. mysql_async reads no `ssl-mode` and refuses it as an unknown parameter.
//!
//! The server's side is not refused at registration. A MySQL server started with
//! `require_secure_transport=ON` answers a plain connection with "Connections using insecure
//! transport are prohibited", which is not on the permanent list, so the start retries it to the
//! `connect_within` bound and then fails. Use a network path that is private or encrypted outside
//! the connection, or a store that negotiates TLS, such as `ulo-db-sqlx`.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(all(doctest, feature = "sqlite"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod classify;
mod lock;
mod migrate;
mod options;
mod store;

pub use lock::DieselLock;
pub use migrate::DieselMigrations;
pub use options::DieselOptions;
#[cfg(feature = "sqlite")]
pub use store::Given;
#[cfg(feature = "mysql")]
pub use store::{MySql, MySqlPool};
#[cfg(feature = "postgres")]
pub use store::{PgPool, Postgres};
#[cfg(feature = "sqlite")]
pub use store::{Sqlite, SqlitePool};

/// The store module for this crate's stores: `DieselModule::<Postgres>`, `DieselModule::<MySql>`,
/// `DieselModule::<Sqlite>`.
///
/// A name for [`ulo_db::StoreModule`], whose page documents the builder: `from_config`,
/// `from_options`, `connect_within`, `retries`, `backoff`, `lazy`, `without_health_check`,
/// `migrate` and `migrate_within`.
pub type DieselModule<S> = ulo_db::StoreModule<S>;
