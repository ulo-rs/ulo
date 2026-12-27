# ulo-health-grpc

Serves [`ulo-health`](https://crates.io/crates/ulo-health)'s readiness as `grpc.health.v1`, so a gRPC probe reads `SERVING` while
every readiness check is up and `NOT_SERVING` when one is down or the application is shutting down.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-health = "=0.1.0-alpha.5"
ulo-health-grpc = "=0.1.0-alpha.5"
ulo-grpc = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs`:

```rust,no_run
use ulo::module;

#[module(imports = [ulo_health::HealthModule::new(), ulo_health_grpc::HealthGrpc::new()])]
struct AppModule;

fn main() -> Result<(), ulo::BoxError> {
    ulo_runtime_tokio::run(AppModule, ulo_grpc::Server::new("127.0.0.1:50051"))?;
    Ok(())
}
```

`cargo run`, then, with [grpc_health_probe](https://github.com/grpc-ecosystem/grpc-health-probe):

```bash
grpc_health_probe -addr=127.0.0.1:50051
```

It prints `status: SERVING`.

## Will it work for me

- **Rust 1.88** or later, on tokio. No Cargo features.
- It sets the overall status, the empty service name. Named services stay as the application sets
  them.
- A `Watch` on a name nobody registered answers `NOT_FOUND`.

## Where to go next

- [API docs](https://docs.rs/ulo-health-grpc): which statuses it writes.
- [`ulo-health`](https://crates.io/crates/ulo-health): writing checks.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
