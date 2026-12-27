//! The MongoDB store for ulo: [`Mongo`] as a [`Store`](ulo_db::Store) binding
//! `mongodb::Client` bare, so a provider takes `Dep<mongodb::Client>` and uses the driver
//! directly. The connect, retry, close and health policy is `ulo-db`'s, and [`MongoModule`] is
//! its [`StoreModule`](ulo_db::StoreModule).
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-config = "=0.1.0-alpha.5"
//! ulo-db-mongodb = "=0.1.0-alpha.5"
//! mongodb = "3"
//! ```
//!
//! ```
//! use mongodb::Client;
//! use mongodb::bson::Document;
//! use ulo::{Dep, Module, ModuleDef, ModuleIdentity, injectable};
//! use ulo_config::Config;
//! use ulo_db_mongodb::MongoModule;
//!
//! #[injectable]
//! pub struct Events {
//!     client: Dep<Client>,
//! }
//!
//! impl Events {
//!     pub async fn record(&self, event: Document) -> mongodb::error::Result<()> {
//!         let events = self.client.database("app").collection::<Document>("events");
//!         events.insert_one(event).await.map(drop)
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
//!         // The section `mongo` holds `uri` and, optionally, `max_pool_size`,
//!         // `min_pool_size` and `app_name`: `MongoOptions`.
//!         m.import(MongoModule::from_config(&self.config, "mongo"));
//!         m.provide::<Events>();
//!     }
//! }
//! ```
//!
//! The crate is tokio-bound: the driver supports tokio alone in 3.x, so the app runs on
//! `ulo-runtime-tokio`.
//!
//! # Connecting
//!
//! Whether `create` connects is decided by the URI. `Client::with_options` connects nothing, but
//! `ClientOptions::parse` resolves a `mongodb+srv` URL's DNS inside `create`:
//!
//! | URI | `create` | Start | `.lazy()` |
//! | --- | --- | --- | --- |
//! | `mongodb://` | resolves nothing | the ping retries under `connect_within` | offered |
//! | `mongodb+srv://` | resolves DNS, retried by `ulo-db`'s loop under `connect_within` | one confirming ping after the loop | refused at registration, naming the scheme |
//!
//! The store has no `.migrate(..)`: MongoDB has no migrator.
//!
//! MongoDB has no unknown-database error, since it creates a database on first write. A database
//! named in the URI with no `authSource` becomes the authentication source and fails as
//! `Authentication`.
//!
//! # Authenticated deployments
//!
//! The driver derives a SCRAM key on the thread that polls the connect, and the store leaves it
//! there. In a release build that holds the thread for single milliseconds. In a debug build it
//! holds it for about 80 ms, so an application on a one-thread runtime in debug with
//! authentication sees a stall of that length: the driver's cost, not the store's. The driver
//! keeps the key for the life of the process, so later connections with the same credentials do
//! not derive it again.
//!
//! # An unreachable server
//!
//! One attempt lasts the driver's server selection timeout, 30 s unless the URI sets
//! `serverSelectionTimeoutMS`. The default `connect_within` is 30 s too, so a server that is down
//! gets one attempt; the driver looks for a server throughout it, so one that comes up in that time
//! is found. The start error then names the bound alone. A shorter `serverSelectionTimeoutMS` with
//! `.retries(..)` ends the start inside the bound, with the driver's reason.
//!
//! # TLS
//!
//! TLS is the driver's, set in the URI: `tls=true` verifies the server against the webpki roots,
//! and `tlsCAFile=<path>` against that file's certificates in their place. A `tlsCAFile` that
//! cannot be read is `Permanent`. A server certificate the driver refuses is not: the driver reports
//! it as a server selection timeout, so the start retries it to the `connect_within` bound, and a
//! `tlsCAFile` holding no certificate fails the same way. No test of this crate exercises a TLS
//! connection to MongoDB.

// The SCRAM figures: against a Mongo 5.0.6 server with a root user and `--auth`, over ten runs of
// the stall scenario (`connecting_does_not_stall_the_thread`, one-thread runtime, 5 ms ticker),
// the longest tick gap was 6.4 / 7.1 / 9.3 ms (min / median / max) in release and
// 75.7 / 78.0 / 87.2 ms in debug. The scenario itself runs without authentication, since the debug
// figure passes its 50 ms bound.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod options;
mod store;

pub use options::MongoOptions;
pub use store::Mongo;

/// The store module for [`Mongo`].
///
/// A name for [`ulo_db::StoreModule`], whose page documents the builder: `from_config`,
/// `from_options`, `connect_within`, `retries`, `backoff`, `lazy` and `without_health_check`.
pub type MongoModule = ulo_db::StoreModule<Mongo>;
