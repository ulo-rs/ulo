# ulo-http-hyper

The HTTP server of [`ulo-http`](https://crates.io/crates/ulo-http), on hyper. It owns the listeners,
TLS included, and is the server to use when the application is not running inside another web
framework.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-http = "=0.1.0-alpha.5"
ulo-http-hyper = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs`:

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

`cargo run`, then:

```bash
curl http://127.0.0.1:3000/hello
```

The answer is `Hello from ulo!`. Ctrl-C stops the server.

## Will it work for me

- **Rust 1.88** or later.
- HTTP/1.0 and HTTP/1.1, HTTP/2 over TLS, and HTTP/2 without TLS (h2c) when the server enables it.
  No HTTP/3, and no WebSocket over HTTP/2.
- `tokio`, on by default: the tokio listener and the `Server` alias. To serve on smol, set
  `default-features = false`, add
  [`ulo-listener-smol`](https://crates.io/crates/ulo-listener-smol) and name the server
  `ulo_http_hyper::ServerOn::<ulo_listener_smol::SmolListener>`.

## Where to go next

- [API docs](https://docs.rs/ulo-http-hyper): TLS, timeouts, limits and shutdown.
- [Example 22](https://github.com/ulo-rs/ulo/tree/master/examples/22-http-on-smol): the same server on smol.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
