# ulo-listener-smol

smol's sockets for Ulo's hyper servers, with TLS through `futures-rustls`, so that HTTP and
WebSocket are served with no tokio runtime. A server names it as its listener type.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-http = "=0.1.0-alpha.5"
ulo-listener-smol = "=0.1.0-alpha.5"
ulo-runtime-smol = "=0.1.0-alpha.5"
ulo-http-hyper = { version = "=0.1.0-alpha.5", default-features = false }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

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
- hyper depends on tokio for its synchronisation types, so tokio is in the tree; no tokio runtime
  runs.
- TCP and TLS, inherited sockets included. No Unix domain sockets.

## Where to go next

- [API docs](https://docs.rs/ulo-listener-smol): TLS and what the listener supports.
- [`ulo-runtime-smol`](https://crates.io/crates/ulo-runtime-smol): the runtime.
- [Example 22](https://github.com/ulo-rs/ulo/tree/master/examples/22-http-on-smol): HTTP on smol.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
