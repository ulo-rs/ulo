# ulo-db-mongodb

MongoDB for applications built with [`ulo`](https://crates.io/crates/ulo): a `mongodb::Client` built from configuration, connected with
retries at startup, checked for health and closed at shutdown, and injected into any provider.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-config = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
ulo-db-mongodb = "=0.1.0-alpha.5"
mongodb = "3"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

Start a MongoDB server:

```bash
docker run --rm -p 27017:27017 mongo:7
```

`src/main.rs`:

```rust,no_run
use ulo::{App, BoxError, Dep, Module, ModuleDef, ModuleIdentity, Signal, injectable};
use ulo_config::{Config, Values};
use mongodb::Client;
use mongodb::bson::{Document, doc};
use ulo_db_mongodb::MongoModule;
use ulo_runtime_tokio::Tokio;

#[injectable]
struct Events {
    client: Dep<Client>,
}

impl Events {
    async fn record(&self) -> mongodb::error::Result<u64> {
        let events = self.client.database("app").collection::<Document>("events");
        events.insert_one(doc! { "kind": "signup" }).await?;
        events.count_documents(doc! {}).await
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
        m.import(MongoModule::from_config(&self.config, "mongo"));
        m.provide::<Events>();
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let config = Config::builder().source(Values::new().set("mongo.uri", "mongodb://127.0.0.1:27017")).load();
    let app = App::builder(AppModule { config }).runtime(Tokio::current()).wire()?.connect().await?;
    println!("{} events", app.get::<Events>().await?.record().await?);
    app.close(Signal::new("done")).await?;
    Ok(())
}
```

`cargo run` against a new server prints `1 events`.

## Will it work for me

- **Rust 1.88** or later, on tokio. The MongoDB driver 3.
- TLS is compiled in by the driver.
- There are no migrations, since MongoDB has no migrator.
- A `mongodb+srv` URL resolves DNS while the application is being built.

## Where to go next

- [API docs](https://docs.rs/ulo-db-mongodb): options, connecting, health checks and errors.
- [Example 35](https://github.com/ulo-rs/ulo/tree/master/examples/35-db-sqlx): a store in an application, there SQLx's.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
