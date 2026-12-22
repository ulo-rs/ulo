//! `run`: the poem host under the app's one shutdown trigger.

use std::future::Future;

use poem::IntoEndpoint;
use poem::listener::{Acceptor, Listener};
use ulo::app::Bound;
use ulo::{App, BoxError, Shutdown, Signal};

use crate::Handle;

/// Serves the app and the poem server together until `signal` resolves, then shuts both down in
/// the app's order.
///
/// Calls `server.run_with_graceful_shutdown(endpoint, handle.stopping(), Some(drain))`, the drain
/// read from `AppHandle::drain_timeout()`, installs it with `Handle::host`, and awaits
/// `app.serve(signal)`. The crate root shows a complete call.
///
/// Dropping the future before it ends releases the app's servers without running their `close`, as
/// dropping [`App::serve`]'s future does, and closes poem's listener with no drain. A connection
/// poem had accepted runs in a task of its own and outlives the drop: a response already
/// streaming goes on, and a later request on it is answered with the app's 503.
///
/// The bounds are the ones poem puts on `run_with_graceful_shutdown`, with the endpoint `Send`
/// since the host's future is.
///
/// # Errors
///
/// Without serving, after closing the app, when `handle` already has a host future or its
/// embedding is closed or dropped. Otherwise what `app.serve(signal)` answers: a shutdown that
/// recorded failures, a host server that ended before the shutdown began among them.
pub async fn run<L, A, E>(
    app: App<Bound>,
    handle: &Handle,
    server: poem::Server<L, A>,
    endpoint: E,
    signal: impl Future<Output = Signal> + Send,
) -> Result<Shutdown, BoxError>
where
    L: Listener + 'static,
    L::Acceptor: 'static,
    A: Acceptor + 'static,
    E: IntoEndpoint + Send + 'static,
    E::Endpoint: 'static,
{
    let drain = app.handle().drain_timeout();
    let host = server.run_with_graceful_shutdown(endpoint, handle.stopping(), Some(drain));
    if let Err(error) = handle.host(host) {
        // The app is bound and nothing will serve it: close it rather than leave it listening.
        let _ = app.handle().close(Signal::new("the poem host server was refused")).await;
        return Err(error);
    }
    Ok(app.serve(signal).await?)
}
