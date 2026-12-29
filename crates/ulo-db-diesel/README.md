# ulo-db-diesel

Diesel for applications built with [`ulo`](https://crates.io/crates/ulo): a pool of diesel-async connections, for Postgres, MySQL or SQLite, built from configuration, connected with
retries at startup, checked for health and closed at shutdown, and injected into any provider.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-config = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
ulo-db-diesel = { version = "=0.1.0-alpha.6", features = ["sqlite"] }
diesel = "2"
diesel-async = "0.9"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs`:

```rust,no_run
use ulo::{App, BoxError, Dep, Module, ModuleDef, ModuleIdentity, Signal, injectable};
use ulo_config::{Config, Values};
use diesel_async::RunQueryDsl;
use ulo_db_diesel::{DieselModule, Sqlite, SqlitePool};
use ulo_runtime_tokio::Tokio;

#[injectable]
struct Hits {
    pool: Dep<SqlitePool>,
}

impl Hits {
    async fn record(&self) -> Result<usize, BoxError> {
        let mut conn = self.pool.get().await?;
        diesel::sql_query("create table if not exists hits (at text)").execute(&mut *conn).await?;
        Ok(diesel::sql_query("insert into hits values (datetime('now'))").execute(&mut *conn).await?)
    }
}

struct AppModule {
    config: Config,
}

impl Module for AppModule {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(DieselModule::<Sqlite>::from_config(&self.config, "database"));
        m.provide::<Hits>();
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let config = Config::builder().source(Values::new().set("database.url", "app.db")).load();
    let app = App::builder(AppModule { config }).runtime(Tokio::current()).wire()?.connect().await?;
    println!("{} row written", app.get::<Hits>().await?.record().await?);
    app.close(Signal::new("done")).await?;
    Ok(())
}
```

`cargo run` creates `app.db` and prints `1 row written`.

## Will it work for me

- **Rust 1.89** or later, on tokio.
- `postgres`, `mysql`, `sqlite`: one feature for each database, none on by default.
- SQLite needs the system's `libsqlite3`.
- Embedded migrations run at startup under a lock.

## Where to go next

- [API docs](https://docs.rs/ulo-db-diesel): options, connecting, health checks and errors.
- [Example 37](https://github.com/ulo-rs/ulo/tree/master/examples/37-db-diesel): a store in an application.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
