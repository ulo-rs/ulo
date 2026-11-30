//! The per-call queues (transports DESIGN §5.2, flow control): the client's queue of one call's
//! reply items and the server's of one streamed request's items, each held to `max_queued_items`
//! and `max_queued_bytes` with no window on the wire. An item past either bound ends that call
//! `Unavailable` with the reason `overflow`, an item over the byte bound on its own `BadRequest`
//! with the reason `payload_too_large`, and whoever was producing is told to stop: the client
//! sends `cancel` to a streaming server, the server's `err` ends a client's pump.
//!
//! The end-to-end tests run over the TCP link. The one that counts a server's queue exactly runs
//! over a link the test feeds frame by frame, since over a socket the items a client has sent
//! and the items the server has queued differ by whatever is in flight.

use std::error::Error;
use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::{Stream, StreamExt, stream};
use tokio::sync::{Notify, mpsc};
use ulo::app::Bound as Listening;
use ulo::{App, AppHandle, BoxError, CancelReason, Dep, ExecutionRef, Module, ModuleDef, ModuleIdentity, Runtime, Signal, StartupError, controller, handlers, injectable};
use ulo_rpc::link::Inbound as Deliveries;
use ulo_rpc::{
    Ack, CallHeaders, CallerGone, Capabilities, Codec, Data, Delivery, DeliveryMode, Frame, FrameTooLarge, FrameUnencodable, Inbound, Link, Outbound, Subscription, Payload, ReplyPath, RpcClient,
    RpcClientModule, RpcError, ZeroBytes, ZeroCount,
};
use ulo_rpc_tcp::Tcp;
use ulo_runtime_tokio::Tokio;
use ulo_transport::{Classify, Count, ErrorKind};

const PATIENCE: Duration = Duration::from_secs(10);

/// The limit the tests that overflow a queue set, small so the count is read item by item.
const LIMIT: u32 = 8;

const FLOOD: &str = "queue.flood";
const WIDE: &str = "queue.wide";
const IGNORE: &str = "queue.ignore";
const COUNT: &str = "queue.count";
const SUM: &str = "queue.sum";
const ECHO: &str = "queue.echo";
const HANDED: &str = "queue.handed";
const EARLY: &str = "queue.early";
const STRICT: &str = "queue.strict";
const LENIENT: &str = "queue.lenient";
const RELAY: &str = "queue.relay";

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

/// The failure a handler answers with when its request ended failing.
#[derive(Debug)]
struct Cut(String);

impl fmt::Display for Cut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the request was cut short: {}", self.0)
    }
}

impl Error for Cut {}

impl Classify for Cut {
    fn classify(&self) -> ErrorKind {
        ErrorKind::Internal
    }
}

/// What the handlers record: how many items the flood produced, how many calls reached the
/// handler that ignores its request, and the cancel reason of the execution whose handler or
/// producer was dropped, `Some(None)` for one dropped uncancelled.
#[derive(Clone, Default)]
struct Seen(Arc<SeenState>);

#[derive(Default)]
struct SeenState {
    produced: AtomicU64,
    ignoring: AtomicU64,
    dropped: Mutex<Option<Option<CancelReason>>>,
    /// How the task reading `queue.handed`'s request saw it end: `None` until it ends, then the
    /// failure its last item carried, with its kind, `Some(None)` for a clean end.
    handed: Mutex<Option<Option<(ErrorKind, String)>>>,
    /// Raised once `queue.handed` has handed its request over.
    handed_over: Notify,
    /// How the task reading `queue.early`'s request saw it end: `None` until it ends, then the
    /// failure its last item carried, `Some(None)` for a clean end.
    early: Mutex<Option<Option<String>>>,
    /// Items the tasks reading `queue.strict`'s and `queue.lenient`'s requests have read.
    read: AtomicU64,
    /// The failures those tasks read, every one with its kind, as it read it.
    failures: Mutex<Vec<(ErrorKind, String)>>,
}

impl Seen {
    fn produced(&self) -> u64 {
        self.0.produced.load(Ordering::SeqCst)
    }

    fn ignoring(&self) -> u64 {
        self.0.ignoring.load(Ordering::SeqCst)
    }

    fn dropped(&self) -> Option<Option<CancelReason>> {
        *lock(&self.0.dropped)
    }
}

/// Records its execution's cancel reason into [`Seen`] when dropped, with its producer.
struct Recorder {
    exec: ExecutionRef,
    seen: Seen,
}

impl Drop for Recorder {
    fn drop(&mut self) {
        *lock(&self.seen.0.dropped) = Some(self.exec.cancel_reason());
    }
}

#[controller]
struct Queues {
    seen: Dep<Seen>,
}

#[handlers]
impl Queues {
    /// Yields `0, 1, 2, ...` as fast as the link takes them, until its stream is dropped.
    #[ulo_rpc::message("queue.flood")]
    async fn flood(&self, exec: ExecutionRef) -> impl Stream<Item = Result<u64, Never>> {
        let recorder = Recorder { exec, seen: (*self.seen).clone() };
        stream::unfold(recorder, |recorder| async move {
            let n = recorder.seen.0.produced.fetch_add(1, Ordering::SeqCst);
            Some((Ok(n), recorder))
        })
    }

    /// Yields strings of `width` characters as fast as the link takes them, until its stream is
    /// dropped.
    #[ulo_rpc::message("queue.wide")]
    async fn wide(&self, width: Payload<usize>, exec: ExecutionRef) -> impl Stream<Item = Result<String, Never>> {
        let recorder = Recorder { exec, seen: (*self.seen).clone() };
        let item = "x".repeat(width.0);
        stream::unfold(recorder, move |recorder| {
            let item = item.clone();
            async move {
                recorder.seen.0.produced.fetch_add(1, Ordering::SeqCst);
                Some((Ok(item), recorder))
            }
        })
    }

    /// Reads none of its streamed request and answers nothing, so only its execution's
    /// cancellation ends it.
    #[ulo_rpc::message("queue.ignore")]
    async fn ignore(&self, items: Inbound<u64>, exec: ExecutionRef) -> Result<u64, Never> {
        let _items = items;
        let _recorder = Recorder { exec, seen: (*self.seen).clone() };
        self.seen.0.ignoring.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }

    /// Hands its request to a spawned task, as a bidi handler feeding a channel does, and answers
    /// nothing.
    #[ulo_rpc::message("queue.handed")]
    async fn handed(&self, items: Inbound<u64>) -> Result<u64, Never> {
        let seen = (*self.seen).clone();
        tokio::spawn(async move {
            let mut items = items;
            let mut last = None;
            while let Some(item) = items.next().await {
                last = item.err().map(|failed| (failed.classify(), failed.to_string()));
            }
            *lock(&seen.0.handed) = Some(last);
        });
        self.seen.0.handed_over.notify_one();
        std::future::pending().await
    }

    /// Hands its request to a spawned task and answers at once, before the caller's `in_end`.
    #[ulo_rpc::message("queue.early")]
    async fn early(&self, items: Inbound<u64>) -> Result<u64, Never> {
        let seen = (*self.seen).clone();
        tokio::spawn(async move {
            let mut items = items;
            let mut last = None;
            while let Some(item) = items.next().await {
                last = item.err().map(|failed| failed.to_string());
            }
            *lock(&seen.0.early) = Some(last);
        });
        Ok(0)
    }

    /// Hands its request to a spawned task and answers with what that task read: the sum of the
    /// items, or the failure that ended them.
    #[ulo_rpc::message("queue.strict")]
    async fn strict(&self, items: Inbound<u64>) -> Result<u64, Cut> {
        read_on_another_task(items, (*self.seen).clone(), false).await
    }

    /// As `queue.strict`, skipping a failed item and answering the sum of the rest.
    #[ulo_rpc::message("queue.lenient")]
    async fn lenient(&self, items: Inbound<u64>) -> Result<u64, Cut> {
        read_on_another_task(items, (*self.seen).clone(), true).await
    }

    /// Relays each item it reads and skips a failed one, so its reply ends cleanly when its
    /// request ends failing.
    #[ulo_rpc::message("queue.relay")]
    async fn relay(&self, items: Inbound<u64>) -> impl Stream<Item = Result<u64, Never>> {
        items.filter_map(|item| std::future::ready(item.ok().map(Ok)))
    }

    #[ulo_rpc::message("queue.count")]
    async fn count(&self, n: Payload<u64>) -> impl Stream<Item = Result<u64, Never>> {
        stream::iter((0..n.0).map(Ok))
    }

    #[ulo_rpc::message("queue.sum")]
    async fn sum(&self, items: Inbound<u64>) -> Result<u64, Never> {
        let mut items = items;
        let mut total = 0;
        while let Some(item) = items.next().await {
            total += item.expect("every item decodes");
        }
        Ok(total)
    }

    #[ulo_rpc::message("queue.echo")]
    async fn echo(&self, n: Payload<u64>) -> Result<u64, Never> {
        Ok(n.0)
    }
}

/// Reads `items` on a spawned task, recording each item and failure into `seen`, and answers the
/// sum, or the first failure unless `lenient`.
async fn read_on_another_task(items: Inbound<u64>, seen: Seen, lenient: bool) -> Result<u64, Cut> {
    let (verdict, answered) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut items = items;
        let mut sum = 0;
        let mut failed = None;
        while let Some(item) = items.next().await {
            match item {
                Ok(n) => {
                    sum += n;
                    seen.0.read.fetch_add(1, Ordering::SeqCst);
                }
                Err(err) => {
                    lock(&seen.0.failures).push((err.classify(), format!("{err:?}")));
                    failed.get_or_insert(Cut(err.to_string()));
                }
            }
        }
        let _ = verdict.send(match failed {
            Some(cut) if !lenient => Err(cut),
            _ => Ok(sum),
        });
    });
    answered.await.unwrap_or_else(|_| Err(Cut("the reading task ended without a verdict".to_owned())))
}

struct Root(Seen);

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.value(self.0.clone());
        m.controller::<Queues>();
    }
}

/// A server over `link` whose streamed requests queue up to `queued` items.
async fn listening<L: Link>(link: L, queued: Count, seen: Seen) -> Result<App<Listening>, StartupError> {
    serving(ulo_rpc::Server::new(link).max_queued_items(queued), seen).await
}

async fn serving<L: Link>(server: ulo_rpc::Server<L>, seen: Seen) -> Result<App<Listening>, StartupError> {
    App::builder(Root(seen)).runtime(Tokio::current()).wire()?.connect().await?.bind(server).listen().await
}

struct Running {
    addr: std::net::SocketAddr,
    handle: AppHandle,
    serving: tokio::task::JoinHandle<()>,
    client: RpcClient,
    seen: Seen,
}

/// A TCP server whose streamed requests queue up to `queued` items, and a client of it with the
/// default limit.
async fn start(queued: Count) -> Running {
    started(ulo_rpc::Server::new(Tcp::new("127.0.0.1:0")).max_queued_items(queued)).await
}

/// [`start`] with `server` as it is configured.
async fn started(server: ulo_rpc::Server<Tcp>) -> Running {
    let seen = Seen::default();
    let app = serving(server, seen.clone()).await.map_err(Box::new).expect("the server binds");
    let addr = app.addresses().first().map(|bound| bound.addr).expect("the server's address");
    let handle = app.handle();
    let serving = tokio::spawn(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    });
    let client = RpcClient::new(Tcp::new(addr.to_string()), Arc::new(Tokio::current())).expect("a client on the bound address");
    Running { addr, handle, serving, client, seen }
}

impl Running {
    async fn stop(self) {
        let _ = tokio::time::timeout(PATIENCE, self.handle.close(Signal::new("test"))).await.expect("close finished in time");
        let _ = tokio::time::timeout(PATIENCE, self.serving).await.expect("serve ended in time");
    }
}

/// Polls `done` every millisecond until it holds, failing the test after [`PATIENCE`].
async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let waited = tokio::time::timeout(PATIENCE, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    assert!(waited.is_ok(), "{what} did not happen within {PATIENCE:?}");
}

/// What a stream yields, to its end.
async fn drained<T: Send + 'static>(items: impl Stream<Item = Result<T, RpcError>>) -> Vec<Result<T, RpcError>> {
    tokio::time::timeout(PATIENCE, items.collect::<Vec<_>>()).await.expect("the stream ended in time")
}

/// Asserts `items` are `0..limit` followed by one `Unavailable` whose reason is `overflow`.
fn overflowed_after(items: Vec<Result<u64, RpcError>>, limit: u64) {
    let read: Vec<u64> = items.iter().map_while(|item| item.as_ref().ok().copied()).collect();
    assert_eq!(read, (0..limit).collect::<Vec<_>>(), "the items held before the overflow: {items:?}");
    assert_eq!(items.len() as u64, limit + 1, "the stream did not end at its overflow: {items:?}");
    let error = items.into_iter().last().and_then(Result::err).expect("the stream ends with the overflow");
    assert_eq!((error.kind(), error.reason()), (ErrorKind::Unavailable, Some("overflow")), "{error}");
    assert!(error.message().contains(&format!("{limit} reply items")), "the error names the limit: {error}");
}

/// F547: a server streaming to a caller that reads nothing fills the client's queue to its limit,
/// and the item past it ends the call: the server's producer stops before the caller reads a
/// thing, and the caller then reads exactly the items held and the overflow. The producer is
/// always ready: an item it sends once the TCP link has read the client's `cancel`, and before the
/// server has taken it, is dropped before the wire, and the server records `ClientCancelled`; the
/// unit test beside the client asserts the `cancel` frame itself.
#[tokio::test]
async fn a_reply_stream_nobody_reads_ends_overflow_after_its_limit_and_its_producer_is_cancelled() {
    let running = start(Count::Default).await;
    let client = running.client.clone().max_queued_items(Count::Max(LIMIT)).expect("a limit of eight");
    let items = client.stream::<_, u64>(FLOOD, &()).await.expect("the stream opens");
    let seen = running.seen.clone();
    eventually("the producer's cancellation, with nothing read", || seen.dropped().is_some()).await;
    let ended = seen.dropped().flatten();
    assert_eq!(ended, Some(CancelReason::ClientCancelled), "how the producer ended");
    assert!(seen.produced() > u64::from(LIMIT), "the producer stopped before the queue overflowed: {}", seen.produced());
    overflowed_after(drained(items).await, u64::from(LIMIT));
    running.stop().await;
}

/// The client's queue holds 1,024 reply items when its limit is left at `Count::Default`.
#[tokio::test]
async fn a_client_s_default_limit_is_1024_reply_items() {
    let running = start(Count::Default).await;
    let items = running.client.stream::<_, u64>(FLOOD, &()).await.expect("the stream opens");
    let seen = running.seen.clone();
    eventually("the producer's cancellation, with nothing read", || seen.dropped().is_some()).await;
    overflowed_after(drained(items).await, 1024);
    running.stop().await;
}

/// What a reply stream of `width`-character strings yields: the items read before its end, and
/// the error it ends with, which is an overflow.
fn overflowed_reply(items: Vec<Result<String, RpcError>>, width: usize) -> (usize, RpcError) {
    ended_reply(items, width, (ErrorKind::Unavailable, "overflow"))
}

/// [`overflowed_reply`] for a stream that ends with an error of `expected` kind and reason.
fn ended_reply(items: Vec<Result<String, RpcError>>, width: usize, expected: (ErrorKind, &str)) -> (usize, RpcError) {
    let read = items.iter().take_while(|item| item.is_ok()).count();
    assert!(items.iter().take(read).all(|item| item.as_ref().is_ok_and(|text| text.len() == width)), "an item arrived altered");
    assert_eq!(items.len(), read + 1, "the stream did not end at its refused item: {} items", items.len());
    let error = items.into_iter().last().and_then(Result::err).expect("the stream ends with the refusal");
    assert_eq!((error.kind(), error.reason()), (expected.0, Some(expected.1)), "{error}");
    (read, error)
}

/// F584: a few large reply items meet the client's byte bound with its item bound, 1,024, far
/// away: three items of 302 encoded bytes fit 1,000 and the fourth ends the call, the producer
/// cancelled before the caller reads anything.
#[tokio::test]
async fn a_few_large_reply_items_meet_the_client_s_byte_bound_far_below_its_item_bound() {
    let running = start(Count::Default).await;
    let client = running.client.clone().max_queued_bytes(1000).expect("a bound of 1,000 bytes");
    let items = client.stream::<_, String>(WIDE, &300usize).await.expect("the stream opens");
    let seen = running.seen.clone();
    eventually("the producer's cancellation, with nothing read", || seen.dropped().is_some()).await;
    assert_eq!(seen.dropped().flatten(), Some(CancelReason::ClientCancelled), "how the producer ended");
    let (read, error) = overflowed_reply(drained(items).await, 300);
    assert_eq!(read, 3, "the items held at the byte bound");
    assert!(error.message().contains("of 302 bytes, would have passed 1000 bytes, the client's `max_queued_bytes`"), "{error}");
    running.stop().await;
}

/// F584: the client's byte bound is 4 MiB unset: 63 items of 65,538 encoded bytes fit, the 64th
/// would pass 4,194,304.
#[tokio::test]
async fn a_client_s_default_byte_bound_is_4_mib() {
    let running = start(Count::Default).await;
    let items = running.client.stream::<_, String>(WIDE, &65_536usize).await.expect("the stream opens");
    let seen = running.seen.clone();
    eventually("the producer's cancellation, with nothing read", || seen.dropped().is_some()).await;
    let (read, error) = overflowed_reply(drained(items).await, 65_536);
    assert_eq!(read, 63, "the items held at the default byte bound");
    assert!(error.message().contains("would have passed 4194304 bytes"), "{error}");
    running.stop().await;
}

/// F584, Q29-15: a reply item over the client's byte bound on its own ends the call at its
/// arrival, `BadRequest` with the reason `payload_too_large` and the message naming the item's
/// size, rather than waiting for room no read can make; its producer is cancelled as at an
/// overflow.
#[tokio::test]
async fn a_reply_item_over_the_client_s_byte_bound_on_its_own_ends_the_call_at_once() {
    let running = start(Count::Default).await;
    let client = running.client.clone().max_queued_bytes(100).expect("a bound of 100 bytes");
    let items = client.stream::<_, String>(WIDE, &300usize).await.expect("the stream opens");
    let seen = running.seen.clone();
    eventually("the producer's cancellation", || seen.dropped().is_some()).await;
    assert_eq!(seen.dropped().flatten(), Some(CancelReason::ClientCancelled), "how the producer ended");
    let (read, error) = ended_reply(drained(items).await, 300, (ErrorKind::BadRequest, "payload_too_large"));
    assert_eq!(read, 0, "an item over the bound on its own was held");
    assert!(error.message().contains("the stream's next reply item, of 302 bytes, is over the client's `max_queued_bytes` of 100 on its own"), "{error}");
    running.stop().await;
}

/// F584: a streamed request of large items meets the server's byte bound, 4 MiB unset, with its
/// item bound far away, and the caller is answered `overflow` naming the byte bound.
#[tokio::test]
async fn a_server_s_default_byte_bound_is_4_mib() {
    let running = start(Count::Default).await;
    let source = stream::iter(std::iter::repeat_with(|| "x".repeat(65_536)));
    let answer = tokio::time::timeout(PATIENCE, running.client.send_stream::<_, u64>(IGNORE, source)).await.expect("answered in time");
    let error = answer.expect_err("the overflow ends the call");
    assert_eq!((error.kind(), error.reason()), (ErrorKind::Unavailable, Some("overflow")), "{error}");
    assert!(error.message().contains("would have passed 4194304 bytes, the server's `max_queued_bytes`"), "{error}");
    running.stop().await;
}

/// F548: a streamed request whose handler reads none of it fills the server's queue, and the item
/// past the limit ends the call: the caller is answered `Unavailable` with the reason `overflow`,
/// and its pump stops pulling from the source, which would otherwise run without end. The source
/// is always ready, so the queue may overflow before the call's task first runs, and then the
/// handler never starts; the exact count, and the handler's cancellation, are the fed link's
/// test below.
#[tokio::test]
async fn a_streamed_request_its_handler_does_not_read_ends_overflow_and_its_client_stops_sending() {
    let running = start(Count::Max(LIMIT)).await;
    let pulled = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&pulled);
    let source = stream::iter(0u64..).inspect(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    let answer = tokio::time::timeout(PATIENCE, running.client.send_stream::<_, u64>(IGNORE, source)).await.expect("answered in time");
    let error = answer.expect_err("the overflow ends the call");
    assert_eq!((error.kind(), error.reason()), (ErrorKind::Unavailable, Some("overflow")), "{error}");
    assert!(error.message().contains("`max_queued_items`"), "the error names the setting: {error}");
    let after = pulled.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(pulled.load(Ordering::SeqCst), after, "the client kept pulling items once the call had ended");
    running.stop().await;
}

/// A request handed to another task ends there too when its queue overflows, and ends failing: a
/// reader outside the call's task is not woken by the call's cancellation, and must not read the
/// request as complete.
#[tokio::test]
async fn a_request_read_on_another_task_ends_failing_at_its_overflow() {
    let running = start(Count::Max(LIMIT)).await;
    // The flood waits for the handler: a queue that overflows before the call's task first runs
    // ends the call with its handler never started, and so with nothing handed over.
    let seen = running.seen.clone();
    let handed_over = stream::once(async move { seen.0.handed_over.notified().await }).filter_map(|()| std::future::ready(None));
    let source = stream::iter([0u64]).chain(handed_over).chain(stream::iter(1u64..));
    let answer = tokio::time::timeout(PATIENCE, running.client.send_stream::<_, u64>(HANDED, source)).await.expect("answered in time");
    assert_eq!(answer.expect_err("the overflow ends the call").reason(), Some("overflow"));
    let seen = running.seen.clone();
    eventually("the reading task's end", || lock(&seen.0.handed).is_some()).await;
    let ended = lock(&running.seen.0.handed).clone().flatten();
    assert_eq!(ended.map(|(kind, _)| kind), Some(ErrorKind::Unavailable), "the reading task saw its request end cleanly");
    running.stop().await;
}

/// A request handed to another task by a handler that answers before the caller's `in_end` ends
/// there failing once the call has ended, not cleanly: the task read part of the request, which
/// is not the whole (F573). The caller sends one item and never `in_end`. Planted break: the
/// call's registration dropping the request's queue rather than cutting it.
#[tokio::test]
async fn a_request_read_on_another_task_ends_failing_when_its_call_ends_first() {
    let running = start(Count::Default).await;
    let source = stream::iter([0u64]).chain(stream::pending());
    let answer = tokio::time::timeout(PATIENCE, running.client.send_stream::<_, u64>(EARLY, source)).await.expect("answered in time");
    assert_eq!(answer.expect("the handler answers"), 0);
    let seen = running.seen.clone();
    eventually("the reading task's end", || lock(&seen.0.early).is_some()).await;
    let ended = lock(&running.seen.0.early).clone().flatten();
    assert_eq!(ended.as_deref(), Some("`payload` was cut short: its call ended before the caller's last item"), "how the reading task saw its request end");
    running.stop().await;
}

/// A request handed to another task ends there `Cancelled` when the caller's connection closes
/// before `in_end`: the link lost the caller, which is not the server ending the call. The caller
/// is a plain socket writing `open` and one `in`, then closing. Planted break: the call's
/// registration cutting the request `Ended` whatever its execution was cancelled with.
#[tokio::test]
async fn a_request_read_on_another_task_ends_cancelled_when_its_caller_s_connection_closes() {
    let running = start(Count::Default).await;
    let mut socket = std::net::TcpStream::connect(running.addr).expect("the server accepts");
    for frame in [Frame::open(1, HANDED, CallHeaders::new()), Frame::input(1, Data::new("0"))] {
        let bytes = Codec::Json.encode_frame(&frame).expect("the frame encodes");
        let len = u32::try_from(bytes.len()).expect("a frame under 4 GiB");
        socket.write_all(&len.to_be_bytes()).expect("the prefix is written");
        socket.write_all(&bytes).expect("the frame is written");
    }
    tokio::time::timeout(PATIENCE, running.seen.0.handed_over.notified()).await.expect("the handler handed its request over in time");
    drop(socket);
    let seen = running.seen.clone();
    eventually("the reading task's end", || lock(&seen.0.handed).is_some()).await;
    let ended = lock(&running.seen.0.handed).clone().flatten();
    let expected = (ErrorKind::Cancelled, "`payload` was cut short: the caller went away: the link lost it".to_owned());
    assert_eq!(ended, Some(expected), "how the reading task saw its request end");
    running.stop().await;
}

/// The server's queue holds 1,024 items of a streamed request when `max_queued_items` is not set.
#[tokio::test]
async fn a_server_s_default_limit_is_1024_request_items() {
    let running = started(ulo_rpc::Server::new(Tcp::new("127.0.0.1:0"))).await;
    let answer = tokio::time::timeout(PATIENCE, running.client.send_stream::<_, u64>(IGNORE, stream::iter(0u64..))).await.expect("answered in time");
    let error = answer.expect_err("the overflow ends the call");
    assert_eq!((error.kind(), error.reason()), (ErrorKind::Unavailable, Some("overflow")), "{error}");
    assert!(error.message().contains("had 1024 items"), "the error names the default limit: {error}");
    running.stop().await;
}

/// A provider holding the client a module binds.
#[injectable]
struct Holder {
    client: Dep<RpcClient>,
}

/// Imports a client module of the server at its address with a limit of [`LIMIT`].
struct Holding(std::net::SocketAddr);

impl Module for Holding {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_value(&self.0)
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(RpcClientModule::for_root(Tcp::new(self.0)).max_queued_items(Count::Max(LIMIT)));
        m.provide::<Holder>();
    }
}

/// The limit set on `RpcClientModule` is the limit of the client it binds.
#[tokio::test]
async fn a_client_module_s_limit_is_its_client_s() {
    let running = start(Count::Default).await;
    let app = App::builder(Holding(running.addr)).runtime(Tokio::current()).wire().expect("the client wires").connect().await.expect("the client connects");
    let holder = app.get::<Holder>().await.expect("the provider resolves");
    let items = holder.client.stream::<_, u64>(FLOOD, &()).await.expect("the stream opens");
    let seen = running.seen.clone();
    eventually("the producer's cancellation, with nothing read", || seen.dropped().is_some()).await;
    overflowed_after(drained(items).await, u64::from(LIMIT));
    let _ = app.close(Signal::new("test")).await;
    running.stop().await;
}

/// A caller and a handler that read as items arrive move ten times the default limit, in both
/// directions, with no overflow.
#[tokio::test]
async fn readers_that_keep_up_move_ten_times_the_default_limit() {
    let running = start(Count::Default).await;
    let total = 10 * 1024u64;
    let items = running.client.stream::<_, u64>(COUNT, &total).await.expect("the stream opens");
    let read: Vec<u64> = drained(items).await.into_iter().map(|item| item.expect("no item overflowed")).collect();
    assert_eq!(read, (0..total).collect::<Vec<_>>(), "every reply item arrived in order");
    let sum = tokio::time::timeout(PATIENCE, running.client.send_stream::<_, u64>(SUM, stream::iter(0..total))).await.expect("answered in time");
    assert_eq!(sum.expect("no request item overflowed"), total * (total - 1) / 2, "every request item reached the handler");
    running.stop().await;
}

/// A limit of one leaves a call answered by one reply as it was, and a stream of one item still
/// takes its `end`, which fits past the limit as a call's last frame.
#[tokio::test]
async fn a_limit_of_one_leaves_a_unary_call_and_a_stream_s_end_alone() {
    let running = start(Count::Max(1)).await;
    let client = running.client.clone().max_queued_items(Count::Max(1)).expect("a limit of one");
    let echoed = tokio::time::timeout(PATIENCE, client.request::<_, u64>(ECHO, &7u64)).await.expect("answered in time");
    assert_eq!(echoed.expect("the unary call is answered"), 7);
    let items = client.stream::<_, u64>(COUNT, &1u64).await.expect("the stream opens");
    let read: Vec<u64> = drained(items).await.into_iter().map(|item| item.expect("the one item and the end fit")).collect();
    assert_eq!(read, vec![0]);
    let sum = tokio::time::timeout(PATIENCE, client.send_stream::<_, u64>(SUM, stream::iter([5u64]))).await.expect("answered in time");
    assert_eq!(sum.expect("a one-item request fits a limit of one"), 5);
    running.stop().await;
}

/// `Count::Max(0)` would end every stream at its first item, and is refused where each side's
/// limit is written: the client's builder at once, the client module when the app wires, the
/// server in `prepare`.
#[tokio::test]
async fn a_zero_limit_is_refused_on_the_client_its_module_and_the_server() {
    let client = RpcClient::new(Tcp::new("127.0.0.1:9"), Arc::new(Tokio::current())).expect("a client");
    let refused: ZeroCount = client.max_queued_items(Count::Max(0)).err().expect("the client refuses a zero limit");
    assert_eq!(refused.link(), "tcp");
    assert_eq!(
        refused.to_string(),
        "`RpcClient::max_queued_items(Count::Max(0))` on the tcp link would end every stream at its first reply item; write `Count::Unlimited` to remove the limit"
    );

    let wired = App::builder(ClientRoot(Mutex::new(Some(RpcClientModule::for_root(Tcp::new("127.0.0.1:9")).max_queued_items(Count::Max(0))))))
        .runtime(Tokio::current())
        .wire();
    let error = wired.err().expect("the module refuses a zero limit when the app wires").to_string();
    assert!(error.contains("`RpcClientModule::max_queued_items(Count::Max(0))` on the tcp link"), "{error}");

    let error = listening(Tcp::new("127.0.0.1:0"), Count::Max(0), Seen::default()).await.err().expect("the server refuses a zero limit");
    assert!(matches!(error, StartupError::Configure(_)), "a zero limit is a `Configure` refusal: {error}");
    let text = chain(&error);
    assert!(
        text.contains("`.max_queued_items(Count::Max(0))` would end every streamed request at its first item; write `Count::Unlimited` to remove the limit"),
        "{text}"
    );
}

/// F584: a zero byte bound would end every stream at its first item, and is refused where each
/// side's bound is written, as a zero item limit is.
#[tokio::test]
async fn a_zero_byte_bound_is_refused_on_the_client_its_module_and_the_server() {
    let client = RpcClient::new(Tcp::new("127.0.0.1:9"), Arc::new(Tokio::current())).expect("a client");
    let refused: ZeroBytes = client.max_queued_bytes(0).err().expect("the client refuses a zero byte bound");
    assert_eq!(refused.link(), "tcp");
    assert_eq!(
        refused.to_string(),
        "`RpcClient::max_queued_bytes(0)` on the tcp link would end every stream at its first reply item; write `u64::MAX` to remove the limit"
    );

    let wired = App::builder(ClientRoot(Mutex::new(Some(RpcClientModule::for_root(Tcp::new("127.0.0.1:9")).max_queued_bytes(0)))))
        .runtime(Tokio::current())
        .wire();
    let error = wired.err().expect("the module refuses a zero byte bound when the app wires").to_string();
    assert!(error.contains("`RpcClientModule::max_queued_bytes(0)` on the tcp link"), "{error}");

    let server = ulo_rpc::Server::new(Tcp::new("127.0.0.1:0")).max_queued_bytes(0);
    let error = serving(server, Seen::default()).await.err().expect("the server refuses a zero byte bound");
    assert!(matches!(error, StartupError::Configure(_)), "a zero byte bound is a `Configure` refusal: {error}");
    let text = chain(&error);
    assert!(
        text.contains("`.max_queued_bytes(0)` would end every streamed request at its first item; write `u64::MAX` to remove the limit"),
        "{text}"
    );
}

/// `error` and every source under it, joined.
fn chain(error: &(dyn Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// Imports one client module, taken once.
struct ClientRoot(Mutex<Option<RpcClientModule<Tcp>>>);

impl Module for ClientRoot {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        if let Some(module) = lock(&self.0).take() {
            m.import(module);
        }
    }
}

/// A link whose inbound stream the test feeds, telling the test when the server drains it.
struct Fed {
    inbound: Mutex<Option<Deliveries>>,
    drained: Arc<Notify>,
}

impl Link for Fed {
    const NAME: &'static str = "fed";

    fn capabilities(&self) -> Capabilities {
        Capabilities::new(DeliveryMode::Addressed).codec(Codec::Json)
    }

    async fn listen(&self, _patterns: &[Subscription]) -> Result<Deliveries, BoxError> {
        lock(&self.inbound).take().ok_or_else(|| "the fed link listened twice".into())
    }

    async fn connect(&self, _runtime: &Arc<dyn Runtime>) -> Result<Outbound, BoxError> {
        Err("the fed link has no client side".into())
    }

    async fn drain(&self) {
        self.drained.notify_one();
    }

    async fn close(&self) -> Result<(), BoxError> {
        Ok(())
    }
}

fn delivery(frame: Frame, reply: Option<ReplyPath>) -> Delivery {
    Delivery { frame, reply, ack: Ack::none() }
}

/// The server's queue holds exactly its limit: the items up to it leave the call running with
/// nothing answered, the one past it answers `overflow` and cancels the handler `Explicit`, and
/// what arrives for the call after that, `in_end` included, is dropped.
#[tokio::test]
async fn a_server_s_queue_holds_exactly_its_limit() {
    let (deliveries, inbound) = mpsc::unbounded_channel::<Delivery>();
    let mut inbound = inbound;
    let drained = Arc::new(Notify::new());
    let link = Fed { inbound: Mutex::new(Some(Box::pin(stream::poll_fn(move |cx| inbound.poll_recv(cx))))), drained: Arc::clone(&drained) };
    let seen = Seen::default();
    let app = listening(link, Count::Max(LIMIT), seen.clone()).await.map_err(Box::new).expect("the server binds");
    let handle = app.handle();
    let serving = tokio::spawn(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    });

    let sent: Arc<Mutex<Vec<Frame>>> = Arc::default();
    let recording = Arc::clone(&sent);
    let reply = ReplyPath::new(move |frame| {
        lock(&recording).push(frame);
        Box::pin(async { Ok(()) })
    });
    let item = |n: u64| delivery(Frame::input(1, Data::new(n.to_string())), None);
    let opened = Frame::open(1, IGNORE, CallHeaders::new());
    deliveries.send(delivery(opened, Some(reply))).expect("the server reads its link");
    for n in 0..u64::from(LIMIT) {
        deliveries.send(item(n)).expect("the server reads its link");
    }
    // A unary call after the items is answered once every item before it has been routed.
    let echo = Frame::req(2, ECHO, CallHeaders::new(), Data::new("3"));
    let echo_sent = Arc::clone(&sent);
    let echo_reply = ReplyPath::new(move |frame| {
        lock(&echo_sent).push(frame);
        Box::pin(async { Ok(()) })
    });
    deliveries.send(delivery(echo, Some(echo_reply))).expect("the server reads its link");
    let answered = Arc::clone(&sent);
    eventually("the unary call's answer", || lock(&answered).iter().any(|frame| frame.id() == Some(2))).await;
    assert!(lock(&sent).iter().all(|frame| frame.id() != Some(1)), "the call was answered at its limit: {:?}", lock(&sent));
    assert_eq!(seen.dropped(), None, "the handler ended with its queue at the limit");

    let seen_entered = seen.clone();
    eventually("the handler's start", || seen_entered.ignoring() == 1).await;
    deliveries.send(item(u64::from(LIMIT))).expect("the server reads its link");
    let ended = Arc::clone(&sent);
    eventually("the overflow's answer", || lock(&ended).iter().any(|frame| frame.id() == Some(1))).await;
    deliveries.send(item(u64::from(LIMIT) + 1)).expect("the server reads its link");
    deliveries.send(delivery(Frame::in_end(1), None)).expect("the server reads its link");
    eventually("the handler's end", || seen.dropped().is_some()).await;
    assert_eq!(seen.dropped(), Some(Some(CancelReason::Explicit)), "how the handler's execution ended");
    let answers: Vec<Frame> = lock(&sent).iter().filter(|frame| frame.id() == Some(1)).cloned().collect();
    let [Frame::Err { error, .. }] = answers.as_slice() else { panic!("the call's one answer is an `err`: {answers:?}") };
    let reason = error.details.iter().find_map(|detail| match detail {
        ulo_transport::Detail::ErrorInfo { reason, .. } => Some(reason.as_str()),
        _ => None,
    });
    assert_eq!((error.kind, reason), (ErrorKind::Unavailable, Some("overflow")), "{error:?}");
    assert!(error.message.contains("had 8 items waiting for its handler"), "the answer names the limit: {error:?}");

    // The inbound stream ends once the drain has begun, as a link's does.
    let closing = tokio::spawn(async move { handle.close(Signal::new("test")).await });
    tokio::time::timeout(PATIENCE, drained.notified()).await.expect("the server drained its link");
    drop(deliveries);
    let _ = tokio::time::timeout(PATIENCE, closing).await.expect("close finished in time");
    let _ = tokio::time::timeout(PATIENCE, serving).await.expect("serve ended in time");
}

/// A server over a [`Fed`] link whose streamed requests queue up to [`LIMIT`] items, every call
/// answered on one record.
struct Feeding {
    deliveries: mpsc::UnboundedSender<Delivery>,
    sent: Arc<Mutex<Vec<Frame>>>,
    seen: Seen,
    handle: AppHandle,
    drained: Arc<Notify>,
    serving: tokio::task::JoinHandle<()>,
}

impl Feeding {
    async fn start() -> Feeding {
        Feeding::start_with(|server| server.max_queued_items(Count::Max(LIMIT))).await
    }

    /// A server over a [`Fed`] link configured by `configure`.
    async fn start_with(configure: impl FnOnce(ulo_rpc::Server<Fed>) -> ulo_rpc::Server<Fed>) -> Feeding {
        Feeding::start_app(configure, None).await
    }

    /// [`start`](Self::start) on an app whose drain window is `drain`.
    async fn start_draining(drain: Duration) -> Feeding {
        Feeding::start_app(|server| server.max_queued_items(Count::Max(LIMIT)), Some(drain)).await
    }

    async fn start_app(configure: impl FnOnce(ulo_rpc::Server<Fed>) -> ulo_rpc::Server<Fed>, drain: Option<Duration>) -> Feeding {
        let (deliveries, mut inbound) = mpsc::unbounded_channel::<Delivery>();
        let drained = Arc::new(Notify::new());
        let link = Fed { inbound: Mutex::new(Some(Box::pin(stream::poll_fn(move |cx| inbound.poll_recv(cx))))), drained: Arc::clone(&drained) };
        let seen = Seen::default();
        let mut builder = App::builder(Root(seen.clone())).runtime(Tokio::current());
        if let Some(drain) = drain {
            builder = builder.drain_timeout(drain);
        }
        let app = async { builder.wire()?.connect().await?.bind(configure(ulo_rpc::Server::new(link))).listen().await };
        let app = app.await.map_err(|error: StartupError| Box::new(error)).expect("the server binds");
        let handle = app.handle();
        let serving = tokio::spawn(async move {
            let _ = app.serve(std::future::pending::<Signal>()).await;
        });
        Feeding { deliveries, sent: Arc::default(), seen, handle, drained, serving }
    }

    /// A reply path recording every frame into [`answers`](Self::answers).
    fn reply(&self) -> ReplyPath {
        let recording = Arc::clone(&self.sent);
        ReplyPath::new(move |frame| {
            lock(&recording).push(frame);
            Box::pin(async { Ok(()) })
        })
    }

    /// Opens call 1 on `pattern`.
    fn open(&self, pattern: &str) {
        self.open_with(pattern, CallHeaders::new());
    }

    /// Opens call 1 on `pattern` carrying `headers`.
    fn open_with(&self, pattern: &str, headers: CallHeaders) {
        let opened = Frame::open(1, pattern, headers);
        self.deliveries.send(delivery(opened, Some(self.reply()))).expect("the server reads its link");
    }

    /// Opens call 1 on `queue.handed`, sends it one item and waits for its handler to hand the
    /// request over.
    async fn hand_over(&self, headers: CallHeaders) {
        self.open_with(HANDED, headers);
        self.items(0..1);
        tokio::time::timeout(PATIENCE, self.seen.0.handed_over.notified()).await.expect("the handler handed its request over in time");
    }

    /// How the task reading `queue.handed`'s request saw it end, once it has.
    async fn handed(&self) -> Option<(ErrorKind, String)> {
        let seen = self.seen.clone();
        eventually("the reading task's end", || lock(&seen.0.handed).is_some()).await;
        lock(&self.seen.0.handed).clone().flatten()
    }

    /// Sends call 1 the items `items`, with no await between them, so the server routes them all
    /// before any reader runs.
    fn items(&self, items: std::ops::Range<u64>) {
        self.wide_items(items, 1);
    }

    /// [`items`](Self::items), each number written `width` bytes wide, padded with the leading
    /// spaces JSON allows.
    fn wide_items(&self, items: std::ops::Range<u64>, width: usize) {
        for n in items {
            let item = Frame::input(1, Data::new(format!("{n:>width$}")));
            self.deliveries.send(delivery(item, None)).expect("the server reads its link");
        }
    }

    fn answers(&self) -> Vec<Frame> {
        lock(&self.sent).clone()
    }

    async fn stop(self) {
        let handle = self.handle;
        let closing = tokio::spawn(async move { handle.close(Signal::new("test")).await });
        tokio::time::timeout(PATIENCE, self.drained.notified()).await.expect("the server drained its link");
        drop(self.deliveries);
        let _ = tokio::time::timeout(PATIENCE, closing).await.expect("close finished in time");
        let _ = tokio::time::timeout(PATIENCE, self.serving).await.expect("serve ended in time");
    }
}

/// Asserts `frame` is the `err` an overflow answers: `Unavailable`, the reason `overflow`, the
/// message naming the server's limit.
fn is_overflow_answer(frame: &Frame) {
    let Frame::Err { error, .. } = frame else { panic!("the call's answer is not an `err`: {frame:?}") };
    let reason = error.details.iter().find_map(|detail| match detail {
        ulo_transport::Detail::ErrorInfo { reason, .. } => Some(reason.as_str()),
        _ => None,
    });
    assert_eq!((error.kind, reason), (ErrorKind::Unavailable, Some("overflow")), "{error:?}");
    assert!(error.message.contains("had 8 items waiting for its handler"), "the answer names the limit: {error:?}");
}

/// A handler that answers from a request its queue cut short is not the call's answer: the reader,
/// on another task, reads the overflow once as the request's last item and the items it had not
/// read never, and the call is answered `overflow` whether the handler returns the failure or
/// skips it and answers `Ok`. The server routes the burst in one turn, so the reader and the
/// handler run after the halt and before the call's task observes its cancellation.
#[tokio::test]
async fn a_handler_answering_from_a_request_cut_short_is_answered_overflow() {
    for pattern in [STRICT, LENIENT] {
        let feeding = Feeding::start().await;
        feeding.open(pattern);
        feeding.items(0..1);
        let seen = feeding.seen.clone();
        eventually("the reader's first item", || seen.0.read.load(Ordering::SeqCst) == 1).await;
        feeding.items(1..u64::from(LIMIT) + 2);
        eventually("the call's answer", || !feeding.answers().is_empty()).await;
        let answers = feeding.answers();
        let [answer] = answers.as_slice() else { panic!("{pattern}: the call's one answer: {answers:?}") };
        is_overflow_answer(answer);
        let failures = lock(&seen.0.failures).clone();
        assert_eq!(
            failures,
            vec![(ErrorKind::Unavailable, format!("Overflowed {{ param: \"payload\", limit: {LIMIT} }}"))],
            "{pattern}: the reader read the overflow once, as an `Unavailable` failure"
        );
        assert_eq!(seen.0.read.load(Ordering::SeqCst), 1, "{pattern}: the reader read items left unread at the overflow");
        feeding.stop().await;
    }
}

/// A reply relaying a request ends with the overflow, never with the clean `end` the relay gives
/// once its request ends, failing, under it.
#[tokio::test]
async fn a_relayed_reply_ends_overflow_and_not_cleanly() {
    let feeding = Feeding::start().await;
    feeding.open(RELAY);
    feeding.items(0..1);
    eventually("the first relayed item", || !feeding.answers().is_empty()).await;
    feeding.items(1..u64::from(LIMIT) + 2);
    eventually("the call's end", || feeding.answers().len() > 1).await;
    let answers = feeding.answers();
    let [Frame::Item { .. }, last] = answers.as_slice() else { panic!("the relayed item, then the call's end: {answers:?}") };
    is_overflow_answer(last);
    feeding.stop().await;
}

/// The one answer call 1 received, an `err` of kind `unavailable` with the reason `overflow`, and
/// its message.
fn overflow_message(answers: &[Frame]) -> String {
    answer_message(answers, (ErrorKind::Unavailable, "overflow"))
}

/// The one answer call 1 received, an `err` of `expected` kind and reason, and its message.
fn answer_message(answers: &[Frame], expected: (ErrorKind, &str)) -> String {
    let [Frame::Err { error, .. }] = answers else { panic!("the call's one answer is an `err`: {answers:?}") };
    let reason = error.details.iter().find_map(|detail| match detail {
        ulo_transport::Detail::ErrorInfo { reason, .. } => Some(reason.as_str()),
        _ => None,
    });
    assert_eq!((error.kind, reason), (expected.0, Some(expected.1)), "{error:?}");
    error.message.clone()
}

/// F584: the server's queue holds exactly its byte bound with its item bound far away: two items
/// of 40 bytes leave the call running under a bound of 100, and the third, which would take the
/// queue to 120, answers `overflow` naming the byte bound and cancels the handler `Explicit`.
#[tokio::test]
async fn a_server_s_queue_holds_exactly_its_byte_bound() {
    let feeding = Feeding::start_with(|server| server.max_queued_bytes(100)).await;
    feeding.open(IGNORE);
    let seen = feeding.seen.clone();
    eventually("the handler's start", || seen.ignoring() == 1).await;
    feeding.wide_items(0..2, 40);
    // A unary call after the items is answered once every item before it has been routed.
    let echoed = Arc::clone(&feeding.sent);
    let reply = ReplyPath::new(move |frame| {
        lock(&echoed).push(frame);
        Box::pin(async { Ok(()) })
    });
    let echo = Frame::req(2, ECHO, CallHeaders::new(), Data::new("3"));
    feeding.deliveries.send(delivery(echo, Some(reply))).expect("the server reads its link");
    eventually("the unary call's answer", || feeding.answers().iter().any(|frame| frame.id() == Some(2))).await;
    assert!(feeding.answers().iter().all(|frame| frame.id() != Some(1)), "the call was answered under its byte bound: {:?}", feeding.answers());
    assert_eq!(seen.dropped(), None, "the handler ended with its queue under the byte bound");

    feeding.wide_items(2..3, 40);
    eventually("the overflow's answer", || feeding.answers().iter().any(|frame| frame.id() == Some(1))).await;
    eventually("the handler's end", || seen.dropped().is_some()).await;
    assert_eq!(seen.dropped(), Some(Some(CancelReason::Explicit)), "how the handler's execution ended");
    let answers: Vec<Frame> = feeding.answers().into_iter().filter(|frame| frame.id() == Some(1)).collect();
    let message = overflow_message(&answers);
    assert!(message.contains("the next one, of 40 bytes, would have passed 100 bytes, the server's `max_queued_bytes`"), "{message}");
    feeding.stop().await;
}

/// F584, Q29-15: a request item over the server's byte bound on its own ends the call at once, on
/// an empty queue, answered `bad_request` with the reason `payload_too_large` and the item's size,
/// its handler cancelled `Explicit` as at an overflow.
#[tokio::test]
async fn a_request_item_over_the_server_s_byte_bound_on_its_own_ends_the_call_at_once() {
    let feeding = Feeding::start_with(|server| server.max_queued_bytes(100)).await;
    feeding.open(IGNORE);
    let seen = feeding.seen.clone();
    eventually("the handler's start", || seen.ignoring() == 1).await;
    feeding.wide_items(0..1, 101);
    eventually("the refusal's answer", || !feeding.answers().is_empty()).await;
    eventually("the handler's end", || seen.dropped().is_some()).await;
    assert_eq!(seen.dropped(), Some(Some(CancelReason::Explicit)), "how the handler's execution ended");
    let message = answer_message(&feeding.answers(), (ErrorKind::BadRequest, "payload_too_large"));
    assert!(message.contains("the streamed request's next item, of 101 bytes, is over the server's `max_queued_bytes` of 100 on its own"), "{message}");
    feeding.stop().await;
}

/// Q29-15: an item that passes the byte bound only with the bytes already waiting is an overflow,
/// `unavailable`, even at the bound's whole size, since the handler's reads make room for it.
#[tokio::test]
async fn an_item_of_the_whole_byte_bound_behind_waiting_bytes_is_an_overflow() {
    let feeding = Feeding::start_with(|server| server.max_queued_bytes(100)).await;
    feeding.open(IGNORE);
    let seen = feeding.seen.clone();
    eventually("the handler's start", || seen.ignoring() == 1).await;
    feeding.wide_items(0..1, 10);
    feeding.wide_items(1..2, 100);
    eventually("the overflow's answer", || !feeding.answers().is_empty()).await;
    let message = overflow_message(&feeding.answers());
    assert!(message.contains("the next one, of 100 bytes, would have passed 100 bytes, the server's `max_queued_bytes`"), "{message}");
    feeding.stop().await;
}

/// Q29-15: a reader on another task reads an item over the byte bound on its own as `TooLarge`
/// naming the bound, a `BadRequest` failure, and the call is answered `payload_too_large`.
#[tokio::test]
async fn a_request_cut_short_by_an_item_over_its_byte_bound_ends_failing_with_too_large() {
    let feeding = Feeding::start_with(|server| server.max_queued_bytes(100)).await;
    feeding.open(STRICT);
    feeding.items(0..1);
    let seen = feeding.seen.clone();
    eventually("the reader's first item", || seen.0.read.load(Ordering::SeqCst) == 1).await;
    feeding.wide_items(1..2, 101);
    eventually("the call's answer", || !feeding.answers().is_empty()).await;
    answer_message(&feeding.answers(), (ErrorKind::BadRequest, "payload_too_large"));
    let failures = lock(&seen.0.failures).clone();
    assert_eq!(
        failures,
        vec![(ErrorKind::BadRequest, "TooLarge { param: \"payload\", limit: 100 }".to_owned())],
        "the reader read the refused item once, as a `BadRequest` failure"
    );
    feeding.stop().await;
}

/// Q29-15: over the TCP link, a caller whose streamed request carries an item over the server's
/// byte bound on its own is answered the server's `BadRequest` with the reason
/// `payload_too_large`, the message naming the server's bound.
#[tokio::test]
async fn a_caller_is_told_the_server_refused_an_item_over_its_byte_bound() {
    let running = started(ulo_rpc::Server::new(Tcp::new("127.0.0.1:0")).max_queued_bytes(100)).await;
    let source = stream::iter(["x".repeat(200)]);
    let answer = tokio::time::timeout(PATIENCE, running.client.send_stream::<_, u64>(IGNORE, source)).await.expect("answered in time");
    let error = answer.expect_err("the item over the bound ends the call");
    assert_eq!((error.kind(), error.reason()), (ErrorKind::BadRequest, Some("payload_too_large")), "{error}");
    assert!(error.message().contains("of 202 bytes, is over the server's `max_queued_bytes` of 100 on its own"), "{error}");
    running.stop().await;
}

/// F584: a reader on another task reads a byte overflow once, as `OverflowedBytes` naming the
/// bound, and the call is answered `overflow`.
#[tokio::test]
async fn a_request_cut_short_by_its_byte_bound_ends_failing_with_overflowed_bytes() {
    let feeding = Feeding::start_with(|server| server.max_queued_bytes(100)).await;
    feeding.open(STRICT);
    feeding.items(0..1);
    let seen = feeding.seen.clone();
    eventually("the reader's first item", || seen.0.read.load(Ordering::SeqCst) == 1).await;
    feeding.wide_items(1..4, 40);
    eventually("the call's answer", || !feeding.answers().is_empty()).await;
    overflow_message(&feeding.answers());
    let failures = lock(&seen.0.failures).clone();
    assert_eq!(
        failures,
        vec![(ErrorKind::Unavailable, "OverflowedBytes { param: \"payload\", limit: 100 }".to_owned())],
        "the reader read the byte overflow once, as an `Unavailable` failure"
    );
    feeding.stop().await;
}

/// What a reader on another task reads last when the server ended its request's call before
/// `in_end`.
const CALL_ENDED: &str = "`payload` was cut short: its call ended before the caller's last item";

/// A request handed to another task ends there `Cancelled` when its caller leaves before
/// `in_end`, by its `cancel`, delivered with its reply path, or by a link that lost it, delivering
/// `cancel` with none, and the source says which; a call its caller left is answered nothing.
/// Planted break: the call's registration cutting the request `Ended` whatever its execution was
/// cancelled with.
#[tokio::test]
async fn a_request_read_on_another_task_ends_cancelled_when_its_caller_leaves() {
    for (sent_cancel, how) in [(true, "it sent `cancel`"), (false, "the link lost it")] {
        let feeding = Feeding::start().await;
        feeding.hand_over(CallHeaders::new()).await;
        let reply = sent_cancel.then(|| feeding.reply());
        feeding.deliveries.send(delivery(Frame::cancel(1), reply)).expect("the server reads its link");
        let expected = (ErrorKind::Cancelled, format!("`payload` was cut short: the caller went away: {how}"));
        assert_eq!(feeding.handed().await, Some(expected), "a caller that left ({how})");
        assert!(feeding.answers().is_empty(), "a call its caller left was answered ({how}): {:?}", feeding.answers());
        feeding.stop().await;
    }
}

/// A request handed to another task ends there `TooLarge`, naming the link's bound, when its link
/// refuses one of its items for its size and delivers `in_too_large`: the server ended the call,
/// not the caller, and answers it `bad_request` with `payload_too_large` in the words the TCP link
/// writes for a frame over its `max_frame`. Planted break: the link's refusal read as the
/// caller's `cancel`.
#[tokio::test]
async fn a_request_read_on_another_task_ends_too_large_when_its_link_refuses_an_item() {
    let feeding = Feeding::start().await;
    feeding.hand_over(CallHeaders::new()).await;
    feeding.deliveries.send(delivery(Frame::in_too_large(1, 2_000, 1_000), Some(feeding.reply()))).expect("the server reads its link");
    assert_eq!(feeding.handed().await, Some((ErrorKind::BadRequest, "`payload` is larger than 1000 bytes".to_owned())), "the request's end");
    eventually("the call's answer", || !feeding.answers().is_empty()).await;
    let message = answer_message(&feeding.answers(), (ErrorKind::BadRequest, "payload_too_large"));
    assert_eq!(message, "a frame of 2000 bytes is over the server's `max_frame` of 1000 bytes");
    feeding.stop().await;
}

/// A request handed to another task ends there `CallEnded` when its handler's answer fails to send
/// for a fault of the server's own side, a broker's publish among them: the server ended the call,
/// cancelling it `ReplyFailed`. A send the link fails with `CallerGone`, its caller's connection
/// closed, bare or wrapped in an error of the link's own, ends it `Cancelled`, the caller having left. Planted break: every failed send read as
/// the caller leaving.
#[tokio::test]
async fn a_request_read_on_another_task_ends_call_ended_when_its_answer_fails_to_send() {
    let departed = "`payload` was cut short: the caller went away: the link lost it";
    for (failure, expected) in [("broker", CALL_ENDED), ("gone", departed), ("wrapped", departed)] {
        let feeding = Feeding::start().await;
        let failing = ReplyPath::new(move |_| {
            Box::pin(async move {
                match failure {
                    "gone" => Err(BoxError::from(CallerGone::new("the connection closed"))),
                    // A link wrapping its send errors keeps the caller's departure on `source()`.
                    "wrapped" => Err(BoxError::from(WrappedSend(BoxError::from(CallerGone::new("the connection closed"))))),
                    _ => Err(BoxError::from("the broker connection is down")),
                }
            })
        });
        feeding.deliveries.send(delivery(Frame::open(1, EARLY, CallHeaders::new()), Some(failing))).expect("the server reads its link");
        feeding.items(0..1);
        let seen = feeding.seen.clone();
        eventually("the reading task's end", || lock(&seen.0.early).is_some()).await;
        assert_eq!(lock(&seen.0.early).clone(), Some(Some(expected.to_owned())), "a send failing as `{failure}`");
        feeding.stop().await;
    }
}

/// A request handed to another task ends there `CallEnded`, `Unavailable`, when the server ends
/// its call before `in_end`: at the call's deadline, answered `timeout`, and at the drain's end,
/// answered `unavailable`. The handler answering first is the TCP test above. Planted break:
/// every cancellation before `in_end` read as the caller leaving.
#[tokio::test]
async fn a_request_read_on_another_task_ends_call_ended_when_the_server_ends_its_call() {
    let feeding = Feeding::start().await;
    let mut headers = CallHeaders::new();
    headers.insert("deadline-ms", "50");
    feeding.hand_over(headers).await;
    assert_eq!(feeding.handed().await, Some((ErrorKind::Unavailable, CALL_ENDED.to_owned())), "at the call's deadline");
    eventually("the call's answer", || !feeding.answers().is_empty()).await;
    let answers = feeding.answers();
    let [Frame::Err { error, .. }] = answers.as_slice() else { panic!("the call's one answer is an `err`: {answers:?}") };
    assert_eq!(error.kind, ErrorKind::Timeout, "{error:?}");
    feeding.stop().await;

    let feeding = Feeding::start_draining(Duration::from_millis(50)).await;
    feeding.hand_over(CallHeaders::new()).await;
    let handle = feeding.handle.clone();
    let closing = tokio::spawn(async move { handle.close(Signal::new("test")).await });
    assert_eq!(feeding.handed().await, Some((ErrorKind::Unavailable, CALL_ENDED.to_owned())), "at the drain's end");
    eventually("the call's answer", || !feeding.answers().is_empty()).await;
    let answers = feeding.answers();
    let [Frame::Err { error, .. }] = answers.as_slice() else { panic!("the call's one answer is an `err`: {answers:?}") };
    assert_eq!(error.kind, ErrorKind::Unavailable, "{error:?}");
    feeding.stop().await;
    let _ = tokio::time::timeout(PATIENCE, closing).await.expect("close finished in time");
}

/// A reply frame the link refuses as `FrameTooLarge` or `FrameUnencodable` is replaced by an `err`
/// of kind `internal` under the call's id, whether the link answers the error bare or wrapped in an
/// error of its own. Planted break: the two read at the top level of the failure alone.
#[tokio::test]
async fn a_reply_the_link_refuses_for_itself_is_replaced_by_an_internal_error() {
    let too_large = "the reply is larger than the link carries";
    let unencodable = "the reply could not be encoded";
    for (failure, expected) in
        [("large", too_large), ("wrapped large", too_large), ("unencodable", unencodable), ("wrapped unencodable", unencodable)]
    {
        let feeding = Feeding::start().await;
        let sent = Arc::clone(&feeding.sent);
        let refusing = ReplyPath::new(move |frame| {
            let refused = !matches!(frame, Frame::Err { .. });
            lock(&sent).push(frame);
            Box::pin(async move {
                if !refused {
                    return Ok(());
                }
                let error = match failure {
                    "large" | "wrapped large" => BoxError::from(FrameTooLarge::new(2, 1)),
                    _ => BoxError::from(FrameUnencodable::new(Codec::Json, "not JSON")),
                };
                Err(if failure.starts_with("wrapped") { BoxError::from(WrappedSend(error)) } else { error })
            })
        });
        feeding.deliveries.send(delivery(Frame::req(1, "queue.count", CallHeaders::new(), Data::new("1")), Some(refusing))).expect("the server reads its link");
        eventually("the call's `err`", || feeding.answers().iter().any(|frame| matches!(frame, Frame::Err { .. }))).await;
        let answers = feeding.answers();
        let Some(Frame::Err { id, error, .. }) = answers.last() else { panic!("a reply failing as `{failure}`: {answers:?}") };
        assert_eq!((*id, error.kind, error.message.as_str()), (1, ErrorKind::Internal, expected), "a reply failing as `{failure}`");
        feeding.stop().await;
    }
}

/// A link's own error around the one its transport raised.
#[derive(Debug)]
struct WrappedSend(BoxError);

impl std::fmt::Display for WrappedSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the reply was not sent: {}", self.0)
    }
}

impl std::error::Error for WrappedSend {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
