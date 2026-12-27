# ulo-ws

WebSocket for applications built with [`ulo`](https://crates.io/crates/ulo): gateways with
connection hooks and per-connection sessions, messages routed by event name, and rooms and
broadcast. A gateway shares the HTTP server's port unless it asks for its own.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-ws = "=0.1.0-alpha.5"
ulo-http-hyper = "=0.1.0-alpha.5"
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
#[ulo_ws::gateway(path = "/chat")]
impl ChatGateway {
    #[ulo_ws::message("greet")]
    async fn greet(&self, name: Payload<String>) -> String {
        format!("Hello, {}!", name.0)
    }
}

#[module(imports = [WsModule::for_root()], controllers = [ChatGateway])]
struct AppModule;

fn main() -> Result<(), ulo::BoxError> {
    ulo_runtime_tokio::run(AppModule, ulo_http_hyper::Server::new("127.0.0.1:3000"))?;
    Ok(())
}
```

`cargo run`, then connect with a WebSocket client such as [websocat](https://github.com/vi/websocat):

```bash
websocat ws://127.0.0.1:3000/chat
```

Send `{"event":"greet","id":1,"data":"Ada"}` and the answer is `{"id":1,"data":"Hello, Ada!"}`.

## Will it work for me

- **Rust 1.88** or later. The crate names no runtime.
- A message is `{"event": .., "id": .., "data": ..}`, as JSON or MessagePack. A message without an
  `id` gets no answer unless it fails.
- Broadcast reaches one process. [`ulo-ws-redis`](https://crates.io/crates/ulo-ws-redis) carries it
  between processes.
- A protocol that does not fit the envelope is written as a `Gateway` by hand.

## Where to go next

- [API docs](https://docs.rs/ulo-ws): rooms, sessions, connection hooks and the envelope.
- [Example 24](https://github.com/ulo-rs/ulo/tree/master/examples/24-ws-rooms): rooms and broadcast.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
