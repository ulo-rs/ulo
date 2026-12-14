use std::error::Error;
use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpListener};

use crate::activation::{Activation, ActivationError, Hold};
use crate::endpoint::Endpoint;

/// A listening socket a server bound or adopted, non-blocking, with the address it listens on.
///
/// A transport crate binds one per endpoint in its server's `bind` ([`bind_all`]), reports
/// [`local_addr`](Self::local_addr) from its `bound`, and hands [`into_std`](Self::into_std) to
/// its runtime. Dropping it closes a socket bound from an address. An inherited socket stays open,
/// owned by the [`Activation`] table, and goes back there for the next bind to take: it is held by
/// one listener at a time.
pub struct BoundListener {
    listener: TcpListener,
    endpoint: Endpoint,
    local: SocketAddr,
    /// Declared after `listener`, so the duplicate descriptor closes before an inherited socket
    /// returns to the table.
    hold: Hold,
}

impl BoundListener {
    /// Binds `endpoint`, or takes the inherited socket it names, and sets it non-blocking. A bound
    /// address gets the OS's default backlog and socket options, as `std::net::TcpListener::bind`
    /// sets them.
    ///
    /// # Errors
    ///
    /// [`BindError::Io`] when the OS refuses the address or the socket; [`BindError::Activation`]
    /// when the inherited socket is missing, held by another listener, not a listening TCP socket,
    /// or not this process's, when the activation variables are malformed, and off Unix. An
    /// inherited socket is left in the activation table on every error.
    pub fn bind(endpoint: &Endpoint) -> Result<BoundListener, BindError> {
        let os_error = |source: io::Error| BindError::Io { endpoint: endpoint.clone(), source };
        let (listener, hold) = match endpoint {
            Endpoint::Addr(addr) => {
                let listener = TcpListener::bind(addr).map_err(os_error)?;
                listener.set_nonblocking(true).map_err(os_error)?;
                (listener, Hold::none())
            }
            Endpoint::Inherited(name) => {
                Activation::get().and_then(|activation| activation.take(name)).map_err(BindError::Activation)?
            }
        };
        // An error drops the hold here, which returns an inherited socket to the table.
        let local = listener.local_addr().map_err(os_error)?;
        Ok(BoundListener { listener, endpoint: endpoint.clone(), local, hold })
    }

    /// The actual address: port 0 reports the port the OS chose.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// The endpoint it was bound from, for messages naming it.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The socket, for a backend to adopt with its runtime's `from_std`, and the [`Hold`] that
    /// keeps an inherited socket this listener's. The backend keeps the hold beside its own
    /// listener and drops it after that listener; the hold of a socket bound from an address
    /// holds nothing.
    pub fn into_std(self) -> (TcpListener, Hold) {
        (self.listener, self.hold)
    }
}

/// Binds every endpoint, all-or-nothing: when one fails, the listeners already opened are released
/// before the error returns, so a server's `bind` leaves nothing half-bound. Listeners come back in
/// the order of `endpoints`.
///
/// Releasing closes a bound address and returns an inherited socket to the activation table, as
/// dropping any [`BoundListener`] does, so a retry binds the same inherited socket again, in the
/// same order among those one name answers for.
///
/// # Errors
///
/// The [`BindError`] of the first endpoint that fails, as [`BoundListener::bind`] answers it.
pub fn bind_all(endpoints: &[Endpoint]) -> Result<Vec<BoundListener>, BindError> {
    endpoints.iter().map(BoundListener::bind).collect()
}

/// Why an endpoint could not be bound.
#[non_exhaustive]
#[derive(Debug)]
pub enum BindError {
    /// The OS refused the address: in use, not available, not permitted.
    #[non_exhaustive]
    Io {
        /// The endpoint being bound.
        endpoint: Endpoint,
        /// The OS's error; its `kind()` is `AddrInUse` for a port taken.
        source: io::Error,
    },
    /// The inherited socket the endpoint names could not be taken.
    Activation(ActivationError),
}

const _: () = assert!(size_of::<BindError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BindError::Io { endpoint, source } => write!(f, "cannot listen on {endpoint}: {source}"),
            BindError::Activation(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl Error for BindError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            BindError::Io { source, .. } => Some(source),
            BindError::Activation(error) => Some(error),
        }
    }
}
