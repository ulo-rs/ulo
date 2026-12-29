# ulo-runtime-smol

The smol runtime for applications built with [`ulo`](https://crates.io/crates/ulo), with no tokio runtime: `run`, which serves on
an executor it builds until Ctrl-C or SIGTERM, and `Smol` over an executor of your own.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-http = "=0.1.0-alpha.6"
ulo-listener-smol = "=0.1.0-alpha.6"
ulo-runtime-smol = "=0.1.0-alpha.6"
ulo-http-hyper = { version = "=0.1.0-alpha.6", default-features = false }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

A server on smol also needs `ulo-listener-smol`, and `ulo-http-hyper` without its default
features.

## First run

`src/main.rs`:

```rust,no_run
use ulo::{controller, handlers, module};
use ulo_listener_smol::SmolListener;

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
    ulo_runtime_smol::run(AppModule, ulo_http_hyper::ServerOn::<SmolListener>::new("127.0.0.1:3000"))?;
    Ok(())
}
```

`cargo run`, then `curl http://127.0.0.1:3000/hello`, which answers `Hello from ulo!`. Ctrl-C stops it.

## Will it work for me

- **Rust 1.88** or later. No Cargo features.
- gRPC, the databases, WebSocket broadcast over Redis and every RPC link but
  [`ulo-rpc-tcp-smol`](https://crates.io/crates/ulo-rpc-tcp-smol) need tokio.
- Libraries that call `tokio::spawn` or use tokio's sockets do not run here.

## Where to go next

- [API docs](https://docs.rs/ulo-runtime-smol): executors, signals and testing.
- [Example 22](https://github.com/ulo-rs/ulo/tree/master/examples/22-http-on-smol): HTTP on smol.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
