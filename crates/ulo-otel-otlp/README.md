# ulo-otel-otlp

The OTLP exporter for [`ulo-otel`](https://crates.io/crates/ulo-otel): spans sent over HTTP with protobuf to a collector. The
whole set-up, with the layer and the module, is in `ulo-otel`.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-otel = "=0.1.0-alpha.5"
ulo-otel-otlp = "=0.1.0-alpha.5"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

Building an exporter for a collector:

```rust
use ulo_otel::config::Env;
use ulo_otel::{Otel, OtelOptions};
use ulo_otel_otlp::OtlpExporter;

fn main() -> Result<(), ulo::BoxError> {
    let env = Env::from_map([
        ("OTEL_SERVICE_NAME", "orders"),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318"),
    ]);
    // Spans go to http://collector:4318/v1/traces.
    let otel = Otel::new(OtelOptions::from_env(&env)?, OtlpExporter::http())?;
    drop(otel);
    Ok(())
}
```

An application passes `Env::process()` to read its real environment.

## Will it work for me

- **Rust 1.88** or later.
- HTTP with protobuf only, to `http://localhost:4318` unless set.
- `ureq`, on by default: an HTTP client with no tokio. `reqwest-blocking`: reqwest's client. One of
  the two is required.
- The client reads `HTTPS_PROXY` and its siblings; `.no_proxy()` turns that off.

## Where to go next

- [API docs](https://docs.rs/ulo-otel-otlp): headers, proxies and which settings win.
- [`ulo-otel`](https://crates.io/crates/ulo-otel): the whole set-up.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
