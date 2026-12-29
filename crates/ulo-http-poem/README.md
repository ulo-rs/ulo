# ulo-http-poem

Runs a [`ulo`](https://crates.io/crates/ulo) application inside a poem server. The server, its
sockets and its own routes and middleware stay yours, and Ulo's controllers answer under the path you
mount them at.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-http = "=0.1.0-alpha.6"
ulo-http-poem = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
poem = "3.1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs` serves one route of the host and one controller under `/api`:

```rust,no_run
use ulo::{App, controller, handlers, module};
use ulo_runtime_tokio::{Tokio, shutdown_signal};
use poem::{Route, Server, get, listener::TcpListener};
use ulo_http_poem::Embedded;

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

#[poem::handler]
fn root() -> &'static str {
    "Hello from poem!"
}

#[tokio::main]
async fn main() -> Result<(), ulo::BoxError> {
    let server = Embedded::new().nested_at("/api");
    let embedded = server.handle();
    let app = App::builder(AppModule).runtime(Tokio::current()).wire()?.connect().await?.bind(server).listen().await?;

    let route = Route::new().at("/", get(root)).nest("/api", ulo_http_poem::endpoint(&embedded));
    let host = Server::new(TcpListener::bind("127.0.0.1:3000"));
    ulo_http_poem::run(app, &embedded, host, route, shutdown_signal()).await?;
    Ok(())
}
```

`cargo run`, then:

```bash
curl http://127.0.0.1:3000/api/hello
curl http://127.0.0.1:3000/
```

The answers are `Hello from ulo!` and `Hello from poem!`. Ctrl-C stops both.

## Will it work for me

- **Rust 1.88 or later**.
- poem 3.1. No Cargo features.
- A WebSocket gateway can share the port.
- Mount the app with `Route::nest`; `Route::at` with a wildcard leaves the prefix on the path.
- No TLS information reaches handlers, and an HTTP/1.1 call whose client has gone runs to its end.

## Where to go next

- [API docs](https://docs.rs/ulo-http-poem): what the adapter supports and shutdown.
- [`ulo-http`](https://crates.io/crates/ulo-http): routes, extractors and errors.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
