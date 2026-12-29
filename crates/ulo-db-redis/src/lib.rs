//! The Redis store for ulo: [`Redis`] as a [`Store`](ulo_db::Store) binding redis-rs's
//! `ConnectionManager` bare, so a provider takes `Dep<ConnectionManager>`, clones it and runs
//! commands on the clone. The connect, retry, close and health policy is `ulo-db`'s, and
//! [`RedisModule`] is its [`StoreModule`](ulo_db::StoreModule).
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-config = "=0.1.0-alpha.6"
//! ulo-db-redis = "=0.1.0-alpha.6"
//! redis = { version = "1", features = ["tokio-comp", "connection-manager"] }
//! ```
//!
//! ```
//! use redis::AsyncCommands;
//! use redis::aio::ConnectionManager;
//! use ulo::{Dep, Module, ModuleDef, ModuleIdentity, injectable};
//! use ulo_config::Config;
//! use ulo_db_redis::RedisModule;
//!
//! #[injectable]
//! pub struct Counter {
//!     redis: Dep<ConnectionManager>,
//! }
//!
//! impl Counter {
//!     pub async fn bump(&self) -> redis::RedisResult<i64> {
//!         let mut connection = (*self.redis).clone();
//!         connection.incr("hits", 1).await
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
//!         // The section `redis` holds `url` and, optionally, `connection_timeout_secs` and
//!         // `response_timeout_secs`: `RedisOptions`.
//!         m.import(RedisModule::from_config(&self.config, "redis"));
//!         m.provide::<Counter>();
//!     }
//! }
//! ```
//!
//! # Connecting
//!
//! The manager is built with `ConnectionManager::new_lazy_with_config`, which connects nothing; the
//! first command makes the connection. `create` therefore cannot fail on an unreachable server, the
//! store offers `.lazy()`, and otherwise the start's first ping is the first connection, retried
//! under `connect_within`. A wrong password is `Permanent` and ends the start at its first attempt.
//! The store has no `.migrate(..)`.
//!
//! The manager's own reconnect retries are off, so `ulo-db`'s loop is the one retry policy. The
//! setting governs every reconnect as well as the first connection, but a brief outage costs one
//! failed command at every setting and recovery takes the same time, so the library's retries add
//! only a longer wait before a failure: a wrong password fails in 2 ms at 0, 1.2 s at 3 and 9.5 s
//! at redis-rs's default of 6.
//!
//! `close` does not close the connection. `ConnectionManager` has no close of its own: `close`
//! drops the module's clone, and the connection ends when the last clone drops. A provider
//! holding a `Dep<ConnectionManager>`, or any other clone, keeps the connection open, and usable,
//! past shutdown until it drops that clone.
//!
//! # Cargo features
//!
//! - `tls`: `rediss://`, through rustls with the webpki roots.
//! - `smol-comp`: compiles redis-rs's `smol-comp` in beside `tokio-comp`, so that the crate can
//!   pin redis-rs's runtime preference to tokio (below). It compiles rustls in too.
//!
//! # The runtime preference
//!
//! The crate enables redis-rs's `tokio-comp` alone. An unrelated crate in the build can still
//! compile `smol-comp` in, and redis-rs then chooses a runtime through a process-global
//! preference: `prefer_tokio()` or `prefer_smol()` if some crate set one, otherwise tokio where a
//! tokio context exists. Absent a preference the choice is tokio here, because the connection is
//! made on the app's runtime after `ulo-db`'s check that it is tokio's.
//!
//! redis-rs 1.7.1 defines `prefer_tokio()` only when both features are compiled in, and offers no
//! read of the current preference. With this crate's `smol-comp` feature on, the crate calls
//! `prefer_tokio()` once per process and logs a refusal, another crate's preference having been
//! set first, at `warn`. With it off, nothing is called or logged, and a dependency that calls
//! `prefer_smol()` is not detected: redis-rs then spawns onto smol's global executor, not the app's
//! runtime.
//!
//! # TLS
//!
//! No test exercises `rediss://`, with or without the `tls` feature.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod options;
mod store;

pub use options::RedisOptions;
pub use store::Redis;

/// The store module for [`Redis`].
///
/// A name for [`ulo_db::StoreModule`], whose page documents the builder: `from_config`,
/// `from_options`, `connect_within`, `retries`, `backoff`, `lazy` and `without_health_check`.
pub type RedisModule = ulo_db::StoreModule<Redis>;
