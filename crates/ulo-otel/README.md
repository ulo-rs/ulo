# ulo-otel

OpenTelemetry export for applications built with [`ulo`](https://crates.io/crates/ulo): the spans its transports already open,
one for each call, are exported with the caller's trace as their parent and flushed at shutdown.
[`ulo-otel-otlp`](https://crates.io/crates/ulo-otel-otlp) sends them over OTLP.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-http = "=0.1.0-alpha.5"
ulo-http-hyper = "=0.1.0-alpha.5"
ulo-otel = "=0.1.0-alpha.5"
ulo-otel-otlp = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
tracing-subscriber = "0.3"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

Start a collector with a UI, here Jaeger:

```bash
docker run --rm -p 4318:4318 -p 16686:16686 jaegertracing/all-in-one:1.62.0
```

`src/main.rs` serves one traced route:

```rust,no_run
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use ulo::{Module, ModuleDef, ModuleIdentity, controller, handlers, module};
use ulo_otel::config::Env;
use ulo_otel::{Otel, OtelOptions};
use ulo_otel_otlp::OtlpExporter;

#[controller]
struct HelloController;

#[handlers]
impl HelloController {
    #[ulo_http::get("/hello")]
    fn hello(&self) -> &'static str {
        "Hello from ulo!"
    }
}

#[module(controllers = [HelloController])]
struct HelloModule;

struct AppModule {
    otel: Otel,
}

impl Module for AppModule {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(self.otel.module());
        m.import(HelloModule);
    }
}

fn main() -> Result<(), ulo::BoxError> {
    let otel = Otel::new(OtelOptions::from_env(&Env::process())?, OtlpExporter::http())?;
    tracing_subscriber::registry().with(LevelFilter::INFO).with(otel.layer()).try_init()?;
    ulo_runtime_tokio::run(AppModule { otel }, ulo_http_hyper::Server::new("127.0.0.1:3000"))?;
    Ok(())
}
```

`OTEL_SERVICE_NAME=hello cargo run`, then `curl http://127.0.0.1:3000/hello`. The trace appears at
`http://127.0.0.1:16686` within a few seconds.

## Will it work for me

- **Rust 1.88** or later. No Cargo features.
- It exports the spans the transports open and adds none. Your own `tracing` subscriber stays yours.
- Sampling follows the caller's sampled flag.
- Settings come from the standard `OTEL_*` variables.

## Where to go next

- [API docs](https://docs.rs/ulo-otel): sampling, shutdown and which variables are read.
- [Example 38](https://github.com/ulo-rs/ulo/tree/master/examples/38-tracing): one trace across HTTP, RPC and gRPC.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
