# ulo-rpc-nats

Calls between services over a NATS server, for applications built with
[`ulo`](https://crates.io/crates/ulo). Handlers are written once against
[`ulo-rpc`](https://crates.io/crates/ulo-rpc), and this crate is the link that carries them, each pattern a subject.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-rpc = "=0.1.0-alpha.5"
ulo-rpc-nats = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

Start a NATS server:

```bash
docker run --rm -p 4222:4222 nats:2.10
```

`src/main.rs` serves one handler, calls it through the broker and stops:

```rust,no_run
use std::sync::Arc;

use ulo::{App, BoxError, Signal, controller, handlers, module};
use ulo_rpc::{Payload, RpcClient, Server};
use ulo_rpc_nats::Nats;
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
    let app = app.bind(Server::new(Nats::url("nats://127.0.0.1:4222"))).listen().await?;
    let handle = app.handle();
    let serving = tokio::spawn(app.serve(std::future::pending::<Signal>()));

    let client = RpcClient::new(Nats::url("nats://127.0.0.1:4222"), Arc::new(runtime))?;
    let reply: String = client.request("greet", &"Ada").await?;
    println!("{reply}");

    handle.close(Signal::new("done")).await?;
    serving.await??;
    Ok(())
}
```

`cargo run` prints `Hello, Ada!` and exits.

## Will it work for me

- **Rust 1.88** or later, on tokio. TLS is always compiled in, for `tls://` URLs.
- **At most once.** NATS stores nothing, and JetStream is not used: a call made while no instance
  is subscribed fails `Unavailable`, and an event sent then is lost.
- Instances of one application share the work through a queue group.
- NATS server 2.2 or later, for message headers.

## Where to go next

- [API docs](https://docs.rs/ulo-rpc-nats): delivery, permissions, reconnects, TLS and the wire format.
- [Example 28](https://github.com/ulo-rs/ulo/tree/master/examples/28-rpc-links): one application over each link.
- [`ulo-rpc`](https://crates.io/crates/ulo-rpc): handlers, the server and the client.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
