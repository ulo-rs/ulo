# ulo-health

Liveness, readiness and startup probes for applications built with [`ulo`](https://crates.io/crates/ulo), with Kubernetes'
meanings. Each module contributes its own checks, which run concurrently and time out. This crate
decides the answers, and a second crate serves them: [`ulo-health-http`](https://crates.io/crates/ulo-health-http) or
[`ulo-health-grpc`](https://crates.io/crates/ulo-health-grpc).

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-health = "=0.1.0-alpha.5"
ulo-health-http = "=0.1.0-alpha.5"
ulo-http-hyper = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs` contributes one check and serves the probes over HTTP:

```rust,no_run
use std::sync::Arc;

use ulo::{BoxFuture, Module, ModuleDef, ModuleIdentity};
use ulo_health::{Check, Health, HealthModule};
use ulo_health_http::HealthHttp;

struct QueueCheck;

impl Check for QueueCheck {
    fn name(&self) -> &str {
        "queue"
    }

    fn check(&self) -> BoxFuture<'_, Health> {
        Box::pin(async { Health::Up })
    }
}

struct AppModule;

impl Module for AppModule {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(HealthModule::new());
        m.import(HealthHttp::new().detail(true));
        m.contribute::<dyn Check>().value(Arc::new(QueueCheck));
    }
}

fn main() -> Result<(), ulo::BoxError> {
    ulo_runtime_tokio::run(AppModule, ulo_http_hyper::Server::new("127.0.0.1:3000"))?;
    Ok(())
}
```

`cargo run`, then:

```bash
curl -i http://127.0.0.1:3000/health/ready
```

The answer is `200`. A check that returns down, or does not answer in time, makes it `503`.

## Will it work for me

- **Rust 1.88** or later. No Cargo features.
- Nothing is cached: a probe never reads an old result.
- Readiness turns false as soon as the application starts shutting down. Set
  `HealthModule::lag` where the pod has no `preStop` sleep.

## Where to go next

- [API docs](https://docs.rs/ulo-health): checks, their bounds and the shutdown order.
- [Example 34](https://github.com/ulo-rs/ulo/tree/master/examples/34-health): health checks in an application.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
