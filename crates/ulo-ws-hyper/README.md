# ulo-ws-hyper

A WebSocket server on a port of its own, for [`ulo-ws`](https://crates.io/crates/ulo-ws)
gateways declared `port = own`. A gateway that shares the HTTP server's port, which is the default,
does not need this crate.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-ws = "=0.1.0-alpha.5"
ulo-ws-hyper = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs`:

```rust,no_run
use ulo::{controller, handlers, module};
use ulo_ws::{Payload, WsModule};

#[controller]
struct ChatGateway;

#[handlers]
#[ulo_ws::gateway(path = "/chat", port = own)]
impl ChatGateway {
    #[ulo_ws::message("greet")]
    async fn greet(&self, name: Payload<String>) -> String {
        format!("Hello, {}!", name.0)
    }
}

#[module(imports = [WsModule::for_root()], controllers = [ChatGateway])]
struct AppModule;

fn main() -> Result<(), ulo::BoxError> {
    ulo_runtime_tokio::run(AppModule, ulo_ws_hyper::Server::new("127.0.0.1:9001"))?;
    Ok(())
}
```

`cargo run`, then connect with a WebSocket client such as [websocat](https://github.com/vi/websocat):

```bash
websocat ws://127.0.0.1:9001/chat
```

Send `{"event":"greet","id":1,"data":"Ada"}` and the answer is `{"id":1,"data":"Hello, Ada!"}`.

## Will it work for me

- **Rust 1.88** or later.
- HTTP/1.1 upgrades only.
- `tokio`, on by default: the tokio listener and the `Server` alias. To serve on smol, set
  `default-features = false` and name the server
  `ulo_ws_hyper::ServerOn::<ulo_listener_smol::SmolListener>`.

## Where to go next

- [API docs](https://docs.rs/ulo-ws-hyper): limits and how the server takes a gateway's settings.
- [`ulo-ws`](https://crates.io/crates/ulo-ws): gateways, sessions and the envelope.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
