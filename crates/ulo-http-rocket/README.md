# ulo-http-rocket

Runs a [`ulo`](https://crates.io/crates/ulo) application inside a rocket server. The server, its
sockets and its own routes and middleware stay yours, and Ulo's controllers answer under the path you
mount them at.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-http = "=0.1.0-alpha.5"
ulo-http-rocket = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
rocket = "0.5.4"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs` serves one route of the host and one controller under `/api`:

```rust,no_run
use ulo::{App, controller, handlers, module};
use ulo_runtime_tokio::{Tokio, shutdown_signal};
use ulo_http_rocket::Embedded;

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

#[rocket::get("/")]
fn root() -> &'static str {
    "Hello from rocket!"
}

#[tokio::main]
async fn main() -> Result<(), ulo::BoxError> {
    let server = Embedded::new().nested_at("/api");
    let embedded = server.handle();
    let app = App::builder(AppModule).runtime(Tokio::current()).wire()?.connect().await?.bind(server).listen().await?;

    let figment = rocket::Config::figment().merge(("port", 3000));
    let host = rocket::custom(figment)
        .mount("/", rocket::routes![root])
        .mount("/api", ulo_http_rocket::routes(&embedded));
    ulo_http_rocket::run(app, &embedded, host, shutdown_signal()).await?;
    Ok(())
}
```

`cargo run`, then:

```bash
curl http://127.0.0.1:3000/api/hello
curl http://127.0.0.1:3000/
```

The answers are `Hello from ulo!` and `Hello from rocket!`. Ctrl-C stops both.

## Will it work for me

- **Rust 1.89 or later**.
- rocket 0.5.4 or later in the 0.5 series. No Cargo features.
- A WebSocket gateway can share the port, over HTTP/1.1.
- Request bodies are buffered up to the app's limit, not streamed, and every request reaches the
  app as HTTP/1.1.
- A request the app does not route can be handed back to rocket's lower-ranked routes.

## Where to go next

- [API docs](https://docs.rs/ulo-http-rocket): what the adapter supports, the forward and shutdown.
- [`ulo-http`](https://crates.io/crates/ulo-http): routes, extractors and errors.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
