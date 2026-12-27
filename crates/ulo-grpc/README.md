# ulo-grpc

gRPC for applications built with [`ulo`](https://crates.io/crates/ulo): handlers bound to the methods of a `.proto`, with the same
dependency injection, guards and interceptors as the other transports. No service trait is
implemented; a handler names its method and the types are checked when it compiles.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-grpc = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }

[build-dependencies]
ulo-build = "=0.1.0-alpha.5"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`proto/greeter.proto`:

```proto
syntax = "proto3";
package greeter.v1;

service Greeter {
  rpc Greet(GreetRequest) returns (GreetReply);
}

message GreetRequest {
  string name = 1;
}

message GreetReply {
  string text = 1;
}
```

`build.rs`, which generates the messages, the client and a marker for each method:

```rust,ignore
// reason: a build script, which reads the proto file above
fn main() -> Result<(), Box<dyn std::error::Error>> {
    ulo_build::configure().compile(&["proto/greeter.proto"], &["proto"])?;
    println!("cargo::rerun-if-changed=proto");
    Ok(())
}
```

`src/main.rs` serves the method, calls it and stops:

```rust,ignore
// reason: needs the code `build.rs` writes from the proto above
use ulo::{App, BoxError, Signal, controller, handlers, module};
use ulo_grpc::{CallError, Message, Response, Server};
use ulo_runtime_tokio::Tokio;

mod pb {
    ulo_grpc::include_proto!("greeter.v1");
}

#[controller]
struct Greeter;

#[handlers]
impl Greeter {
    #[ulo_grpc::method(pb::greeter::Greet)]
    async fn greet(&self, req: Message<pb::GreetRequest>) -> Result<Response<pb::GreetReply>, CallError> {
        Ok(Response::new(pb::GreetReply { text: format!("Hello, {}!", req.0.name) }))
    }
}

#[module(controllers = [Greeter])]
struct AppModule;

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let app = App::builder(AppModule).runtime(Tokio::current()).wire()?.connect().await?;
    let app = app.bind(Server::new("127.0.0.1:50051")).listen().await?;
    let handle = app.handle();
    let serving = tokio::spawn(app.serve(std::future::pending::<Signal>()));

    let mut client = pb::greeter_client::GreeterClient::connect("http://127.0.0.1:50051").await?;
    let reply = client.greet(pb::GreetRequest { name: "Ada".to_owned() }).await?;
    println!("{}", reply.into_inner().text);

    handle.close(Signal::new("done")).await?;
    serving.await??;
    Ok(())
}
```

`cargo run` prints `Hello, Ada!`. No system `protoc` is needed.

## Will it work for me

- **Rust 1.88** or later, on tokio. No Cargo features.
- gRPC serves on a port of its own, not on the HTTP server's.
- Unary and streaming calls, gzip, TLS, `grpc.health.v1` and reflection. Reflection is on in
  debug builds and off in release builds unless `.reflection(..)` says otherwise, and lists the
  services of the descriptor sets given to `.file_descriptor_set(..)`.
- A handler's error is answered as a gRPC status.

## Where to go next

- [API docs](https://docs.rs/ulo-grpc): request types, errors, health, limits, TLS and clients.
- [Example 29](https://github.com/ulo-rs/ulo/tree/master/examples/29-grpc-service): a service with a unary and a streaming method.
- [`ulo-build`](https://crates.io/crates/ulo-build): the `build.rs` step.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
