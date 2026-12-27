# ulo-rpc-mqtt

Calls between services over an MQTT 5 broker, for applications built with
[`ulo`](https://crates.io/crates/ulo). Handlers are written once against
[`ulo-rpc`](https://crates.io/crates/ulo-rpc), and this crate is the link that carries them, each pattern a topic.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-rpc = "=0.1.0-alpha.5"
ulo-rpc-mqtt = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

Start an MQTT broker, here Mosquitto with anonymous clients allowed:

```bash
docker run --rm -p 1883:1883 eclipse-mosquitto:2.0.18 mosquitto -c /mosquitto-no-auth.conf
```

`src/main.rs` serves one handler, calls it through the broker and stops:

```rust,no_run
use std::sync::Arc;

use ulo::{App, BoxError, Signal, controller, handlers, module};
use ulo_rpc::{Payload, RpcClient, Server};
use ulo_rpc_mqtt::Mqtt;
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
    let app = app.bind(Server::new(Mqtt::url("mqtt://127.0.0.1:1883"))).listen().await?;
    let handle = app.handle();
    let serving = tokio::spawn(app.serve(std::future::pending::<Signal>()));

    let client = RpcClient::new(Mqtt::url("mqtt://127.0.0.1:1883"), Arc::new(runtime))?;
    let reply: String = client.request("greet", &"Ada").await?;
    println!("{reply}");

    handle.close(Signal::new("done")).await?;
    serving.await??;
    Ok(())
}
```

`cargo run` prints `Hello, Ada!` and exits.

## Will it work for me

- **Rust 1.88** or later, on tokio. TLS is always compiled in, for `mqtts://` URLs.
- MQTT 5 only, and shared subscriptions for instances to share the work.
- QoS 1 unless set. A publish is acknowledged before the handler runs, so a server that dies while
  handling a request leaves its caller to time out.

## Where to go next

- [API docs](https://docs.rs/ulo-rpc-mqtt): delivery, what the broker needs, reconnects and TLS.
- [Example 28](https://github.com/ulo-rs/ulo/tree/master/examples/28-rpc-links): one application over each link.
- [`ulo-rpc`](https://crates.io/crates/ulo-rpc): handlers, the server and the client.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
