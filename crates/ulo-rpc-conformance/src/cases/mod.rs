//! The scenarios, one module per group, each scenario a public `async fn` generic over the
//! [`Broker`](crate::Broker) under test, documented with what it asserts.
//!
//! [`conformance_suite!`](crate::conformance_suite) stamps a `#[test]` per scenario; its
//! documentation maps each test name to the function here. A link crate calls one directly only to
//! run it alone, inside its harness's `block_on`:
//!
//! ```no_run
//! # use std::net::{Ipv4Addr, SocketAddr};
//! # use ulo_rpc_conformance::{Broker, Harness, OnTokio};
//! # use ulo_rpc_tcp::Tcp;
//! # struct Loopback;
//! # impl Broker for Loopback {
//! #     type Harness = OnTokio;
//! #     type Link = Tcp;
//! #     async fn start() -> Self { Loopback }
//! #     fn link(&self) -> Tcp { Tcp::new(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))) }
//! #     async fn disrupt(&self) {}
//! # }
//! OnTokio::block_on(ulo_rpc_conformance::cases::unary::round_trip::<Loopback>());
//! ```

pub(crate) mod app;

pub mod admission;
pub mod cancel;
pub mod client_close;
pub mod deadlines;
pub mod delivery;
pub mod drain;
pub mod errors;
pub mod events;
pub mod headers;
pub mod misses;
pub mod order;
pub mod payloads;
pub mod queues;
pub mod recovery;
pub mod streams;
pub mod threads;
pub mod unary;
