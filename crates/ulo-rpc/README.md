# ulo-rpc

Request-reply calls and fire-and-forget events between services built with
[`ulo`](https://crates.io/crates/ulo). A handler is written once, and a link crate decides how its
calls travel: TCP, UDP or a message broker.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-rpc = "=0.1.0-alpha.5"
ulo-rpc-tcp = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

`ulo-rpc-tcp` is one link. The table below lists the others.

## First run

`src/main.rs` serves one handler, calls it over TCP and stops:

```rust,no_run
use std::sync::Arc;

use ulo::{App, BoxError, Signal, controller, handlers, module};
use ulo_rpc::{Payload, RpcClient, Server};
use ulo_rpc_tcp::Tcp;
use ulo_runtime_tokio::Tokio;

#[controller]
struct Greeter;

#[handlers]
impl Greeter {
    #[ulo_rpc::message("greet")]
    async fn greet(&self, name: Payload<String>) -> String {
        format!("Hello, {}!", name.0)
    }
}

#[module(controllers = [Greeter])]
struct AppModule;

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let runtime = Tokio::current();
    let app = App::builder(AppModule).runtime(runtime.clone()).wire()?.connect().await?;
    let app = app.bind(Server::new(Tcp::new("127.0.0.1:4100"))).listen().await?;
    let handle = app.handle();
    let serving = tokio::spawn(app.serve(std::future::pending::<Signal>()));

    let client = RpcClient::new(Tcp::new("127.0.0.1:4100"), Arc::new(runtime))?;
    let reply: String = client.request("greet", &"Ada").await?;
    println!("{reply}");

    handle.close(Signal::new("done")).await?;
    serving.await??;
    Ok(())
}
```

`cargo run` prints `Hello, Ada!` and exits.

## Choosing a link

| Link | Delivery | Streams | Needs |
| --- | --- | --- | --- |
| [`ulo-rpc-tcp`](https://crates.io/crates/ulo-rpc-tcp), [`-tcp-smol`](https://crates.io/crates/ulo-rpc-tcp-smol) | at most once | yes | nothing |
| [`ulo-rpc-udp`](https://crates.io/crates/ulo-rpc-udp) | no guarantee | no | nothing |
| [`ulo-rpc-nats`](https://crates.io/crates/ulo-rpc-nats) | at most once | yes | a NATS server |
| [`ulo-rpc-redis`](https://crates.io/crates/ulo-rpc-redis) | at most once, to every instance | yes | a Redis server |
| [`ulo-rpc-mqtt`](https://crates.io/crates/ulo-rpc-mqtt) | a server that dies mid-call loses it | yes | an MQTT 5 broker |
| [`ulo-rpc-rabbitmq`](https://crates.io/crates/ulo-rpc-rabbitmq) | at least once | yes | RabbitMQ |
| [`ulo-rpc-kafka`](https://crates.io/crates/ulo-rpc-kafka) | may be read again | yes | a Kafka cluster |

## Will it work for me

- **Rust 1.88** or later. The crate names no runtime.
- Unary, server-streaming, client-streaming and bidirectional calls, as far as the link carries
  them. A handler the link cannot carry is refused at startup.
- Payloads are JSON unless the link is set to CBOR.

## Where to go next

- [API docs](https://docs.rs/ulo-rpc): handlers, extractors, the client, errors and how to write a link.
- [Example 25](https://github.com/ulo-rs/ulo/tree/master/examples/25-rpc-basics): calls and events by pattern.
- [Example 28](https://github.com/ulo-rs/ulo/tree/master/examples/28-rpc-links): one application over each link.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
