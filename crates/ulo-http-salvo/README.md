# ulo-http-salvo

Runs a [`ulo`](https://crates.io/crates/ulo) application inside a salvo server. The server, its
sockets and its own routes and middleware stay yours, and Ulo's controllers answer under the path you
mount them at.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-http = "=0.1.0-alpha.6"
ulo-http-salvo = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
salvo = "0.92"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs` serves one route of the host and one controller under `/api`:

```rust,no_run
use ulo::{App, controller, handlers, module};
use ulo_runtime_tokio::{Tokio, shutdown_signal};
use salvo::conn::TcpListener;
use salvo::{Listener, Router, Server, Service};
use ulo_http_salvo::{Closing, Embedded};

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

#[salvo::handler]
async fn root() -> &'static str {
    "Hello from salvo!"
}

#[tokio::main]
async fn main() -> Result<(), ulo::BoxError> {
    let server = Embedded::new().nested_at("/api");
    let embedded = server.handle();
    let app = App::builder(AppModule).runtime(Tokio::current()).wire()?.connect().await?.bind(server).listen().await?;

    let router = Router::new()
        .get(root)
        .push(Router::with_path("api/{**rest}").goal(ulo_http_salvo::handler(&embedded)));
    let acceptor = TcpListener::new("127.0.0.1:3000").bind().await;
    let host = Server::new(Closing::new(&embedded, acceptor));
    ulo_http_salvo::run(app, &embedded, host, Service::new(router), shutdown_signal()).await?;
    Ok(())
}
```

`cargo run`, then:

```bash
curl http://127.0.0.1:3000/api/hello
curl http://127.0.0.1:3000/
```

The answers are `Hello from ulo!` and `Hello from salvo!`. Ctrl-C stops both.

## Will it work for me

- **Rust 1.92 or later**.
- salvo 0.92. No Cargo features.
- The server is built over `Closing`, which stops accepting when the app starts to drain.
- A WebSocket gateway can share the port.
- No TLS information reaches handlers.

## Where to go next

- [API docs](https://docs.rs/ulo-http-salvo): what the adapter supports and shutdown.
- [`ulo-http`](https://crates.io/crates/ulo-http): routes, extractors and errors.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
