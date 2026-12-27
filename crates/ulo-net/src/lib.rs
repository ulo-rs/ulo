//! What every socket-owning `ulo` transport shares: where to listen ([`Endpoint`], written as
//! [`EndpointSpec`]), a host name and port and its lookup through the system resolver
//! ([`HostPort`], [`Target`], [`Lookup`]), sockets handed in by a supervisor ([`Activation`]), TLS
//! loaded with rustls for a server ([`Tls`]) and a client ([`ClientTls`]), and binding with the
//! address the OS chose ([`BoundListener`], [`bind_all`], [`BoundAddr`]).
//!
//! An application meets this crate through a server's builder: `Server::new("0.0.0.0:8080")` takes
//! an [`EndpointSpec`], `.tls(Tls::from_pem_files(..))` a [`Tls`]; and through a client's, the TCP
//! link's `client_tls` and gRPC's `GrpcEndpoint::tls` taking a [`ClientTls`]. A transport crate
//! that owns sockets starts from [`EndpointSpec::resolve`] in its `prepare` and [`bind_all`] in its
//! `bind`.
//!
//! ```toml
//! [dependencies]
//! ulo-net = "=0.1.0-alpha.5"
//! ```
//!
//! No cargo features.
//!
//! ```
//! use ulo_net::{BoundListener, Endpoint, EndpointSpec};
//!
//! // Text is parsed where a server prepares, so a bad address is a configuration error.
//! let spec = EndpointSpec::from("127.0.0.1:0");
//! let endpoint: Endpoint = spec.resolve()?;
//! let listener = BoundListener::bind(&endpoint)?;
//! assert_ne!(listener.local_addr().port(), 0, "port 0 reports the port the OS chose");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Supported
//!
//! - TCP listeners on an IPv4 or IPv6 socket address, port 0 included.
//! - Listening sockets inherited through `LISTEN_FDS`, `LISTEN_FDNAMES` and `LISTEN_PID` (systemd
//!   socket activation, `ulo dev --listen`), on Unix. Each is held by one listener at a time and
//!   returns to the activation table when that listener drops, so a server bound again in the
//!   same process takes the same socket; it closes when the process exits.
//! - TLS from PEM files, PEM bytes or a caller-built rustls `ServerConfig`; PEM keys are loaded
//!   with the process's default rustls crypto provider when one is installed, else with rustls's
//!   `ring` provider.
//! - Client TLS trusting the platform's trust store, CA certificates in PEM bytes, or a
//!   caller-built rustls `ClientConfig`, with the same provider choice.
//! - Host names, resolved through the system resolver on the runtime's blocking pool, for the links
//!   that take one ([`EndpointSpec::target`]).
//!
//! # Not supported
//!
//! - Unix domain sockets and other non-IP addresses: an [`Endpoint`] is a socket address or an
//!   inherited TCP socket.
//! - Inherited sockets off Unix: [`Activation::get`] answers [`ActivationError::Unsupported`].
//! - An inherited datagram socket: activation adopts listening TCP sockets only.
//! - A host name as a listening address in [`Endpoint::parse`], which does no resolution.
//!
//! Nothing here belongs to a runtime: sockets are `std::net`'s, which each runtime crate adopts
//! into its reactor, and TLS ends at rustls's `ServerConfig` and `ClientConfig`, which each
//! runtime's TLS crate wraps around its own streams: `tokio_rustls::TlsAcceptor::from(config)` and
//! `TlsConnector::from(config)` on tokio, their `futures_rustls` namesakes over `futures-io`.
//!
//! Everything that can fail without a socket fails in a server's `prepare`, so a bad endpoint, a
//! host name that resolves to no address, a missing inherited socket, a `LISTEN_PID` mismatch or a
//! bad certificate is a [`StartupError::Configure`](ulo::StartupError::Configure), reported before
//! any port conflict.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod activation;
mod endpoint;
mod host;
mod listener;
mod tls;

pub use activation::{Activation, ActivationError, Hold};
pub use endpoint::{Endpoint, EndpointError, EndpointSpec, ListenerName, Target};
pub use host::{HostPort, Lookup, ResolveCause, ResolveError};
pub use listener::{BindError, BoundListener, bind_all};
pub use tls::{CertificateCause, ClientTls, KeyCause, Tls, TlsError};
pub use ulo::BoundAddr;
/// The rustls whose `ServerConfig` [`Tls::load`] and `ClientConfig` [`ClientTls::load`] answer.
pub use rustls;
