use std::any::type_name;

use opentelemetry_sdk::trace::SpanExporter;
use ulo::{BoxError, ModuleSettings};

use crate::options::OtelOptions;

/// How spans leave the process: the value [`Otel::new`](crate::Otel::new) builds the SDK's span
/// exporter from. `ulo-otel-otlp`'s `OtlpExporter` is the one this workspace ships.
///
/// A trait with an associated exporter type and not a boxed `SpanExporter`, since the SDK's trait
/// returns `impl Future` and so is not dyn-compatible.
///
/// ```
/// use opentelemetry_sdk::error::OTelSdkResult;
/// use opentelemetry_sdk::trace::{SpanData, SpanExporter};
/// use ulo_otel::{Exporter, Otel, OtelOptions};
///
/// /// Drops every batch.
/// #[derive(Debug)]
/// struct Discard;
///
/// impl SpanExporter for Discard {
///     async fn export(&self, _batch: Vec<SpanData>) -> OTelSdkResult {
///         Ok(())
///     }
/// }
///
/// impl Exporter for Discard {
///     type Span = Discard;
///
///     fn build(self, _options: &OtelOptions) -> Result<Discard, ulo::BoxError> {
///         Ok(self)
///     }
/// }
///
/// let otel = Otel::new(OtelOptions::default(), Discard)?;
/// # drop(otel);
/// # Ok::<(), ulo::BoxError>(())
/// ```
pub trait Exporter {
    /// The SDK exporter the batch processor sends to, on a thread of its own.
    type Span: SpanExporter + 'static;

    /// What [`OtelModule`](crate::OtelModule) answers from `Module::settings`, read before
    /// `build`: two registrations of the module under one identity whose exporters answer other
    /// settings are refused at `wire()` as `ulo::WiringError::DifferingSettings`.
    ///
    /// By default the exporter's type name alone, under `exporter`, so an exporter that overrides
    /// nothing compares by its type and two values of one type are one module. An exporter that
    /// can tell its configurations apart writes its kind under `exporter`, and `endpoint` and
    /// `protocol` where it has them, as `ulo-otel-otlp`'s `otlp-http` does. A wiring report prints
    /// the values, so a header or any other credential is never written here. The module appends
    /// `service_name`, `sample_ratio` and `flush_timeout_ms`, and `wire()` refuses an exporter
    /// writing one of them as `ulo::WiringError::DuplicateSetting`.
    fn settings(&self, _options: &OtelOptions) -> ModuleSettings {
        ModuleSettings::new().with("exporter", format_args!("{}", type_name::<Self>()))
    }

    /// Builds the SDK exporter from the options, the endpoint and headers among them.
    ///
    /// # Errors
    ///
    /// Whatever refusal the exporter makes; [`Otel::new`](crate::Otel::new) returns it.
    fn build(self, options: &OtelOptions) -> Result<Self::Span, BoxError>;
}
