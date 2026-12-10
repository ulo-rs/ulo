//! What the host answers once the app has closed.

use ulo::Signal;

use crate::wire::{Exchange, PATIENCE, not_a_timeout, start, within};
use crate::{Host, Mode};

/// After the app's `close`, a request is refused, by a closed listener or a reset, or answered by
/// the 503 the closed handle gives, with `Connection: close` and, where the host reports it,
/// `Routing::Unrouted`. A request that gets no answer within the client's patience fails.
///
/// The 503 an app answers before `listen()` returns is not checked: [`Host::start`] returns once
/// the app listens, and an adapter's `run` serves the host only after that.
pub async fn unavailable<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    let closed = within(host.timer(), PATIENCE, host.app.close(Signal::new("suite"))).await;
    assert!(closed.is_some(), "the app did not close within {PATIENCE:?}");
    match host.request(&Exchange::get("/hit")).await {
        Ok(response) => {
            assert_eq!(response.status, 503, "the closed app answered a request");
            let connection = response.header("connection");
            assert!(connection.is_some_and(|value| value.eq_ignore_ascii_case("close")));
            if let Some(routing) = response.routing() {
                assert_eq!(routing, "unrouted");
            }
        }
        Err(error) => not_a_timeout(&error, "a request after `close`"),
    }
    host.stop().await;
}
