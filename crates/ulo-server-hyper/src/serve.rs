//! The accept loop, the per-connection tasks and the drain.

use std::future::{Future, poll_fn};
use std::io;
use std::panic::AssertUnwindSafe;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use ulo::{BoxError, Refused, Runtime, TaskHandle};
use ulo_http::ConnInfo;
use ulo_net::BoundListener;
use ulo_net::rustls::ServerConfig;
use ulo_transport::{TaskSet, Turns};
use ulo_transport::sync::Watch;

use crate::listener::{Incoming, Io, Listener, ReadCount};
use crate::rt::RuntimeExecutor;

/// What the accept loop needs beyond its listeners and runtime. `Default` is no handshake timeout
/// and a fresh [`ReadCount`].
#[derive(Clone, Debug, Default)]
pub struct ServeConfig {
    /// How long a connection's handshake, TLS's where the listener has it, may take before the
    /// connection is dropped; `None` lets it run until the drain. A server resolves its own
    /// `handshake_timeout: Bound` to this, as `HttpConfig::handshake_timeout_after` does.
    pub handshake_timeout: Option<Duration>,
    /// Counts the connections the server has read from. A server keeps a clone from its
    /// construction and hands one here at `bind`, so a caller holding the server's clone reads
    /// the count after the server has moved into the app.
    pub read_count: ReadCount,
}

/// One accepted connection, handed to the consumer's closure on its own task.
pub struct Accepted<L: Listener> {
    /// The connection's I/O after its handshake, for hyper's connection builders.
    pub io: Io<L::Io>,
    /// The peer and local addresses and what the TLS handshake settled. `version` is HTTP/2 when
    /// ALPN settled `h2` and HTTP/1.1 otherwise; a consumer building a request's `ConnInfo` sets
    /// the request's own version.
    pub conn: ConnInfo,
    /// Resolves when the drain starts: the closure starts its connection's graceful shutdown then.
    pub draining: Draining,
}

/// The drain's signal as one connection sees it. Cheap to clone; every clone sees the same drain.
#[derive(Clone)]
pub struct Draining {
    signals: Arc<Signals>,
}

impl Draining {
    /// Resolves once the drain has started, at once when it already has.
    pub async fn wait(&self) {
        self.signals.draining.wait_for(|draining| *draining).await;
    }

    /// Whether the drain has started, without waiting.
    pub fn is_draining(&self) -> bool {
        self.signals.draining.read(|draining| *draining)
    }
}

/// The three signals one `Serve` raises, each once.
struct Signals {
    /// Raised by `drain`: every accept loop drops its listener and every connection's
    /// `draining` resolves.
    draining: Watch<bool>,
    /// Raised by `close`: the connections still open are aborted.
    closing: Watch<bool>,
    /// Raised once nothing is left serving: `run` and every accept loop it spawned have ended,
    /// each loop after its connections' tasks, or `drain` or `close` released the listeners of a
    /// `run` that never started. `drain` and `close` wait on it.
    finished: Watch<bool>,
    /// The [`Live`] parts of a `run` not yet dropped.
    live: AtomicUsize,
}

impl Signals {
    fn raise(signal: &Watch<bool>) {
        signal.modify(|raised| *raised = true);
    }
}

/// The accept loop over a server's listeners. Built in a server's `bind`, run by its `serve`,
/// drained and closed by its `drain` and `close`; `run` takes `&self`, so the server holds one
/// `Serve` across the four.
pub struct Serve<L> {
    /// Set by `new`, taken by `run`, or by a `drain` or `close` arriving before it.
    listeners: Mutex<Option<Vec<L>>>,
    runtime: Arc<dyn Runtime>,
    handshake_timeout: Option<Duration>,
    read_count: ReadCount,
    signals: Arc<Signals>,
    /// Every connection's task, and every task hyper spawns through [`executor`](Self::executor).
    turns: Turns,
}

impl<L: Listener> Serve<L> {
    /// Adopts `listeners` through `L`, each accepting TLS under `tls`, the configuration a server's
    /// `Tls::load` built, when the server has TLS. Connections, accept loops and timeouts run on
    /// `runtime`, the app's (`Mounted::runtime()`). Call it from a server's `bind`.
    ///
    /// # Errors
    ///
    /// The first `io::Error` [`Listener::adopt`] answers; the listeners not yet adopted, and those
    /// adopted before it, are dropped: a socket the server opened closes, an inherited one returns
    /// to the activation table.
    pub fn new(
        listeners: Vec<BoundListener>,
        tls: Option<Arc<ServerConfig>>,
        config: &ServeConfig,
        runtime: Arc<dyn Runtime>,
    ) -> io::Result<Serve<L>> {
        let listeners = listeners.into_iter().map(|listener| L::adopt(listener, tls.clone())).collect::<io::Result<Vec<_>>>()?;
        Ok(Serve {
            listeners: Mutex::new(Some(listeners)),
            runtime,
            handshake_timeout: config.handshake_timeout,
            read_count: config.read_count.clone(),
            signals: Arc::new(Signals {
                draining: Watch::new(false),
                closing: Watch::new(false),
                finished: Watch::new(false),
                live: AtomicUsize::new(0),
            }),
            turns: Turns::default(),
        })
    }

    /// hyper's executor for the connections this `Serve` hands out: each task spawned on the
    /// runtime, and polled by [`close_after`](Self::close_after) as the connections are.
    pub fn executor(&self) -> RuntimeExecutor {
        RuntimeExecutor::tracked(Arc::clone(&self.runtime), self.turns.clone())
    }

    /// Accepts on every listener until the drain, each connection on its own task, and returns
    /// once every connection has ended. Each accepted connection is handed to `connection` after
    /// its handshake, which the drain abandons. A second call, or one after `drain` or `close`,
    /// returns at once.
    ///
    /// Dropping the future aborts the connections, as [`close`](Self::close) does, and the accept
    /// loops it spawned end once their connections' tasks have. A waiting `drain` or `close`
    /// returns then, not at the drop.
    ///
    /// # Errors
    ///
    /// An accept loop that panicked, once the connections it accepted have been aborted and their
    /// tasks have ended; the other loops abort theirs and end as they do for a dropped future. A
    /// failed accept is not an error: the loop logs it and retries.
    pub async fn run<F, Fut>(&self, connection: F) -> Result<(), BoxError>
    where
        F: Fn(Accepted<L>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let taken = self.listeners.lock().unwrap_or_else(PoisonError::into_inner).take();
        let Some(listeners) = taken else { return Ok(()) };
        let mut run = Running { _live: Live::new(&self.signals), signals: Arc::clone(&self.signals), loops: Vec::new() };
        let connection = Arc::new(connection);
        for listener in listeners {
            // Held by the spawned future from here, so a loop the runtime drops unrun still lets
            // `finished` rise.
            let live = Live::new(&self.signals);
            let accepting = accept_loop(
                listener,
                Arc::clone(&connection),
                Arc::clone(&self.runtime),
                self.handshake_timeout,
                self.read_count.clone(),
                Arc::clone(&self.signals),
                self.turns.clone(),
            );
            run.loops.push(self.runtime.spawn(Box::pin(async move {
                let _live = live;
                accepting.await;
            })));
        }
        while !run.loops.is_empty() {
            let (index, end) = poll_fn(|cx| {
                for (index, accepting) in run.loops.iter_mut().enumerate() {
                    if let Poll::Ready(end) = Pin::new(accepting).poll(cx) {
                        return Poll::Ready((index, end));
                    }
                }
                Poll::Pending
            })
            .await;
            run.loops.swap_remove(index);
            if let ulo::TaskEnd::Panicked(panic) = end {
                return Err(format!("an accept loop panicked: {panic}").into());
            }
        }
        Ok(())
    }

    /// Stops accepting, drops the listeners and resolves every connection's `draining`, then
    /// waits for the connection tasks to end.
    pub async fn drain(&self) {
        Signals::raise(&self.signals.draining);
        self.release_unserved();
        self.signals.finished.wait_for(|finished| *finished).await;
    }

    /// Aborts every connection task left and waits for the loops to end.
    pub async fn close(&self) {
        Signals::raise(&self.signals.closing);
        self.release_unserved();
        self.signals.finished.wait_for(|finished| *finished).await;
    }

    /// A server's `close` that lets the connections write what the drain's end left them. Its
    /// first poll polls every connection, and every task spawned through
    /// [`executor`](Self::executor), once on the calling thread, an HTTP/2 stream's task before
    /// its connection: an answer that needs no wait, a call's 503 or UNAVAILABLE, is written
    /// there. It then waits for the connections to end, until `grace` resolves, and aborts those
    /// left. Dropped before its end, as the core drops a `close` its bound cuts, it still aborts
    /// them, so no connection outlives the cut.
    pub async fn close_after(&self, grace: impl Future<Output = ()>) {
        let _aborting = AbortOnDrop(self);
        self.turns.give();
        {
            let (mut drained, mut grace) = (pin!(self.drain()), pin!(grace));
            poll_fn(|cx| if drained.as_mut().poll(cx).is_ready() || grace.as_mut().poll(cx).is_ready() { Poll::Ready(()) } else { Poll::Pending }).await;
        }
        self.close().await;
    }

    /// Closes the listeners of a `run` that never started, which no accept loop will close: an
    /// app shut down before it served, or a `listen()` closing the servers it bound before a later
    /// one failed.
    fn release_unserved(&self) {
        let unserved = self.listeners.lock().unwrap_or_else(PoisonError::into_inner).take();
        if unserved.is_some() {
            Signals::raise(&self.signals.finished);
        }
    }
}

/// Raises `closing` when dropped: a `close_after` cut short still aborts the connections. It
/// releases no listeners; `drain`, polled in `close_after`'s first poll, has by the time the
/// guard can drop, and a `Serve` dropped before any of this releases them as its field drops.
struct AbortOnDrop<'a, L: Listener>(&'a Serve<L>);

impl<L: Listener> Drop for AbortOnDrop<'_, L> {
    fn drop(&mut self) {
        Signals::raise(&self.0.signals.closing);
    }
}

/// One part of a `run` still serving: the run itself and each accept loop hold one, and the last
/// to drop raises `finished`. A loop's drops when its task ends, after its connections' tasks.
struct Live(Arc<Signals>);

impl Live {
    fn new(signals: &Arc<Signals>) -> Live {
        signals.live.fetch_add(1, Ordering::AcqRel);
        Live(Arc::clone(signals))
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if self.0.live.fetch_sub(1, Ordering::AcqRel) == 1 {
            Signals::raise(&self.0.finished);
        }
    }
}

/// `run`'s accept loops. Dropped with loops still running, it raises `closing`, so each loop
/// aborts its connections, waits for their tasks to end and returns. The handles are dropped
/// rather than aborted, which detaches the loops: aborting one would drop its connections' handles
/// with no one waiting for their tasks to end.
struct Running {
    _live: Live,
    signals: Arc<Signals>,
    loops: Vec<TaskHandle>,
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.loops.is_empty() {
            Signals::raise(&self.signals.closing);
        }
    }
}

/// What woke the accept loop.
enum Woke<T> {
    Accepted(io::Result<Incoming<T>>),
    Draining,
    Closing,
    Joined,
}

/// Accepts on one listener until the drain, then waits for its connections to end. `close` aborts
/// the connections still running, waiting for each abort to take effect, and the loop then
/// returns. Dropping the listener at the drain is what stops accepting. A panic aborts the
/// connections and waits for their tasks to end before it unwinds out of the loop's task.
async fn accept_loop<L, F, Fut>(
    listener: L,
    connection: Arc<F>,
    runtime: Arc<dyn Runtime>,
    handshake_timeout: Option<Duration>,
    read_count: ReadCount,
    signals: Arc<Signals>,
    turns: Turns,
) where
    L: Listener,
    F: Fn(Accepted<L>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut connections = TaskSet::new(Arc::clone(&runtime) as Arc<dyn ulo::Spawn>);
    let panicked = {
        let mut accepting =
            pin!(accepting(listener, connection, runtime, handshake_timeout, read_count, signals, turns, &mut connections));
        poll_fn(|cx| match std::panic::catch_unwind(AssertUnwindSafe(|| accepting.as_mut().poll(cx))) {
            Ok(Poll::Ready(())) => Poll::Ready(None),
            Ok(Poll::Pending) => Poll::Pending,
            Err(panic) => Poll::Ready(Some(panic)),
        })
        .await
    };
    if let Some(panic) = panicked {
        connections.abort_all();
        connections.join_all().await;
        std::panic::resume_unwind(panic);
    }
}

/// The body of [`accept_loop`]. The connections are the caller's `TaskSet`, so a panic here leaves
/// them to the caller to abort and wait for.
#[allow(clippy::too_many_arguments)]
async fn accepting<L, F, Fut>(
    listener: L,
    connection: Arc<F>,
    runtime: Arc<dyn Runtime>,
    handshake_timeout: Option<Duration>,
    read_count: ReadCount,
    signals: Arc<Signals>,
    turns: Turns,
    connections: &mut TaskSet,
) where
    L: Listener,
    F: Fn(Accepted<L>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    loop {
        let woke = {
            let busy = !connections.is_empty();
            let mut closing = pin!(signals.closing.wait_for(|closing| *closing));
            let mut draining = pin!(signals.draining.wait_for(|draining| *draining));
            let mut accepted = pin!(listener.accept());
            let mut joined = pin!(connections.join_next());
            poll_fn(|cx| {
                if closing.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Woke::Closing);
                }
                if draining.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Woke::Draining);
                }
                if let Poll::Ready(accepted) = accepted.as_mut().poll(cx) {
                    return Poll::Ready(Woke::Accepted(accepted));
                }
                if busy && joined.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Woke::Joined);
                }
                Poll::Pending
            })
            .await
        };
        match woke {
            Woke::Accepted(Ok(incoming)) => {
                connections.spawn(turns.track(serve_connection(
                    incoming,
                    Arc::clone(&runtime),
                    handshake_timeout,
                    Arc::clone(&connection),
                    read_count.clone(),
                    Arc::clone(&signals),
                )));
            }
            Woke::Accepted(Err(error)) => {
                if let Err(refused) = backoff(error, &*runtime).await {
                    tracing::debug!(%refused, "the runtime timing the accept loop's backoff refused it; the loop stops accepting");
                    break;
                }
            }
            Woke::Draining => break,
            Woke::Closing => {
                connections.abort_all();
                connections.join_all().await;
                return;
            }
            Woke::Joined => {}
        }
    }
    drop(listener);
    loop {
        let closed = {
            let mut closing = pin!(signals.closing.wait_for(|closing| *closing));
            let mut joined = pin!(connections.join_next());
            poll_fn(|cx| {
                if closing.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Some(true));
                }
                match joined.as_mut().poll(cx) {
                    Poll::Ready(None) => Poll::Ready(Some(false)),
                    Poll::Ready(Some(_)) => Poll::Ready(None),
                    Poll::Pending => Poll::Pending,
                }
            })
            .await
        };
        match closed {
            Some(true) => {
                connections.abort_all();
                connections.join_all().await;
                return;
            }
            Some(false) => return,
            None => {}
        }
    }
}

/// A connection the peer abandoned between its arrival and the accept is skipped at once. Any
/// other error, running out of file descriptors above all, would fail again immediately, so the
/// loop waits [`ACCEPT_BACKOFF`] first; retrying at once spins a thread for as long as the
/// condition lasts. A runtime that refuses the wait, having shut down, answers `Err`, and the loop
/// ends as the drain ends it.
async fn backoff(error: io::Error, timer: &dyn Runtime) -> Result<(), Refused> {
    if matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset
    ) {
        return Ok(());
    }
    tracing::error!(%error, "accepting a connection failed; retrying in one second");
    timer.try_sleep(ACCEPT_BACKOFF).await
}

/// How long the accept loop waits after an accept fails for a reason other than the peer's: one
/// second. The value is the current one, not a stability promise.
pub const ACCEPT_BACKOFF: Duration = Duration::from_secs(1);

/// How a connection's handshake ended.
enum Handshaken<T> {
    Ready(io::Result<(T, Option<ulo_http::TlsInfo>)>),
    TimedOut,
    Draining,
}

/// One connection: its handshake, bounded by the handshake timeout and abandoned at the drain,
/// then the consumer's closure until the connection ends. A failed or timed-out handshake is
/// routine (scanners, clients that refuse the certificate), so it is logged at `debug` with the
/// peer and the connection dropped.
async fn serve_connection<L, F, Fut>(
    incoming: Incoming<L::Io>,
    runtime: Arc<dyn Runtime>,
    handshake_timeout: Option<Duration>,
    connection: Arc<F>,
    read_count: ReadCount,
    signals: Arc<Signals>,
) where
    L: Listener,
    F: Fn(Accepted<L>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let Incoming { peer, local, handshake } = incoming;
    let outcome = {
        let mut handshake = pin!(handshake);
        let mut draining = pin!(signals.draining.wait_for(|draining| *draining));
        let mut expired = handshake_timeout.map(|timeout| runtime.sleep(timeout));
        poll_fn(|cx| {
            if let Poll::Ready(outcome) = handshake.as_mut().poll(cx) {
                return Poll::Ready(Handshaken::Ready(outcome));
            }
            if draining.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Handshaken::Draining);
            }
            if let Some(expired) = expired.as_mut()
                && expired.as_mut().poll(cx).is_ready()
            {
                return Poll::Ready(Handshaken::TimedOut);
            }
            Poll::Pending
        })
        .await
    };
    let (io, tls) = match outcome {
        Handshaken::Ready(Ok(ready)) => ready,
        Handshaken::Ready(Err(error)) => {
            tracing::debug!(%peer, %error, "TLS handshake failed");
            return;
        }
        Handshaken::TimedOut => {
            tracing::debug!(%peer, ?handshake_timeout, "TLS handshake timed out");
            return;
        }
        Handshaken::Draining => return,
    };
    let h2 = tls.as_ref().and_then(|info| info.alpn.as_deref()) == Some(b"h2".as_slice());
    let version = if h2 { http::Version::HTTP_2 } else { http::Version::HTTP_11 };
    let mut conn = ConnInfo::new(version).peer(peer);
    if let Some(local) = local {
        conn = conn.local(local);
    }
    if let Some(info) = tls {
        conn = conn.tls(info);
    }
    let io = Io::counting(io, read_count);
    (*connection)(Accepted { io, conn, draining: Draining { signals } }).await;
}
