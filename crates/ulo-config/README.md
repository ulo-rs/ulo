# ulo-config

Typed configuration for applications built with [`ulo`](https://crates.io/crates/ulo). Files, `.env`, the environment and values
set in code are merged in the order you name them, and every missing or wrong value is reported at
once, with where it came from.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-config = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`app.toml`, beside `Cargo.toml`:

```toml
[http]
port = 8080
```

`src/main.rs`:

```rust,no_run
use serde::{Deserialize, Serialize};
use ulo::{App, BoxError, Module, ModuleDef, ModuleIdentity, Signal};
use ulo_config::{Config, ConfigModule, Defaults, Env, File};
use ulo_runtime_tokio::Tokio;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AppConfig {
    http: Http,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Http {
    port: u16,
}

struct AppModule {
    config: Config,
}

impl Module for AppModule {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(ConfigModule::<AppConfig>::new(&self.config));
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let config = Config::builder()
        .source(Defaults::of::<AppConfig>())
        .source(File::toml("app.toml"))
        .source(Env::process().prefix("APP_").separator("__"))
        .load();

    let app = App::builder(AppModule { config }).runtime(Tokio::current()).wire()?.connect().await?;
    println!("port {}", app.get::<AppConfig>().await?.http.port);
    app.close(Signal::new("done")).await?;
    Ok(())
}
```

`cargo run` prints `port 8080`, and `APP_HTTP__PORT=9000 cargo run` prints `port 9000`. A value of
the wrong type, such as `APP_HTTP__PORT=x`, stops the application at `wire()` with its path and the
source that set it.

## Will it work for me

- **Rust 1.88** or later.
- TOML, JSON and `.env` files, the environment and values from code. `yaml`: YAML 1.2 files, off by
  default.
- No source is read unless it is named: not the environment, and not a `.env` file.
- A module reads the whole tree as its own type, or one section of it by path.

## Where to go next

- [API docs](https://docs.rs/ulo-config): sources, sections, secrets and unread keys.
- [Example 33](https://github.com/ulo-rs/ulo/tree/master/examples/33-config): defaults, a file and the environment.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
