//! The scenarios, one public `async fn` each, grouped by what they check. Each is generic over the
//! [`Host`](crate::Host) under test and takes the [`Mode`](crate::Mode) to run in.
//!
//! [`http_conformance_suite!`](crate::http_conformance_suite) stamps a `#[test]` per scenario and
//! mode. A host crate calls one directly to run it alone while debugging, inside its harness's
//! `block_on`:
//!
//! ```no_run
//! use ulo_http_conformance::cases::routing;
//! use ulo_http_conformance::{Harness, HyperHost, Mode, OnTokio};
//!
//! OnTokio::block_on(routing::hit::<HyperHost<OnTokio>>(Mode::Fallback));
//! ```
//!
//! A scenario fails by panicking. Each starts the host, sends its requests, and stops the host
//! before it returns.

pub mod disconnect;
pub mod drain;
pub mod errors;
pub mod extraction;
pub mod host_values;
pub mod lifecycle;
pub mod pre_dispatch;
pub mod routing;
pub mod routing_ext;
pub mod sse;
pub mod upgrade;
pub mod wire_table;
