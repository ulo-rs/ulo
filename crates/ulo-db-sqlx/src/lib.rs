//! SQLx stores for ulo: [`Postgres`], [`MySql`] and [`Sqlite`] as [`Store`](ulo_db::Store)s over
//! SQLx 0.9 with `runtime-tokio` alone. Each binds the library's own pool, `sqlx::PgPool`,
//! `sqlx::MySqlPool` or `sqlx::SqlitePool`, so a provider takes `Dep<PgPool>` and queries it with
//! SQLx directly. The connect, retry, close, health and migration-lock policy is `ulo-db`'s, and
//! [`SqlxModule`] is its [`StoreModule`](ulo_db::StoreModule).
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-config = "=0.1.0-alpha.6"
//! ulo-db-sqlx = { version = "=0.1.0-alpha.6", features = ["postgres"] }
//! # Only for `sqlx::migrate!`; see below.
//! sqlx = { version = "0.9", default-features = false, features = ["macros"] }
//! ```
//!
//! ```
//! # #[cfg(feature = "postgres")]
//! # mod example {
//! use ulo::{Dep, Module, ModuleDef, ModuleIdentity, injectable};
//! use ulo_config::Config;
//! use ulo_db_sqlx::sqlx::migrate::Migrator;
//! use ulo_db_sqlx::sqlx::{self, PgPool};
//! use ulo_db_sqlx::{Postgres, SqlxModule};
//!
//! static MIGRATOR: Migrator = sqlx::migrate!("./tests/migrations");
//!
//! #[injectable]
//! pub struct Notes {
//!     pool: Dep<PgPool>,
//! }
//!
//! impl Notes {
//!     pub async fn count(&self) -> Result<i64, sqlx::Error> {
//!         sqlx::query_scalar("select count(*) from notes").fetch_one(&*self.pool).await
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
//!         // `min_connections` and `acquire_timeout_secs`: `PgOptions`.
//!         m.import(SqlxModule::<Postgres>::from_config(&self.config, "database").migrate(&MIGRATOR));
//!         m.provide::<Notes>();
//!     }
//! }
//! # }
//! ```
//!
//! Every store needs the app to run on tokio, through `ulo-runtime-tokio`; any other runtime fails
//! `connect` with `ulo_db::UnsupportedRuntime` inside `ulo::Permanent`.
//!
//! # Features
//!
//! - `postgres`, `mysql`, `sqlite`: the engines, each bringing its store. None is on by default.
//! - `tls`, on by default: SQLx's `tls-rustls-ring-native-roots`, rustls over ring, the provider
//!   the rest of the workspace uses, with the platform's roots. `rumqttc` brings aws-lc-rs, so an
//!   application linking `ulo-rpc-mqtt` links both providers whatever this crate enables.
//!
//! # Naming SQLx
//!
//! This crate re-exports `sqlx`, and an application names it as `ulo_db_sqlx::sqlx`.
//! `ulo-db-seaorm` shares the workspace's one SQLx, and a second copy in a build is a different
//! `TypeId` with the same path, which `wire()` reports as a missing binding naming two versions of
//! one crate.
//!
//! `sqlx::migrate!` is a macro of SQLx's `macros` feature, which this crate does not enable, and
//! its expansion names `::sqlx::migrate` paths, which resolve only in a crate that depends on
//! `sqlx` under that name. The re-export supplies neither, so an application that embeds its
//! migrations depends on `sqlx` directly with `features = ["macros"]`; Cargo unifies that with the
//! `sqlx` this crate re-exports, so it is one crate.
//!
//! # Migrations
//!
//! `.migrate(..)` takes SQLx's `Migrator`, owned or `&'static`. SQLx's own `Migrator` takes a lock
//! on Postgres and MySQL and none on SQLite. `ulo-db`'s lock wraps it for all three, with the
//! primitive each engine supplies: `pg_advisory_lock`, `GET_LOCK` and an OS lock on
//! `<file>.ulo-migrate.lock`. SQLx's lock nests inside, under its own key.
//!
//! A `&'static Migrator` compares by its address, so two imports passing `&MIGRATOR` are one
//! module and two `static`s are two, even when they read one directory. An inline
//! `&sqlx::migrate!(..)` is a promoted constant whose address the compiler chooses, so it may
//! compare equal or unequal between builds; bind a `static`. Only identical bytes share an
//! address, so an equal address never names two different sets of migrations. An owned
//! `Migrator` has no address to compare, and `.migrate(..)` compares the call that set it, its
//! file, line and column: one migrator passed at two calls is refused at `wire()` as
//! `DifferingSettings`, and two migrators passed through one helper function's single call are
//! one module, the second import running the first's migrations.
//!
//! On Postgres and MySQL the lock pins one pooled connection while the migrator takes another, so
//! `max_connections` must be at least 2 when `.migrate(..)` is written; a pool of one fails the
//! start with a permanent error. A migration using `CREATE INDEX CONCURRENTLY` can deadlock against
//! a session waiting on an advisory lock.
//!
//! The SQLite wait polls the file lock every 50 ms and makes its last attempt 10 ms before the
//! bound, so that its answer reaches `ulo-db`'s clock first. A lock freed in those last 10 ms is
//! missed: the start fails with the retryable lock timeout, and the restart takes the lock. A wait
//! whose thread panics is `Permanent` and logged at `error` with the panic's message. The sidecar
//! file is never removed.
//!
//! # Pools
//!
//! The pool is lazy: `create` connects nothing and the start waits on `ping` under `.ready`. A pool
//! reports a refused connection as `PoolTimedOut` after its acquire timeout, so one attempt against
//! an unreachable server lasts `acquire_timeout_secs`, 5 s unless set (SQLx's own default is 30 s,
//! as long as the default total connect bound). A configuration error and a database error with
//! SQLSTATE class `28` or `3D000` (Postgres), `28000` or `42000` (MySQL) or SQLite's `CANTOPEN` are
//! `ulo::Permanent` and end the start at once, as do a `Tls` error (a TLS configuration SQLx cannot
//! use) and a server certificate rustls refuses (see TLS below); any other `Io`, `PoolTimedOut` and
//! `WorkerCrashed` are retried.
//!
//! SQLx opens a SQLite file read-write without creating it. `sqlite:data.db?mode=rwc` creates a
//! missing file, and a missing one without it fails the first ping as a permanent error. An
//! in-memory SQLite pool never reaps or retires a connection, since the database lives only while
//! one is open.
//!
//! SQLx's Postgres driver derives its SCRAM key on the thread that polls the connect. Against
//! `postgres:18` with `scram-sha-256` that holds the thread for a few milliseconds per connection,
//! so the connect stays on the polling thread.
//!
//! A TLS mode that verifies the server costs more: SQLx reads the platform's root certificates for
//! every connection it makes, on the same thread, whether or not the URL names a root certificate.
//! On macOS that holds the thread for 70 ms or more per connection, so a one-thread runtime stalls
//! for that long each time the pool grows.
//!
//! [`check_scheme`], [`validate_url`] and the classifiers [`is_permanent_error`] and
//! [`is_permanent_error_over_tcp`] are public for `ulo-db-seaorm`, which validates with SQLx's
//! option parser before SeaORM sees a URL and classifies the SQLx errors SeaORM carries.
//!
//! # TLS
//!
//! What is classified follows who can fix it. A server certificate rustls refuses is `Permanent`,
//! an unknown issuer and a name mismatch among them, so a start over a different CA or the wrong
//! name fails at its first attempt; an expired or not-yet-valid one stays retryable, since it reads
//! the local clock. A root certificate (`ssl-ca`, `sslrootcert`) that cannot be read or is not PEM
//! is `Permanent` too, under the modes that verify the server, found by `create`'s own read of the
//! named file; under the others SQLx reads no root certificate.
//!
//! The store reads no environment of its own: the root certificate comes through the options, in
//! the URL, which configuration can fill from its `Env` source like any other value. SQLx's option
//! parser reads the libpq variables itself, `PGSSLROOTCERT`, `PGSSLCERT` and `PGSSLKEY` among them,
//! and a certificate file named only there is SQLx's reading, not the store's, which `create`
//! cannot see. The classifier covers it: over a host and port, a file that is missing or unreadable
//! is `Permanent` at the first ping whatever the source of the path, since nothing else in a
//! connect reads a file. Over a Unix socket it stays retryable, a socket not yet created giving the
//! same error. MySQL's client certificate (`ssl-cert`, `ssl-key`) is read by SQLx alone, in every
//! TLS mode, and `create` does not check it: a missing one fails the first ping, `Permanent` over
//! a host and port. A root certificate that is expired is accepted: a trust anchor is not
//! validated as a certificate (RFC 5280 section 6.1), so it still verifies a server certificate
//! within its own validity.
//!
//! MySQL over TLS is tested against MySQL 8 with `ssl-mode=verify_identity`, where a different CA
//! and a plaintext connect are both refused, and MySQL 8's `caching_sha2_password` authenticates
//! over that channel with no RSA exchange. Postgres over TLS is not covered by any test of this
//! crate; SQLite has no TLS.
//!
//! # A `PoolConnection` moved off the runtime
//!
//! A `PoolConnection` returns to its pool through a task SQLx spawns in its `Drop`, and SQLx tests
//! for a tokio context at that spawn. Dropped on a thread with no tokio context, such as one user
//! code moved the connection to with `std::thread::spawn`:
//!
//! - With `runtime-tokio` alone, as this crate builds SQLx, the drop panics with "this
//!   functionality requires a Tokio context".
//! - If another crate in the build compiles SQLx's `runtime-smol` in beside it, the return task
//!   goes to smol's global executor, which starts threads the application did not ask for.
//!
//! The remedy in both is to drop the connection on a tokio thread, or to hold it in a task spawned
//! on the app's runtime.

// Both drop behaviours were measured by `ulo-db-sqlx-smol-probe`'s `tests/smol_drop.rs`, run
// with and without `runtime-smol`; the smol case saw the pool's `after_release` run on a thread
// named `smol-*`. The SCRAM figure is the longest tick gap over ten runs of the conformance
// suite's stall scenario (one-thread runtime, 5 ms ticker, 50 ms bound): 6.6 to 7.6 ms in release
// and in debug. The macOS root-certificate figure is `rustls_native_certs::load_native_certs` alone
// in release, 68 to 117 ms over eight calls loading 148 certificates; `import_root_certs` in
// sqlx-core 0.9.0's `net/tls/tls_rustls.rs` calls it in each handshake.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(all(doctest, feature = "sqlite"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
mod classify;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
pub use classify::{is_permanent_error, is_permanent_error_over_tcp};
mod migrate;
mod options;
#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "sqlite")]
mod sqlite;

pub use sqlx;

pub use options::{Engine, MySqlOptions, PgOptions, SqliteOptions, check_scheme, validate_url};
#[cfg(all(feature = "tls", any(feature = "postgres", feature = "mysql")))]
pub use options::check_url_root_cert;
#[cfg(feature = "mysql")]
pub use mysql::{MySql, MySqlLock, mysql_reaches_by_tcp};
#[cfg(feature = "postgres")]
pub use postgres::{PgLock, Postgres, pg_reaches_by_tcp};
#[cfg(feature = "sqlite")]
pub use sqlite::{Sqlite, SqliteLock};

/// The store module for this crate's stores: `SqlxModule::<Postgres>`, `SqlxModule::<MySql>`,
/// `SqlxModule::<Sqlite>`.
///
/// A name for [`ulo_db::StoreModule`], whose page documents the builder: `from_config`,
/// `from_options`, `connect_within`, `retries`, `backoff`, `lazy`, `without_health_check`,
/// `migrate` and `migrate_within`.
pub type SqlxModule<S> = ulo_db::StoreModule<S>;
