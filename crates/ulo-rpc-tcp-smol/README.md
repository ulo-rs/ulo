# ulo-rpc-tcp-smol

Calls between services over TCP on smol, for applications built with
[`ulo`](https://crates.io/crates/ulo). Handlers are written once against
[`ulo-rpc`](https://crates.io/crates/ulo-rpc), and this crate is the link that carries them, with no tokio runtime.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-rpc = "=0.1.0-alpha.5"
ulo-rpc-tcp-smol = "=0.1.0-alpha.5"
ulo-runtime-smol = "=0.1.0-alpha.5"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs` serves one handler, calls it over TCP and stops:

```rust,no_run
use std::sync::Arc;

use ulo::{App, BoxError, Signal, controller, handlers, module};
use ulo_rpc::{Payload, RpcClient, Server};
use ulo_rpc_tcp_smol::Tcp;
use ulo_runtime_smol::{Executor, Smol};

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

fn main() -> Result<(), BoxError> {
    let executor = Arc::new(Executor::new());
    let smol = Smol::new(executor.clone());
    let runtime = smol.clone();

    smol.block_on(async move {
        let app = App::builder(AppModule).runtime(runtime.clone()).wire()?.connect().await?;
        let app = app.bind(Server::new(Tcp::new("127.0.0.1:4100"))).listen().await?;
        let handle = app.handle();
        let serving = executor.spawn(app.serve(std::future::pending::<Signal>()));

        let client = RpcClient::new(Tcp::new("127.0.0.1:4100"), Arc::new(runtime))?;
        let reply: String = client.request("greet", &"Ada").await?;
        println!("{reply}");

        handle.close(Signal::new("done")).await?;
        serving.await?;
        Ok::<_, BoxError>(())
    })??;
    Ok(())
}
```

`cargo run` prints `Hello, Ada!` and exits.

## Will it work for me

- **Rust 1.88** or later. No Cargo features, and no tokio runtime.
- At most once, ordered per connection, and every call shape.
- A frame is at most 1 MiB unless both sides set another limit.
- TLS, set on the server's link and on the client's.
- An event declared `every_instance` is refused at startup: the caller names one server.
- The wire is the same as `ulo-rpc-tcp`'s, and a client of either calls a server of the other.

## Where to go next

- [API docs](https://docs.rs/ulo-rpc-tcp-smol): delivery, reconnects, limits and TLS.
- [`ulo-rpc`](https://crates.io/crates/ulo-rpc): handlers, the server and the client.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
