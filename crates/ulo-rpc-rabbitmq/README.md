# ulo-rpc-rabbitmq

Calls between services over RabbitMQ, for applications built with
[`ulo`](https://crates.io/crates/ulo). Handlers are written once against
[`ulo-rpc`](https://crates.io/crates/ulo-rpc), and this crate is the link that carries them, a queue per pattern.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-rpc = "=0.1.0-alpha.5"
ulo-rpc-rabbitmq = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

Start a RabbitMQ server:

```bash
docker run --rm -p 5672:5672 rabbitmq:4.1-alpine
```

`src/main.rs` serves one handler, calls it through the broker and stops:

```rust,no_run
use std::sync::Arc;

use ulo::{App, BoxError, Signal, controller, handlers, module};
use ulo_rpc::{Payload, RpcClient, Server};
use ulo_rpc_rabbitmq::RabbitMq;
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
    let app = app.bind(Server::new(RabbitMq::url("amqp://guest:guest@127.0.0.1:5672/%2f"))).listen().await?;
    let handle = app.handle();
    let serving = tokio::spawn(app.serve(std::future::pending::<Signal>()));

    let client = RpcClient::new(RabbitMq::url("amqp://guest:guest@127.0.0.1:5672/%2f"), Arc::new(runtime))?;
    let reply: String = client.request("greet", &"Ada").await?;
    println!("{reply}");

    handle.close(Signal::new("done")).await?;
    serving.await??;
    Ok(())
}
```

`cargo run` prints `Hello, Ada!` and exits.

## Will it work for me

- **Rust 1.88** or later, on tokio. `amqps://` selects TLS.
- **At least once**: a request or event whose server dies while handling it is delivered again, so
  handlers must be idempotent.
- An event whose handler fails is dropped, or dead-lettered where the queue has a policy for it.
- A reply over the broker's message size limit, 16 MiB by default on RabbitMQ 4.1, stops the
  server from consuming until it restarts.

## Where to go next

- [API docs](https://docs.rs/ulo-rpc-rabbitmq): delivery, drain, limits and the wire format.
- [Example 28](https://github.com/ulo-rs/ulo/tree/master/examples/28-rpc-links): one application over each link.
- [`ulo-rpc`](https://crates.io/crates/ulo-rpc): handlers, the server and the client.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
