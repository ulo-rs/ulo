# ulo-http

HTTP for applications built with [`ulo`](https://crates.io/crates/ulo): routes, extractors,
responses, Server-Sent Events and middleware. It routes requests itself, so the same handlers behave
alike on every server: the hyper one that comes with Ulo, or an axum, actix-web, poem, rocket or
salvo application that hosts them.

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

`ulo-http` needs something to serve it: `ulo-http-hyper`, above, or one of the host crates below.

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

- **Rust 1.88** or later, with no Cargo features.
- A handler's failure is answered as an `application/problem+json` document.
- A request body is capped at 2 MiB unless the server or the route sets another limit.
- To serve inside an application you already have, use [`ulo-http-axum`](https://crates.io/crates/ulo-http-axum),
  [`ulo-http-actix`](https://crates.io/crates/ulo-http-actix),
  [`ulo-http-poem`](https://crates.io/crates/ulo-http-poem),
  [`ulo-http-rocket`](https://crates.io/crates/ulo-http-rocket) or
  [`ulo-http-salvo`](https://crates.io/crates/ulo-http-salvo) in place of `ulo-http-hyper`.

## Where to go next

- [API docs](https://docs.rs/ulo-http): the extractors and their failures, responses and errors.
- [Example 01](https://github.com/ulo-rs/ulo/tree/master/examples/01-hello): the smallest application, with its tests.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
