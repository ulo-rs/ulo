//! The probe routes of `ulo-health` over HTTP: [`HealthHttp`], a module serving
//! `/health/live`, `/health/ready` and `/health/started` for Kubernetes' liveness, readiness and
//! startup probes.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-health = "=0.1.0-alpha.5"
//! ulo-health-http = "=0.1.0-alpha.5"
//! ulo-runtime-tokio = "=0.1.0-alpha.5"
//! tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
//! ```
//!
//! ```
//! use ulo::{App, Module, ModuleDef, ModuleIdentity};
//! use ulo_health::HealthModule;
//! use ulo_health_http::HealthHttp;
//!
//! struct AppModule;
//!
//! impl Module for AppModule {
//!     fn identity(&self) -> ModuleIdentity {
//!         ModuleIdentity::of_type::<Self>()
//!     }
//!
//!     fn register(&self, m: &mut ModuleDef<'_>) {
//!         m.import(HealthModule::new());
//!         m.import(HealthHttp::new().ready_path("/readyz").detail(true));
//!     }
//! }
//!
//! #[tokio::main(flavor = "current_thread")]
//! async fn main() {
//!     // The health module times its checks on the app's `Timer`, which a runtime sets.
//!     let app = App::builder(AppModule)
//!         .runtime(ulo_runtime_tokio::Tokio::current())
//!         .wire()
//!         .expect("the application wires");
//! #   drop(app);
//! }
//! ```
//!
//! The application serves them through its HTTP server, as any other route.
//!
//! Each route answers 200 when its probe passes and 503 when it does not; Kubernetes counts 200 to
//! 399 as success. The body follows the expired IETF health-check draft as a shape: media type
//! `application/health+json`, `status` `pass` or `fail`, and with `.detail(true)` the draft's
//! `checks` object, each down check's reason passed through the app's redaction.
//!
//! During `Draining` the HTTP server's own 503 answers every request before routing, the probes
//! included, and kubelet has stopped the liveness and startup probes by then, so a liveness
//! failure in the drain cannot kill the pod.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod body;
mod routes;

pub use body::MEDIA_TYPE;
pub use routes::HealthHttp;
