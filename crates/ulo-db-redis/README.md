# ulo-db-redis

Redis for applications built with [`ulo`](https://crates.io/crates/ulo): a `ConnectionManager` built from configuration, connected with
retries at startup, checked for health and closed at shutdown, and injected into any provider.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-config = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
ulo-db-redis = "=0.1.0-alpha.5"
redis = { version = "1", features = ["tokio-comp", "connection-manager"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

Start a Redis server:

```bash
docker run --rm -p 6379:6379 redis:7
```

`src/main.rs`:

```rust,no_run
use ulo::{App, BoxError, Dep, Module, ModuleDef, ModuleIdentity, Signal, injectable};
use ulo_config::{Config, Values};
use redis::AsyncCommands;
use redis::aio::ConnectionManager;
use ulo_db_redis::RedisModule;
use ulo_runtime_tokio::Tokio;

#[injectable]
struct Counter {
    redis: Dep<ConnectionManager>,
}

impl Counter {
    async fn bump(&self) -> redis::RedisResult<i64> {
        let mut connection = (*self.redis).clone();
        connection.incr("hits", 1).await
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
        m.import(RedisModule::from_config(&self.config, "redis"));
        m.provide::<Counter>();
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let config = Config::builder().source(Values::new().set("redis.url", "redis://127.0.0.1:6379")).load();
    let app = App::builder(AppModule { config }).runtime(Tokio::current()).wire()?.connect().await?;
    println!("{} hits", app.get::<Counter>().await?.bump().await?);
    app.close(Signal::new("done")).await?;
    Ok(())
}
```

`cargo run` against a new server prints `1 hits`, and the next run `2 hits`.

## Will it work for me

- **Rust 1.88** or later, on tokio.
- `tls`: `rediss://` URLs. `smol-comp`: keeps the connection on tokio in a build where another crate
  enables redis-rs's own `smol-comp`. Both are off by default.
- A wrong password stops the startup at once; an unreachable server is retried.

## Where to go next

- [API docs](https://docs.rs/ulo-db-redis): options, connecting, health checks and errors.
- [Example 35](https://github.com/ulo-rs/ulo/tree/master/examples/35-db-sqlx): a store in an application, there SQLx's.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
