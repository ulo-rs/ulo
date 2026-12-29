# ulo-runtime-tokio

The tokio runtime for applications built with [`ulo`](https://crates.io/crates/ulo): `run`, which builds a runtime and serves until
Ctrl-C or SIGTERM, and `Tokio::current()` for an application that has its own `#[tokio::main]`.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-http = "=0.1.0-alpha.6"
ulo-http-hyper = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs`, with no `#[tokio::main]`:

```rust,no_run
use ulo::{controller, handlers, module};

#[controller]
struct HelloController;

#[handlers]
impl HelloController {
    #[ulo_http::get("/hello")]
    fn hello(&self) -> &'static str {
        "Hello from ulo!"
    }
}

#[module(controllers = [HelloController])]
struct AppModule;

fn main() -> Result<(), ulo::BoxError> {
    ulo_runtime_tokio::run(AppModule, ulo_http_hyper::Server::new("127.0.0.1:3000"))?;
    Ok(())
}
```

`cargo run`, then `curl http://127.0.0.1:3000/hello`, which answers `Hello from ulo!`. Ctrl-C stops it.

## Will it work for me

- **Rust 1.88** or later. No Cargo features.
- Inside `#[tokio::main]`, give the builder `.runtime(Tokio::current())` and `serve` the future from
  `shutdown_signal()`.
- A tokio application needs this crate: the core names no runtime.

## Where to go next

- [API docs](https://docs.rs/ulo-runtime-tokio): `run`, signals, spawning and testing.
- [Example 01](https://github.com/ulo-rs/ulo/tree/master/examples/01-hello): the smallest application.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
