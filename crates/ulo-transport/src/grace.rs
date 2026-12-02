//! The bound on how long a link's connection outlives its `close`.

use std::time::Duration;

/// How long, at most, a link's connection outlives the end of a `close`, completed or cut, the
/// link's drop, or, on a client, its reply lane's drop: the connection keeps reading until the
/// peer closes its half, and writes what the link still has queued for it, so that closing does
/// not reset the peer (transports DESIGN §5.2, "A cut `close`"). At the bound the link drops the
/// connection, with whatever the peer has not read.
///
/// The bound is timed on the app's `Timer` on a server, and on a client with the clock of the
/// runtime its client hands `connect`, the app's inside an app. A clock that refuses the sleep,
/// its runtime shut down, bounds no linger: the connection is dropped at once. A link whose
/// `close` itself waits for its connection to close, RabbitMQ's, fails that wait at the same
/// bound, counted from `close`'s first poll.
///
/// Every RPC link that keeps a connection past `close` reads this one value, so two links cannot
/// hold a peer for different times. A bound that belongs to one crate's own protocol, such as a
/// WebSocket close handshake's, is not this one.
pub const CUT_GRACE: Duration = Duration::from_secs(2);

#[cfg(test)]
mod tests {
    use super::*;

    /// Every link's tests and the design's "2 s" count on the value, so a change to it is a
    /// decision. Planted break: any other value.
    #[test]
    fn the_grace_is_two_seconds() {
        assert_eq!(CUT_GRACE, Duration::from_secs(2));
    }
}
