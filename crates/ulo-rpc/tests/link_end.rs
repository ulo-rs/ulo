//! A link whose inbound stream ends before the drain fails `serve`, which shuts the app down, and
//! every call in flight is answered first: a request whose handler is still running and a stream
//! between two items each read `err` of kind `unavailable` with the shutdown phrase on their reply
//! paths, and the app's shutdown reports the transport's failure. A call no handler takes writes
//! its own answer first. A reply path that never takes the answer holds `serve` for the app's
//! drain window and no longer.
//!
//! The test feeds the link's inbound stream and ends it by dropping its sender. Each handler
//! signals once it is running, so the stream ends while both calls are in flight.

use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_core::Stream;
use futures_util::{StreamExt, stream};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use ulo::{App, BoxError, BoxFuture, Dep, Module, ModuleDef, ModuleIdentity, Runtime, Shutdown, ShutdownError, ShutdownFailure, Signal, controller, handlers};
use ulo_rpc::link::Inbound;
use ulo_rpc::{Ack, CallHeaders, Capabilities, Codec, Data, Delivery, DeliveryMode, Frame, Link, Outbound, ReplyPath, Subscription};
use ulo_transport::{Classify, ErrorKind};

const HELD: &str = "link_end.held";
const STREAMED: &str = "link_end.streamed";

/// The longest any one wait below lasts before it fails the test.
const PATIENCE: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Never;

impl fmt::Display for Never {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("never raised")
    }
}

impl Error for Never {}

impl Classify for Never {
    fn classify(&self) -> ErrorKind {
        ErrorKind::Internal
    }
}

/// Notified once per handler that starts.
#[derive(Clone, Default)]
struct Entered(Arc<Notify>);

#[controller]
struct Handlers {
    entered: Dep<Entered>,
}

#[handlers]
impl Handlers {
    /// Runs until its execution is cancelled.
    #[ulo_rpc::message("link_end.held")]
    async fn held(&self) -> Result<u32, Never> {
        self.entered.0.notify_one();
        std::future::pending().await
    }

    /// One item, then nothing until its execution is cancelled.
    #[ulo_rpc::message("link_end.streamed")]
    async fn streamed(&self) -> impl Stream<Item = Result<u32, Never>> {
        stream::iter([Ok(1)]).chain(stream::pending())
    }
}

struct Root(Entered);

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.value(self.0.clone());
        m.controller::<Handlers>();
    }
}

/// A link whose inbound stream the test feeds and ends.
struct Scripted(Mutex<Option<Inbound>>);

impl Link for Scripted {
    const NAME: &'static str = "scripted";

    fn capabilities(&self) -> Capabilities {
        Capabilities::new(DeliveryMode::Addressed).codec(Codec::Json)
    }

    async fn listen(&self, _patterns: &[Subscription]) -> Result<Inbound, BoxError> {
        lock(&self.0).take().ok_or_else(|| "the scripted link listened twice".into())
    }

    async fn connect(&self, _runtime: &Arc<dyn Runtime>) -> Result<Outbound, BoxError> {
        Err("the scripted link has no client side".into())
    }

    async fn drain(&self) {}

    async fn close(&self) -> Result<(), BoxError> {
        Ok(())
    }
}

struct Running {
    entered: Entered,
    serving: JoinHandle<Result<Shutdown, ShutdownError>>,
    deliveries: mpsc::UnboundedSender<Delivery>,
}

impl Running {
    async fn start(drain: Duration) -> Running {
        let (deliveries, mut receiver) = mpsc::unbounded_channel::<Delivery>();
        let inbound: Inbound = Box::pin(stream::poll_fn(move |cx| receiver.poll_recv(cx)));
        let entered = Entered::default();
        let app = App::builder(Root(entered.clone()))
            .runtime(ulo_runtime_tokio::Tokio::current())
            .drain_timeout(drain)
            .wire()
            .expect("the app wires")
            .connect()
            .await
            .expect("the app connects")
            .bind(ulo_rpc::Server::new(Scripted(Mutex::new(Some(inbound)))))
            .listen()
            .await
            .expect("the server binds");
        let serving = tokio::spawn(app.serve(std::future::pending::<Signal>()));
        Running { entered, serving, deliveries }
    }

    fn deliver(&self, frame: Frame, reply: ReplyPath) {
        self.deliveries.send(Delivery { frame, reply: Some(reply), ack: Ack::none() }).expect("the server reads its inbound stream");
    }

    /// Ends the link's inbound stream and waits for the app's shutdown to finish.
    async fn end_inbound(self) -> Result<Shutdown, ShutdownError> {
        drop(self.deliveries);
        within("the app's shutdown", self.serving).await.expect("the serving task ends")
    }
}

/// A reply path whose frames `frames` receives.
fn replies() -> (ReplyPath, mpsc::UnboundedReceiver<Frame>) {
    let (frames, received) = mpsc::unbounded_channel();
    let path = ReplyPath::new(move |frame: Frame| -> BoxFuture<'static, Result<(), BoxError>> {
        let frames = frames.clone();
        Box::pin(async move {
            frames.send(frame)?;
            Ok(())
        })
    });
    (path, received)
}

fn request(id: u64, pattern: &str) -> Frame {
    Frame::req(id, pattern, CallHeaders::new(), Data::new(b"null".as_slice()))
}

/// Asserts `frame` is call `id`'s `unavailable` with the shutdown phrase.
fn shut_down(frame: Option<Frame>, id: u64, what: &str) {
    match frame {
        Some(Frame::Err { id: answered, error, .. }) => {
            assert_eq!(answered, id, "{what}: the answer names the call");
            assert_eq!((error.kind, error.message.as_str()), (ErrorKind::Unavailable, ulo_transport::SHUTDOWN_MESSAGE), "{what}: {error:?}");
        }
        other => panic!("{what} was not answered `unavailable` when the link's inbound stream ended: {other:?}"),
    }
}

/// Asserts the shutdown reports the RPC transport's `serve` failing on the link's end.
fn serve_failed(outcome: Result<Shutdown, ShutdownError>) {
    let failed = outcome.expect_err("a shutdown started by a failed `serve` reports the failure");
    assert!(matches!(failed.failures.first(), Some(ShutdownFailure::Serve { .. })), "the first failure is the transport's `serve`: {failed}");
    assert!(failed.to_string().contains("the scripted link stopped delivering before the drain"), "{failed}");
}

/// Planted break: `serve` returning its error without cancelling and waiting for the calls in
/// flight, which aborts both and writes nothing on either path.
#[tokio::test(flavor = "current_thread")]
async fn the_calls_in_flight_when_the_inbound_stream_ends_are_answered_unavailable() {
    let running = Running::start(Duration::from_secs(2)).await;
    let (held, mut held_frames) = replies();
    running.deliver(request(1, HELD), held);
    within("the held handler starting", running.entered.0.notified()).await;
    let (streamed, mut streamed_frames) = replies();
    running.deliver(request(2, STREAMED), streamed);
    let first = within("the stream's first item", streamed_frames.recv()).await;
    assert!(matches!(&first, Some(Frame::Item { id: 2, data, .. }) if data.as_bytes() == b"1"), "{first:?}");

    serve_failed(running.end_inbound().await);
    shut_down(held_frames.recv().await, 1, "a request whose handler was running");
    shut_down(streamed_frames.recv().await, 2, "a stream between two items");
    assert!(held_frames.recv().await.is_none(), "a second frame on the request's path");
    assert!(streamed_frames.recv().await.is_none(), "a frame after the stream's `unavailable`");
}

/// A reply path whose send never completes holds `serve` for the drain window and no longer, on
/// tokio's paused clock: the call is aborted unanswered and the app shuts down. Planted breaks: a
/// wait unbounded by the window, which never returns and fails at the test's patience; no wait,
/// which shuts down at once.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_reply_path_that_never_takes_the_answer_holds_serve_for_the_drain_window() {
    let window = Duration::from_millis(100);
    let running = Running::start(window).await;
    let blocked = ReplyPath::new(|_frame: Frame| -> BoxFuture<'static, Result<(), BoxError>> { Box::pin(std::future::pending()) });
    running.deliver(request(1, HELD), blocked);
    within("the held handler starting", running.entered.0.notified()).await;

    let ending = tokio::time::Instant::now();
    serve_failed(running.end_inbound().await);
    let held = ending.elapsed();
    assert!(held >= window && held < 2 * window, "`serve` held the shutdown for {held:?} under a drain window of {window:?}");
}

/// A call to a pattern no handler takes, its answer still being written when the inbound stream
/// ends, is waited for as a routed call is: its `pattern_unhandled` reaches the caller. The reply
/// path takes 10 ms of tokio's paused clock against a drain window of 2 s. Planted break: the
/// call left unregistered, which `serve` does not wait for and aborts unanswered.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_call_no_handler_takes_is_answered_before_serve_returns() {
    let running = Running::start(Duration::from_secs(2)).await;
    let (frames, mut received) = mpsc::unbounded_channel();
    let slow = ReplyPath::new(move |frame: Frame| -> BoxFuture<'static, Result<(), BoxError>> {
        let frames = frames.clone();
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            frames.send(frame)?;
            Ok(())
        })
    });
    running.deliver(request(3, "link_end.unhandled"), slow);

    serve_failed(running.end_inbound().await);
    let answer = received.recv().await;
    assert!(
        matches!(&answer, Some(Frame::Err { id: 3, error, .. }) if error.kind == ErrorKind::Unavailable && error.message.contains("no handler")),
        "a call no handler takes, mid-answer when the inbound stream ended: {answer:?}"
    );
}

async fn within<F: IntoFuture>(what: &str, fut: F) -> F::Output {
    tokio::time::timeout(PATIENCE, fut).await.unwrap_or_else(|_| panic!("{what} did not finish within {PATIENCE:?}"))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
