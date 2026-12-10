use std::error::Error;
use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpListener};

use crate::activation::{Activation, ActivationError};
use crate::endpoint::Endpoint;

/// A listening socket a server bound or adopted, non-blocking, with the address it listens on.
///
/// A transport crate binds one per endpoint in its server's `bind` ([`bind_all`]), reports
/// [`local_addr`](Self::local_addr) from its `bound`, and hands [`into_std`](Self::into_std) to
/// its runtime. Dropping it closes the socket, an inherited one included, which cannot then be
/// taken again.
pub struct BoundListener {
    listener: TcpListener,
    endpoint: Endpoint,
    local: SocketAddr,
    /// The position among `LISTEN_FDS` of an inherited socket, for [`bind_all`] to put back.
    inherited: Option<usize>,
}

impl BoundListener {
    /// Binds `endpoint`, or takes the inherited socket it names, and sets it non-blocking. A bound
    /// address gets the OS's default backlog and socket options, as `std::net::TcpListener::bind`
    /// sets them.
    ///
    /// # Errors
    ///
    /// [`BindError::Io`] when the OS refuses the address or the socket; [`BindError::Activation`]
    /// when the inherited socket is missing, already taken, not a listening TCP socket, or not
    /// this process's, when the activation variables are malformed, and off Unix. An inherited
    /// socket is left in the activation table on every error.
    pub fn bind(endpoint: &Endpoint) -> Result<BoundListener, BindError> {
        let os_error = |source: io::Error| BindError::Io { endpoint: endpoint.clone(), source };
        let (listener, inherited) = match endpoint {
            Endpoint::Addr(addr) => {
                let listener = TcpListener::bind(addr).map_err(os_error)?;
                listener.set_nonblocking(true).map_err(os_error)?;
                (listener, None)
            }
            Endpoint::Inherited(name) => {
                let (index, listener) =
                    Activation::get().and_then(|activation| activation.take_indexed(name)).map_err(BindError::Activation)?;
                (listener, Some(index))
            }
        };
        match listener.local_addr() {
            Ok(local) => Ok(BoundListener { listener, endpoint: endpoint.clone(), local, inherited }),
            Err(source) => {
                restore(inherited, listener);
                Err(os_error(source))
            }
        }
    }

    /// The actual address: port 0 reports the port the OS chose.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// The endpoint it was bound from, for messages naming it.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The socket, for a backend to adopt with its runtime's `from_std`.
    pub fn into_std(self) -> TcpListener {
        self.listener
    }
}

/// Binds every endpoint, all-or-nothing: when one fails, the listeners already opened are released
/// before the error returns, so a server's `bind` leaves nothing half-bound. Listeners come back in
/// the order of `endpoints`.
///
/// Releasing closes a bound address and puts an inherited socket back where it was taken from, so
/// a retry binds the same inherited socket again, in the same order among those one name answers
/// for.
///
/// # Errors
///
/// The [`BindError`] of the first endpoint that fails, as [`BoundListener::bind`] answers it.
pub fn bind_all(endpoints: &[Endpoint]) -> Result<Vec<BoundListener>, BindError> {
    let mut bound: Vec<BoundListener> = Vec::with_capacity(endpoints.len());
    for endpoint in endpoints {
        match BoundListener::bind(endpoint) {
            Ok(listener) => bound.push(listener),
            Err(error) => {
                for listener in bound {
                    restore(listener.inherited, listener.listener);
                }
                return Err(error);
            }
        }
    }
    Ok(bound)
}

/// Puts an inherited socket back in the activation table, and closes any other.
fn restore(inherited: Option<usize>, listener: TcpListener) {
    // An inherited socket was taken through `Activation::get`, which answers the same table on
    // every call.
    if let (Some(index), Ok(activation)) = (inherited, Activation::get()) {
        activation.restore(index, listener);
    }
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
