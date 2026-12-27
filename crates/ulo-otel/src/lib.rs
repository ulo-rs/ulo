//! OpenTelemetry export for the spans ulo's transports open: a `tracing` layer for the
//! application's subscriber, and a module that parents each call's span on the caller's trace and
//! flushes the export at shutdown. How spans leave the process is an [`Exporter`];
//! `ulo-otel-otlp` supplies OTLP over HTTP.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-otel = "=0.1.0-alpha.5"
//! ulo-otel-otlp = "=0.1.0-alpha.5"
//! tracing-subscriber = "0.3"
//! ```
//!
//! ```
//! use tracing_subscriber::filter::LevelFilter;
//! use tracing_subscriber::layer::SubscriberExt;
//! use tracing_subscriber::util::SubscriberInitExt;
//! use ulo_otel::config::Env;
//! use ulo_otel::{Exporter, Otel, OtelOptions};
//!
//! // `exporter` is `ulo_otel_otlp::OtlpExporter::http()` against a collector.
//! fn install(exporter: impl Exporter) -> Result<Otel, ulo::BoxError> {
//!     let otel = Otel::new(OtelOptions::from_env(&Env::process())?, exporter)?;
//!     // h2 opens debug- and trace-level spans; the filter keeps them out of the export.
//!     tracing_subscriber::registry().with(LevelFilter::INFO).with(otel.layer()).try_init()?;
//!     Ok(otel)
//! }
//! // in the root module: m.import(otel.module());
//! ```
//!
//! `ulo_transport::span::call` opens a `tracing` span per call with OpenTelemetry's semantic
//! conventions; this crate exports those spans and adds none. The subscriber is the application's:
//! [`Otel::layer`] hands over a layer for it. The parent of a `tracing` span can be set only by code
//! holding the `tracing::Span`, after its creation and before it is first entered, so the crate
//! binds a `ulo::TraceSource` that `span::call` calls in that window. The source reads the incoming
//! context into an OpenTelemetry context, sets it as the span's parent, and reads the span's context
//! back as the execution's own, which the core marks `Originated`.
//!
//! Sampling is parent-based: a remote parent whose sampled flag is clear exports nothing. The batch
//! processor exports from a thread of its own; [`OtelModule`] flushes it in `OnApplicationShutdown`,
//! after the sockets close so the transports' last spans are included, on a thread of its own so no
//! worker blocks, under a bound. On expiry the thread is left running and the hook is recorded
//! `TimedOut`.
//!
//! # The process environment
//!
//! [`OtelOptions::from_env`] reads the `OTEL_*` names it lists through the `Env` the application
//! passes. Below it, the SDK reads `OTEL_BSP_*` and `OTEL_SPAN_*_LIMIT`, and the exporter crate
//! reads the `OTEL_EXPORTER_OTLP_*` names, straight from the process environment. Only variables
//! the OpenTelemetry specification defines are read that way by ulo's code and the crates it
//! calls for OpenTelemetry (the HTTP client's proxy variables are the one other read; see
//! `ulo-otel-otlp`). A value ulo passes explicitly (the service name, the sampler, the endpoint,
//! the timeout) wins over the environment's. Request headers win per name: a header the options
//! name replaces the environment's header of that name, and the environment's other headers are
//! still sent.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod exporter;
mod flush;
mod options;
mod otel;
mod sampler;
mod source;

pub use exporter::Exporter;
pub use options::OtelOptions;
pub use otel::{Otel, OtelModule};
/// The layer [`Otel::layer`] answers and the tracer inside it, tracing-opentelemetry's and the
/// OpenTelemetry SDK's own types, re-exported so code naming the layer, a function returning it to
/// a subscriber built elsewhere, needs neither dependency of its own.
#[doc(no_inline)]
pub use opentelemetry_sdk::trace::SdkTracer;
#[doc(no_inline)]
pub use tracing_opentelemetry::OpenTelemetryLayer;

/// The `ulo-config` types [`OtelOptions::from_env`] takes and fails with, re-exported so an
/// application reading the options from the process environment, `Env::process()`, needs no
/// `ulo-config` dependency of its own. [`OtelOptions::from_config`] takes a `Config` the
/// application built through `ulo-config`, which names that crate already.
pub mod config {
    #[doc(no_inline)]
    pub use ulo_config::{Env, Problems};
}
