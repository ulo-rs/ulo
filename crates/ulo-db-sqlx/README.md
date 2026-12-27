# ulo-db-sqlx

SQLx for applications built with [`ulo`](https://crates.io/crates/ulo): a Postgres, MySQL or SQLite pool built from configuration, connected with
retries at startup, checked for health and closed at shutdown, and injected into any provider.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-config = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
ulo-db-sqlx = { version = "=0.1.0-alpha.5", features = ["sqlite"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs`:

```rust,no_run
use ulo::{App, BoxError, Dep, Module, ModuleDef, ModuleIdentity, Signal, injectable};
use ulo_config::{Config, Values};
use ulo_db_sqlx::sqlx::{self, SqlitePool};
use ulo_db_sqlx::{Sqlite, SqlxModule};
use ulo_runtime_tokio::Tokio;

#[injectable]
struct Clock {
    pool: Dep<SqlitePool>,
}

impl Clock {
    async fn now(&self) -> Result<String, sqlx::Error> {
        sqlx::query_scalar("select datetime('now')").fetch_one(&*self.pool).await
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
        m.import(SqlxModule::<Sqlite>::from_config(&self.config, "database"));
        m.provide::<Clock>();
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let config = Config::builder().source(Values::new().set("database.url", "sqlite:app.db?mode=rwc")).load();
    let app = App::builder(AppModule { config }).runtime(Tokio::current()).wire()?.connect().await?;
    println!("{}", app.get::<Clock>().await?.now().await?);
    app.close(Signal::new("done")).await?;
    Ok(())
}
```

`cargo run` creates `app.db` and prints the database's clock.

## Will it work for me

- **Rust 1.94** or later, on tokio.
- `postgres`, `mysql`, `sqlite`: one feature for each database, none on by default. `tls`, on by
  default: rustls with the platform's roots.
- Migrations run at startup under a lock, so one instance migrates.
- Name SQLx through this crate, `ulo_db_sqlx::sqlx`. Depend on `sqlx` itself only for
  `sqlx::migrate!`.

## Where to go next

- [API docs](https://docs.rs/ulo-db-sqlx): options, connecting, health checks and errors.
- [Example 35](https://github.com/ulo-rs/ulo/tree/master/examples/35-db-sqlx): a store in an application.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
