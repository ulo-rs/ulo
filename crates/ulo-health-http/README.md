# ulo-health-http

The HTTP routes of [`ulo-health`](https://crates.io/crates/ulo-health): `/health/live`, `/health/ready` and `/health/started`, for
Kubernetes' liveness, readiness and startup probes. They are served by the application's HTTP
server like any other route.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-health = "=0.1.0-alpha.6"
ulo-health-http = "=0.1.0-alpha.6"
ulo-http-hyper = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs`:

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
curl -i http://127.0.0.1:3000/health/live
curl -i http://127.0.0.1:3000/health/ready
curl -i http://127.0.0.1:3000/health/started
```

Each answers `200` while its probe passes and `503` when it does not.

## Will it work for me

- **Rust 1.88** or later. No Cargo features.
- The body is `application/health+json`; `.detail(true)` adds each check and why it is down.
- The paths can be changed, `.ready_path("/readyz")` for one.
- While the application drains, the server answers `503` to every request, the probes included.

## Where to go next

- [API docs](https://docs.rs/ulo-health-http): paths, bodies and shutdown.
- [`ulo-health`](https://crates.io/crates/ulo-health): writing checks.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
