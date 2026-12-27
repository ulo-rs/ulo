# ulo-db

The database policy the Ulo store crates share: connecting, retrying, closing, the health check
and the migration lock. It names no driver, and an application does not list it.

Add a store crate, which brings this one: [`ulo-db-sqlx`](https://crates.io/crates/ulo-db-sqlx), [`ulo-db-diesel`](https://crates.io/crates/ulo-db-diesel),
[`ulo-db-seaorm`](https://crates.io/crates/ulo-db-seaorm), [`ulo-db-mongodb`](https://crates.io/crates/ulo-db-mongodb) or [`ulo-db-redis`](https://crates.io/crates/ulo-db-redis). A crate that writes a store of
its own depends on this one and implements `Store`, and `MigrationLock` to take migrations.

Rust 1.88 or later. API docs: [docs.rs](https://docs.rs/ulo-db).

## License

MIT. See [LICENSE](https://github.com/ulo-rs/ulo/blob/master/LICENSE).
