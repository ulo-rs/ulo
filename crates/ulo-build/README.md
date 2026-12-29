# ulo-build

The `build.rs` step of [`ulo-grpc`](https://crates.io/crates/ulo-grpc): it compiles `.proto` files into the messages, a client for
each service, and a marker type for each method, which a handler binds to.

## Install

```toml
[dependencies]
ulo-grpc = "=0.1.0-alpha.6"

[build-dependencies]
ulo-build = "=0.1.0-alpha.6"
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

```rust,no_run
fn main() -> Result<(), Box<dyn std::error::Error>> {
    ulo_build::configure().compile(&["proto/greeter.proto"], &["proto"])?;
    println!("cargo::rerun-if-changed=proto");
    Ok(())
}
```

`src/main.rs` includes what was generated, one module per protobuf package:

```rust,ignore
// reason: needs the file `build.rs` writes
mod pb {
    ulo_grpc::include_proto!("greeter.v1");
}

fn main() {}
```

For a service `Greeter` with a method `Greet`, `pb` holds `pb::greeter::Greet`, the marker, and
`pb::greeter_client::GreeterClient`. [`ulo-grpc`](https://crates.io/crates/ulo-grpc) shows the handler.

## Will it work for me

- **Rust 1.88** or later.
- `vendored-protoc`, on by default: ships `protoc` and the well-known `.proto` files, so none needs
  installing. A `PROTOC` environment variable wins over it.
- No server trait is generated.

## Where to go next

- [API docs](https://docs.rs/ulo-build): the builder's options and what is generated.
- [`ulo-grpc`](https://crates.io/crates/ulo-grpc): handlers and the server.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
