# ulo-http-actix

Runs a [`ulo`](https://crates.io/crates/ulo) application inside an actix-web server. The server, its
sockets and its own routes and middleware stay yours, and Ulo's controllers answer under the path you
mount them at.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-http = "=0.1.0-alpha.6"
ulo-http-actix = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
actix-web = "4"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs` serves one route of the host and one controller under `/api`:

```rust,no_run
use ulo::{App, controller, handlers, module};
use ulo_runtime_tokio::{Tokio, shutdown_signal};
use actix_web::{HttpServer, web};
use ulo_http_actix::Embedded;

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

    let host = {
        let embedded = embedded.clone();
        HttpServer::new(move || {
            actix_web::App::new()
                .route("/", web::get().to(|| async { "Hello from actix!" }))
                .service(ulo_http_actix::scope("/api", &embedded))
        })
        .bind(("127.0.0.1", 3000))?
    };
    ulo_http_actix::run(app, &embedded, host, shutdown_signal()).await?;
    Ok(())
}
```

`cargo run`, then:

```bash
curl http://127.0.0.1:3000/api/hello
curl http://127.0.0.1:3000/
```

The answers are `Hello from ulo!` and `Hello from actix!`. Ctrl-C stops both.

## Will it work for me

- **Rust 1.88 or later**.
- actix-web 4. HTTP/2 is served where actix-web's `http2` feature is on, which its defaults
  include. An HTTP/2 connection still open at shutdown holds it for the whole drain window.
- A WebSocket gateway cannot share the port: `listen()` refuses one.
- Values actix middleware puts on a request do not reach handlers unless a `forward` copy carries
  them, and response trailers are dropped.
- A call whose client has gone runs to its end before the disconnect is seen.

## Where to go next

- [API docs](https://docs.rs/ulo-http-actix): what the adapter supports, HTTP/2 and shutdown.
- [`ulo-http`](https://crates.io/crates/ulo-http): routes, extractors and errors.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
