# ulo-http-axum

Runs a [`ulo`](https://crates.io/crates/ulo) application inside an axum server. The server, its
sockets and its own routes and middleware stay yours, and Ulo's controllers answer under the path you
mount them at.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-http = "=0.1.0-alpha.6"
ulo-http-axum = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
axum = "0.8"
tokio = { version = "1", features = ["macros", "net", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs` serves one route of the host and one controller under `/api`:

```rust,no_run
use ulo::{App, controller, handlers, module};
use ulo_runtime_tokio::{Tokio, shutdown_signal};
use ulo_http_axum::Embedded;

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

#[tokio::main]
async fn main() -> Result<(), ulo::BoxError> {
    let server = Embedded::new().nested_at("/api");
    let embedded = server.handle();
    let app = App::builder(AppModule).runtime(Tokio::current()).wire()?.connect().await?.bind(server).listen().await?;

    let router = axum::Router::new()
        .route("/", axum::routing::get(|| async { "Hello from axum!" }))
        .nest_service("/api", embedded.service());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await?;
    ulo_http_axum::run(app, &embedded, axum::serve(listener, router), shutdown_signal()).await?;
    Ok(())
}
```

`cargo run`, then:

```bash
curl http://127.0.0.1:3000/api/hello
curl http://127.0.0.1:3000/
```

The answers are `Hello from ulo!` and `Hello from axum!`. Ctrl-C stops both.

## Will it work for me

- **Rust 1.88 or later**.
- axum 0.8. No Cargo features.
- A WebSocket gateway can share the port.
- A handler that reads the peer's address needs `HostLayer` around the app's service and
  `.peer_addr(true)`; the API docs show both.
- No TLS information reaches handlers, and a request the app does not route is answered by the app,
  not handed back to axum.

## Where to go next

- [API docs](https://docs.rs/ulo-http-axum): `HostLayer`, limits, what crosses from axum, and shutdown.
- [Example 21](https://github.com/ulo-rs/ulo/tree/master/examples/21-http-in-axum): an application inside axum, with its tests.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
