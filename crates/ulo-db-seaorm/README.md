# ulo-db-seaorm

SeaORM for applications built with [`ulo`](https://crates.io/crates/ulo): a `DatabaseConnection` over Postgres, MySQL or SQLite built from configuration, connected with
retries at startup, checked for health and closed at shutdown, and injected into any provider.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-config = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
ulo-db-seaorm = { version = "=0.1.0-alpha.6", features = ["sqlite"] }
sea-orm = "2"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs`:

```rust,no_run
use ulo::{App, BoxError, Dep, Module, ModuleDef, ModuleIdentity, Signal, injectable};
use ulo_config::{Config, Values};
use sea_orm::{DatabaseConnection, DbErr};
use ulo_db_seaorm::SeaOrmModule;
use ulo_runtime_tokio::Tokio;

#[injectable]
struct Status {
    db: Dep<DatabaseConnection>,
}

impl Status {
    async fn reachable(&self) -> Result<(), DbErr> {
        self.db.ping().await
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
        m.import(SeaOrmModule::from_config(&self.config, "database"));
        m.provide::<Status>();
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let config = Config::builder().source(Values::new().set("database.url", "sqlite:app.db?mode=rwc")).load();
    let app = App::builder(AppModule { config }).runtime(Tokio::current()).wire()?.connect().await?;
    app.get::<Status>().await?.reachable().await?;
    println!("connected");
    app.close(Signal::new("done")).await?;
    Ok(())
}
```

`cargo run` creates `app.db` and prints `connected`.

## Will it work for me

- **Rust 1.94** or later, on tokio. SeaORM 2.
- `postgres`, `mysql`, `sqlite`: one feature for each database, none on by default. `tls`, on by
  default.
- The database is chosen by the URL's scheme.
- Migrations run at startup under a lock.

## Where to go next

- [API docs](https://docs.rs/ulo-db-seaorm): options, connecting, health checks and errors.
- [Example 35](https://github.com/ulo-rs/ulo/tree/master/examples/35-db-sqlx): a store in an application, there SQLx's.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
