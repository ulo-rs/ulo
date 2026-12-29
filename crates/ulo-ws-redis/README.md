# ulo-ws-redis

Broadcast across processes for [`ulo-ws`](https://crates.io/crates/ulo-ws), over Redis Pub/Sub: a
message sent to a room reaches its members in every instance of the application. Handlers use
`Rooms` as they do in one process; only the module's `broadcast(..)` line changes.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-ws = "=0.1.0-alpha.6"
ulo-ws-redis = "=0.1.0-alpha.6"
ulo-http-hyper = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

Start a Redis server:

```bash
docker run --rm -p 6379:6379 redis:7
```

`src/main.rs`:

```rust,no_run
use ulo::{Dep, controller, handlers, module};
use ulo_ws::{BroadcastError, Payload, Rooms, WsCx, WsModule};
use ulo_ws_redis::Redis;

#[controller]
struct ChatGateway {
    rooms: Dep<Rooms>,
}

#[handlers]
#[ulo_ws::gateway(path = "/chat")]
impl ChatGateway {
    #[ulo_ws::message("join")]
    async fn join(&self, room: Payload<String>, cx: WsCx) {
        cx.conn().join(room.0).await;
    }

    #[ulo_ws::message("say")]
    async fn say(&self, text: Payload<String>) -> Result<(), BroadcastError> {
        self.rooms.to_room("lobby").emit("said", &text.0).await
    }
}

#[module(
    imports = [WsModule::for_root().broadcast(Redis::url("redis://127.0.0.1:6379"))],
    controllers = [ChatGateway]
)]
struct AppModule;

fn main() -> Result<(), ulo::BoxError> {
    let port = std::env::var("PORT").unwrap_or_else(|_| "3000".to_owned());
    ulo_runtime_tokio::run(AppModule, ulo_http_hyper::Server::new(format!("127.0.0.1:{port}")))?;
    Ok(())
}
```

Start two instances, `PORT=3000 cargo run` and `PORT=3001 cargo run`, and connect to each:

```bash
websocat ws://127.0.0.1:3000/chat
websocat ws://127.0.0.1:3001/chat
```

Send `{"event":"join","data":"lobby"}` on the first, then `{"event":"say","data":"hi"}` on the second.
The first receives `{"event":"said","data":"hi"}`.

## Will it work for me

- **Rust 1.88** or later, on tokio.
- Best effort: a broadcast published while a process's subscription is reconnecting is lost to that
  process.
- Room membership stays in each process; none is stored in Redis.
- An application that imports it needs Redis to start.

## Where to go next

- [API docs](https://docs.rs/ulo-ws-redis): ordering, the channels used and rolling deploys.
- [`ulo-ws`](https://crates.io/crates/ulo-ws): gateways, rooms and broadcast.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
