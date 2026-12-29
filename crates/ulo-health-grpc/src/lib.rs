//! Drives the overall `grpc.health.v1` status `""` from `ulo-health`'s readiness: `SERVING` while
//! every readiness check is up, `NOT_SERVING` while one is down and from shutdown on. The status
//! is written through `ulo_grpc::GrpcHealth`, which the gRPC server serves.
//!
//! The one item is [`HealthGrpc`], a module. It has no cargo features. An application serving
//! gRPC through `ulo-grpc` adds:
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-health = "=0.1.0-alpha.6"
//! ulo-health-grpc = "=0.1.0-alpha.6"
//! ```
//!
//! and imports it beside `ulo-health`'s module:
//!
//! ```
//! # fn f(m: &mut ulo::ModuleDef<'_>) {
//! m.import(ulo_health::HealthModule::new());
//! m.import(ulo_health_grpc::HealthGrpc::new());
//! # }
//! ```
//!
//! The bridge imports `ulo_grpc::GrpcHealth::module()` itself, so the gRPC server serves the
//! reporter the bridge writes; an application importing it as well gets the same module.
//!
//! With the bridge imported, it writes `""` and the server writes only the drain's `NOT_SERVING`,
//! a floor under the bridge's; without it, `""` reads `SERVING` until the drain unless the
//! application writes it. Named services keep the server's writes at `bind` and `drain` and the
//! application's through `GrpcHealth::set_named`. Every write goes through `GrpcHealth`'s stored
//! copy and reaches tonic-health's reporter only on a change, so a `Watch` subscriber receives one
//! message per change.
//!
//! tonic-health answers a `Watch` on a name nobody registered with `NOT_FOUND`, where
//! `grpc.health.v1` streams `SERVICE_UNKNOWN` and keeps the call open; its `ServingStatus` has no
//! `SERVICE_UNKNOWN`. That is tonic-health's behaviour, not this crate's, and a `Health` service of
//! the bridge's own would be a second implementation of the protocol. Kubernetes' probe sends
//! `Check`, not `Watch`.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod bridge;
mod interval;

pub use bridge::HealthGrpc;
pub use interval::ZeroInterval;
