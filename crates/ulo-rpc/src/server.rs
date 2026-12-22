//! `ulo_rpc::Server<L>`: the core's `Server` for [`Rpc`] over one link.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::{Either, select};
use futures_util::{FutureExt, StreamExt};
use ulo::{Bound, BoundAddr, BoxError, DrainToken, ModuleName, MountedHandler, Mounted, Shape, Spawn, Transport, TypeName};
use ulo_transport::prepare::{Failure, Failures, Names, zero_bound, zero_count};
use ulo_transport::{Admission, Count, ShedLog, TaskSet, Turns};
use ulo_transport::sync::Watch;

use crate::handler::{Kind, RpcHandler};
use crate::codec::Codec;
use crate::dispatch::{self, Route, Settling, Shared};
use crate::frame::PayloadKind;
use crate::link::{Delivery, Inbound, Instances, Link, Subscription};
use crate::queue;
use crate::transport::Rpc;

/// `timeout_grace` at `Bound::Default`, the HTTP server's.
const DEFAULT_TIMEOUT_GRACE: Duration = Duration::from_secs(1);

/// `shed_retry_after` unset, the HTTP and gRPC servers'.
const DEFAULT_SHED_RETRY_AFTER: Duration = Duration::from_secs(1);

/// The RPC server over link `L`: it serves every RPC handler the app mounts, routing each call by
/// its pattern. Bind one per link with `App::bind`, as in
/// `app.bind(ulo_rpc::Server::new(ulo_rpc_tcp::Tcp::new("0.0.0.0:7000")))`.
///
/// ```
/// use std::time::Duration;
/// use ulo::Bound;
/// use ulo_rpc::config::Count;
///
/// let server = ulo_rpc::Server::new(ulo_rpc_tcp::Tcp::new("0.0.0.0:7000"))
///     .max_inflight(Count::Max(256))
///     .timeout_grace(Bound::After(Duration::from_millis(500)));
/// # drop(server);
/// ```
///
/// # Startup
///
/// `prepare`, the first step of the app's `listen()`, calls [`Link::prepare`],
/// [`Link::max_inflight`] and [`Link::subscribable`], the last with every pattern it routes. It
/// refuses the following, each reported with every server's configuration failures before any
/// server binds:
///
/// - a handler value that is not an [`RpcHandler`];
/// - a handler with no pattern, an empty one, or one holding whitespace or a control character;
/// - two handlers for one pattern;
/// - a handler whose shape the link does not carry, a streamed shape on UDP;
/// - an `#[event]` handler with a streamed shape, and a request handler declared `every_instance`;
/// - an event declared `every_instance` on a link without that capability, TCP and UDP;
/// - a binary payload, read or answered, on a JSON link;
/// - `max_inflight(Count::Max(0))`, `max_queued_items(Count::Max(0))`, `max_queued_bytes(0)` and
///   `timeout_grace(Bound::After(Duration::ZERO))`;
/// - whatever [`Link::prepare`] or [`Link::subscribable`] refuses.
///
/// On a link without [`single_delivery`](crate::Capabilities::single_delivery) it logs one `warn`
/// naming how many request patterns and one-instance event patterns it mounts, and refuses
/// nothing. `bind` calls [`Link::listen`] with every mounted pattern and the [`Instances`] its
/// handler declares. A pattern is used as written: a controller's `.at(prefix)` does not apply,
/// and `wire()` refuses a prefix on a controller whose handlers are all RPC handlers.
///
/// # Serving
///
/// Each call runs in its own task on the app's runtime. Over the in-flight limit a call is
/// answered `err` of kind `unavailable` with a `RetryAfter` detail,
/// [`shed_retry_after`](Self::shed_retry_after), and its delivery acknowledged once that answer is
/// sent, as a refusal during the drain is: a broker redelivering it would run a call whose caller
/// was told it was refused. Once the drain has begun, the server keeps serving
/// the calls in flight after the link's inbound stream ends. An inbound stream that ends before
/// the drain is a link failure: every call in flight is cancelled, its execution with
/// `CancelReason::Explicit`, and answered `err` of kind `unavailable` with the shutdown phrase on
/// its reply path, and the refusals already under way are sent; `serve` then returns an error,
/// which shuts the app down. A call to a pattern no handler takes writes its own
/// `pattern_unhandled` answer. `serve` waits for those answers within the app's drain window, and
/// a call that has not written its answer by then, its reply path blocked, is aborted unanswered
/// and logged at `warn`. An event's handler still running is aborted, its delivery left unsettled for
/// a broker to redeliver.
///
/// # Shutdown
///
/// The drain calls [`Link::drain`], after which a new call is answered `err` of kind
/// `unavailable`, then waits until the inbound stream has ended and every such refusal has been
/// sent, bounded by the app's drain deadline. `close` aborts what is still running and calls
/// [`Link::close`]. A refusal not yet sent, or a delivery the inbound stream had ready and the
/// server had not read, is logged at `warn` with the count, since its caller gets no answer.
pub struct Server<L> {
    pub(crate) link: L,
    pub(crate) max_inflight: Count,
    pub(crate) max_queued_items: Count,
    pub(crate) max_queued_bytes: u64,
    pub(crate) timeout_grace: Bound,
    pub(crate) shed_retry_after: Duration,
    /// Set by `prepare`.
    pub(crate) shared: Option<Arc<Shared>>,
    /// The log `shared`'s admission counts into, set by `prepare` and named by `bind`.
    pub(crate) shed: Option<ShedLog>,
    /// Set by `bind`, taken by `serve`.
    pub(crate) inbound: Mutex<Option<Inbound>>,
    /// Raised by `close`; `serve` aborts its calls and returns.
    pub(crate) closing: Watch<bool>,
}

impl<L: Link> Server<L> {
    /// A server over `link` with the defaults: 1,024 calls in flight, 1,024 items or 4 MiB queued
    /// per streamed request, a one-second timeout grace and a one-second retry hint when shedding.
    pub fn new(link: L) -> Self {
        Server {
            link,
            max_inflight: Count::Default,
            max_queued_items: Count::Default,
            max_queued_bytes: queue::DEFAULT_MAX_QUEUED_BYTES,
            timeout_grace: Bound::Default,
            shed_retry_after: DEFAULT_SHED_RETRY_AFTER,
            shared: None,
            shed: None,
            inbound: Mutex::new(None),
            closing: Watch::new(false),
        }
    }

    /// Calls in flight at once: 1,024 at `Count::Default` (`Count::DEFAULT_MAX_INFLIGHT`), none at
    /// `Count::Unlimited`. `Count::Max(0)` is refused in `prepare`. `prepare` hands it to the link
    /// through `Link::max_inflight`. A link declaring `native_backpressure` stops taking requests
    /// from its broker at the bound, AMQP through its prefetch and Kafka by pausing its
    /// partitions, so they wait in the broker; on every other link a request over the bound is
    /// refused `unavailable` with a `RetryAfter` detail, [`shed_retry_after`](Self::shed_retry_after).
    pub fn max_inflight(mut self, calls: Count) -> Self {
        self.max_inflight = calls;
        self
    }

    /// How long a request refused over `max_inflight` is asked to wait before a retry: one second
    /// unset, the HTTP server's `Retry-After` and the gRPC server's `grpc-retry-pushback-ms`. The
    /// refusal's `err` carries it as its `RetryAfter` detail, written in whole seconds rounded up,
    /// as HTTP's `Retry-After` is, which `RpcError::details().retry_after()` reads back. An event
    /// over the bound gets none: it has no reply, and is left unacknowledged for a broker to
    /// redeliver.
    pub fn shed_retry_after(mut self, after: Duration) -> Self {
        self.shed_retry_after = after;
        self
    }

    /// The items of one streamed request that may wait for its handler to read them: 1,024 at
    /// `Count::Default`, none at `Count::Unlimited`, which leaves
    /// [`max_queued_bytes`](Self::max_queued_bytes) alone bounding the queue. `Count::Max(0)` is
    /// refused in `prepare`. The item arriving past the limit ends that call: its handler's execution is
    /// cancelled `CancelReason::Explicit`, the items it had not read are dropped and its request
    /// ends failing, `ExtractError::Overflowed` its last item on whatever task reads it, never
    /// with the end `in_end` gives, and the call is answered `err` of kind `unavailable` with the
    /// reason `overflow` whatever the handler returns, on which the client stops sending. The link's
    /// reader never waits for room, since it serves every call on the link. The limit holds without
    /// telling the client how much room is left: the reserved `credit` frame is that window, and no
    /// link sends it.
    ///
    /// An item count is not a memory bound; [`max_queued_bytes`](Self::max_queued_bytes) is, and
    /// the call ends at whichever of the two its next item would pass first.
    pub fn max_queued_items(mut self, items: Count) -> Self {
        self.max_queued_items = items;
        self
    }

    /// The bytes the items of one streamed request waiting for its handler may carry, counted as
    /// each item's encoded payload, `d`: 4 MiB unset, four frames at the TCP link's 1 MiB
    /// `max_frame` default, and the item bound's worth of 4 KiB items, so a stream of smaller items
    /// meets `max_queued_items` first and one of larger items this. The item that would take the
    /// bytes waiting past it ends the call as an item past `max_queued_items` does: the handler's
    /// execution is cancelled `CancelReason::Explicit`, its request ends failing with
    /// `ExtractError::OverflowedBytes`, and the call is answered `err` of kind `unavailable` with
    /// the reason `overflow`. An item over the bound on its own ends the call at once, however fast
    /// the handler reads: its request ends failing with `ExtractError::TooLarge` naming the bound,
    /// and the call is answered `err` of kind `bad_request` with the reason `payload_too_large`,
    /// the message naming the item's size, as a client answers a frame over its link's
    /// `max_frame`, since a retry sends the same item again. A stream carrying such items needs a larger bound, on a link
    /// whose `max_frame` lets them through. A request or event carried in one frame, `req` or
    /// `evt`, is never queued, and neither bound applies to it. Both apply on every link alike: a
    /// link declaring `native_backpressure` paces whole calls under `max_inflight`, never one
    /// call's items. `u64::MAX` removes the bound, and `0`, which would end every streamed request
    /// at its first item, is refused in `prepare`.
    pub fn max_queued_bytes(mut self, bytes: u64) -> Self {
        self.max_queued_bytes = bytes;
        self
    }

    /// How long the error handlers may take with the `Timeout` a passed `deadline-ms` offers them
    /// before the `err` of kind `timeout` is sent instead: one second at `Bound::Default`, timed
    /// by the app's `Timer`; `Bound::Unbounded` waits for them. `Bound::After(Duration::ZERO)` is
    /// refused in `prepare`.
    pub fn timeout_grace(mut self, grace: Bound) -> Self {
        self.timeout_grace = grace;
        self
    }
}

impl<L: Link> ulo::Server for Server<L> {
    type Transport = Rpc;

    async fn prepare(&mut self, mounted: Mounted<'_, Rpc>) -> Result<(), BoxError> {
        let mut failures = Failures::new();
        if let Err(error) = self.link.prepare(mounted.app()).await {
            failures.push_link_error(L::NAME, error);
        }
        self.link.max_inflight(self.max_inflight);
        failures.extend(zero_count("max_inflight", self.max_inflight, "shed every call"));
        failures.extend(zero_count("max_queued_items", self.max_queued_items, "end every streamed request at its first item"));
        if self.max_queued_bytes == 0 {
            failures.push(Failure::plain(
                "`.max_queued_bytes(0)` would end every streamed request at its first item; write `u64::MAX` to remove the limit",
            ));
        }
        failures.extend(zero_bound(
            "timeout_grace",
            self.timeout_grace,
            "send the `timeout` before any error handler could answer a passed deadline",
        ));
        let capabilities = self.link.capabilities();
        let mut routes: HashMap<String, Route> = HashMap::new();
        for handler in mounted.handlers() {
            let who = Who::of(handler);
            let Some(rpc) = handler.handler::<RpcHandler>() else {
                failures.push(Failure::naming(vec![who.controller], move |names| {
                    format!("{} is mounted for RPC with a handler value that is not a `ulo_rpc::RpcHandler`", who.text(names))
                }));
                continue;
            };
            let pattern: Arc<str> = match handler.info().route() {
                Some(pattern) => Arc::from(pattern),
                None => {
                    failures.push(Failure::naming(vec![who.controller], move |names| {
                        format!("{} is mounted for RPC with no pattern; `HandlerSpec::route` sets it", who.text(names))
                    }));
                    continue;
                }
            };
            if let Err(reason) = check_pattern(&pattern) {
                let pattern = Arc::clone(&pattern);
                let who = who.clone();
                failures.push(Failure::naming(vec![who.controller], move |names| {
                    format!("{} has the pattern `{pattern}`, and {reason}", who.text(names))
                }));
                continue;
            }
            let shape = handler.info().shape();
            if rpc.instances == Instances::Every && rpc.kind == Kind::Message {
                let pattern = Arc::clone(&pattern);
                let who = who.clone();
                failures.push(Failure::naming(vec![who.controller], move |names| {
                    format!(
                        "{} (pattern `{pattern}`) is a request handler declared `every_instance`; a request reaches one instance, and only an event reaches every instance",
                        who.text(names)
                    )
                }));
            }
            if rpc.instances == Instances::Every
                && rpc.kind == Kind::Event
                && let Some(reason) = capabilities.why_not_every_instance()
            {
                let pattern = Arc::clone(&pattern);
                let who = who.clone();
                failures.push(Failure::naming(vec![who.controller], move |names| {
                    format!(
                        "{} (pattern `{pattern}`) is an event declared `every_instance`, which the {} link cannot deliver: {reason}",
                        who.text(names),
                        L::NAME
                    )
                }));
            }
            if rpc.kind == Kind::Event && shape != Shape::Unary {
                let pattern = Arc::clone(&pattern);
                let who = who.clone();
                failures.push(Failure::naming(vec![who.controller], move |names| {
                    format!(
                        "{} (pattern `{pattern}`) is an `#[event]` handler with a {} shape; an event is one payload answered by nothing",
                        who.text(names),
                        shape_name(shape)
                    )
                }));
            }
            if !capabilities.shapes.contains(&shape) {
                let pattern = Arc::clone(&pattern);
                let who = who.clone();
                failures.push(Failure::naming(vec![who.controller], move |names| {
                    format!(
                        "{} (pattern `{pattern}`) is a {} handler, which the {} link does not carry",
                        who.text(names),
                        shape_name(shape),
                        L::NAME
                    )
                }));
            }
            if rpc.payload == PayloadKind::Binary && !capabilities.binary {
                let pattern = Arc::clone(&pattern);
                let who = who.clone();
                failures.push(Failure::naming(vec![who.controller], move |names| {
                    format!(
                        "{} (pattern `{pattern}`) takes a binary payload, which the {} link's JSON codec cannot carry; \
                         set `.codec(Codec::Cbor)` on the link",
                        who.text(names),
                        L::NAME
                    )
                }));
            }
            if rpc.reply == PayloadKind::Binary && rpc.kind == Kind::Message && !capabilities.binary {
                let pattern = Arc::clone(&pattern);
                let who = who.clone();
                failures.push(Failure::naming(vec![who.controller], move |names| {
                    format!(
                        "{} (pattern `{pattern}`) answers with a binary payload, which the {} link's JSON codec cannot carry; \
                         set `.codec(Codec::Cbor)` on the link",
                        who.text(names),
                        L::NAME
                    )
                }));
            }
            match routes.entry(pattern.to_string()) {
                Entry::Occupied(taken) => {
                    let other = Who::of(&taken.get().handler);
                    failures.push(Failure::naming(vec![other.controller, who.controller], move |names| {
                        format!("{} and {} both handle pattern `{pattern}`", other.text(names), who.text(names))
                    }));
                }
                Entry::Vacant(slot) => {
                    slot.insert(Route { handler: handler.clone(), call: Arc::clone(&rpc.call), kind: rpc.kind, shape, instances: rpc.instances });
                }
            }
        }
        if let Err(error) = self.link.subscribable(&subscriptions(&routes)) {
            failures.push_link_error(L::NAME, error);
        }
        failures.into_result()?;
        let requests = routes.values().filter(|route| route.kind == Kind::Message).count();
        let events = routes.values().filter(|route| route.kind == Kind::Event && route.instances == Instances::One).count();
        if let Some(reason) = capabilities.why_not_single_delivery()
            && requests + events > 0
        {
            tracing::warn!(
                link = L::NAME,
                request_patterns = requests,
                event_patterns = events,
                reason,
                "the {} link delivers each request, and each event not declared `every_instance`, to every server instance \
                 listening on its pattern, each running the handler; run one server instance",
                L::NAME
            );
        }
        let limit = self.max_inflight.max_inflight();
        let shed = ShedLog::new(<Rpc as Transport>::KEY, Arc::clone(mounted.timer()));
        self.shed = Some(shed.clone());
        self.shared = Some(Arc::new(Shared {
            app: mounted.app().clone(),
            timer: Arc::clone(mounted.timer()),
            runtime: Arc::clone(mounted.runtime()),
            routes,
            codec: Codec::of(&capabilities),
            capabilities,
            link: L::NAME,
            admission: Admission::new(limit)
                .retry_after(self.shed_retry_after)
                .logged(shed),
            grace: grace_of(self.timeout_grace),
            queued: queue::Limits::of(self.max_queued_items, self.max_queued_bytes),
            calls: Mutex::new(HashMap::new()),
            serial: AtomicU64::new(0),
            unhandled_events: AtomicU64::new(0),
            settling: Watch::new(Settling::default()),
            turns: Turns::default(),
            lost: AtomicBool::new(false),
        }));
        Ok(())
    }

    async fn bind(&mut self, _mounted: Mounted<'_, Rpc>) -> Result<(), BoxError> {
        let Some(shared) = &self.shared else {
            return Err("the RPC server was bound before `prepare` built its routes".into());
        };
        let inbound = self.link.listen(&subscriptions(&shared.routes)).await?;
        *self.inbound.lock().unwrap_or_else(PoisonError::into_inner) = Some(inbound);
        if let Some(shed) = &self.shed {
            shed.set_server(server_name(L::NAME, &self.link.bound(), self.link.endpoint()));
        }
        Ok(())
    }

    async fn serve(&self) -> Result<(), BoxError> {
        let Some(shared) = self.shared.clone() else {
            return Ok(());
        };
        // A second `serve`, or one after `close`, finds nothing to take and returns at once.
        let Some(mut inbound) = self.inbound.lock().unwrap_or_else(PoisonError::into_inner).take() else {
            return Ok(());
        };
        let _reading = Reader::start(&shared);
        let runtime: Arc<dyn Spawn> = shared.runtime.clone();
        let mut tasks = TaskSet::new(runtime);
        loop {
            match reading(&self.closing, &mut inbound, &mut tasks).await {
                Reading::Closed => {
                    let unread = unread(&mut inbound);
                    abandon(&shared, &mut tasks, unread).await;
                    return Ok(());
                }
                Reading::Delivered(Some(delivery)) => dispatch::accept(&shared, delivery, &mut tasks),
                Reading::Delivered(None) => break,
                Reading::Reaped => {}
            }
        }
        shared.settling.modify(|settling| settling.ended = true);
        // The link's own end before the drain is a link failure, which starts the shutdown; after
        // it, the calls in flight finish under the core's drain.
        if !shared.app.is_draining() {
            answer_in_flight(&shared, &self.closing, &mut tasks).await;
            return Err(format!("the {} link stopped delivering before the drain", L::NAME).into());
        }
        loop {
            match finishing(&self.closing, &mut tasks).await {
                Finishing::Closed => {
                    abandon(&shared, &mut tasks, 0).await;
                    return Ok(());
                }
                Finishing::Finished(None) => return Ok(()),
                Finishing::Finished(Some(_)) => {}
            }
        }
    }

    async fn drain(&self, token: DrainToken) {
        // No connection here has a terminal execution of its own to open: a call's execution is
        // its own, and the core's drain waits for it.
        let _ = token;
        self.link.drain().await;
        // What reaches the server during the drain opens no execution, so the core's wait for
        // live executions does not cover it. The link ends its inbound stream once nothing more
        // will arrive; the core drops this future at the drain's deadline.
        if let Some(shared) = &self.shared {
            shared.settling.wait_for(Settling::settled).await;
        }
    }

    /// Each call still running is polled once first, on this future's first poll: a call the
    /// drain's end cancelled queues its `unavailable` on its reply path then, which the link writes
    /// even when a spent cap leaves `close` that one poll.
    async fn close(&self) -> Result<(), BoxError> {
        if let Some(shared) = &self.shared {
            shared.turns.give();
        }
        self.closing.modify(|closing| *closing = true);
        self.inbound.lock().unwrap_or_else(PoisonError::into_inner).take();
        self.link.close().await
    }

    /// What the link reports, so a TCP or UDP server on port 0 shows its port.
    fn bound(&self) -> Vec<BoundAddr> {
        self.link.bound()
    }
}

/// What an RPC server's shed lines name in `server`: the link's name, then the addresses it bound,
/// or for a link binding none the endpoint it answers, which the link has redacted.
fn server_name(link: &str, bound: &[BoundAddr], endpoint: Option<String>) -> String {
    let at = if bound.is_empty() {
        endpoint
    } else {
        Some(bound.iter().map(|bound| bound.addr.to_string()).collect::<Vec<_>>().join(", "))
    };
    match at {
        Some(at) if !at.is_empty() => format!("{link} {at}"),
        _ => link.to_owned(),
    }
}

/// `timeout_grace` as a duration, one second at `Bound::Default`; `None` for `Bound::Unbounded`.
fn grace_of(bound: Bound) -> Option<Duration> {
    match bound {
        Bound::Default => Some(DEFAULT_TIMEOUT_GRACE),
        Bound::After(grace) => Some(grace),
        Bound::Unbounded => None,
    }
}

/// Resolves once `close` raised the signal.
async fn closed(closing: &Watch<bool>) {
    closing.wait_for(|closed| *closed).await;
}

/// What one turn of `serve`'s reading loop found.
enum Reading {
    Closed,
    Delivered(Option<Delivery>),
    Reaped,
}

/// One turn of `serve`'s loop while the inbound stream is read, polled in this order: `close`'s
/// signal, the next delivery, and the end of a task while any is running, which only reaps it.
/// The losers are dropped when the turn returns, which loses nothing: the stream's `next` and
/// `join_next` take nothing out until they answer.
async fn reading(closing: &Watch<bool>, inbound: &mut Inbound, tasks: &mut TaskSet) -> Reading {
    let running = !tasks.is_empty();
    let reaping = async {
        if running {
            tasks.join_next().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    match select(pin!(closed(closing)), select(inbound.next(), pin!(reaping))).await {
        Either::Left(_) => Reading::Closed,
        Either::Right((Either::Left((delivery, _)), _)) => Reading::Delivered(delivery),
        Either::Right((Either::Right(_), _)) => Reading::Reaped,
    }
}

/// What one turn of `serve`'s loop found once the inbound stream has ended.
enum Finishing {
    Closed,
    Finished(Option<ulo::TaskEnd>),
}

/// One turn once the inbound stream has ended: `close`'s signal first, then the next task's end.
async fn finishing(closing: &Watch<bool>, tasks: &mut TaskSet) -> Finishing {
    match select(pin!(closed(closing)), pin!(tasks.join_next())).await {
        Either::Left(_) => Finishing::Closed,
        Either::Right((finished, _)) => Finishing::Finished(finished),
    }
}

/// Marks the inbound stream read while `serve` runs, and not read once it returns or is dropped,
/// so a drain does not wait for a stream nothing reads.
struct Reader(Arc<Shared>);

impl Reader {
    fn start(shared: &Arc<Shared>) -> Reader {
        shared.settling.modify(|settling| settling.reading = true);
        Reader(Arc::clone(shared))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.settling.modify(|settling| settling.reading = false);
    }
}

/// How many deliveries `inbound` has ready, taken and dropped unread. A dropped delivery's `Ack`
/// settles nothing, so a broker holding unacknowledged messages redelivers it.
fn unread(inbound: &mut Inbound) -> usize {
    let mut unread = 0;
    while let Some(Some(_)) = inbound.next().now_or_never() {
        unread += 1;
    }
    unread
}

/// `close`'s end of `serve`: aborts every task still running, after logging the refusals not yet
/// sent and the `unread` deliveries, whose callers this server leaves unanswered. A call still
/// running was cancelled at the drain's end and is counted in the shutdown's report.
async fn abandon(shared: &Shared, tasks: &mut TaskSet, unread: usize) {
    let refusals = shared.settling.read(|settling| settling.refusals);
    if refusals > 0 || unread > 0 {
        tracing::warn!(
            link = shared.link,
            refusals_unsent = refusals,
            deliveries_unread = unread,
            "the RPC server closed before answering every call that reached it; the drain's deadline passed first"
        );
    }
    tasks.abort_all();
    tasks.join_all().await;
}

/// `serve`'s end when the link's inbound stream ends before the drain: every call in flight is
/// cancelled and answers `err` of kind `unavailable` with the shutdown phrase from its own task,
/// a call to a pattern no handler takes writing its own `pattern_unhandled`, and this waits until
/// each has written its answer and every refusal is sent, bounded by the app's drain window and by
/// `close`. An event's handler is not waited for; the tasks still running when `serve` returns are
/// aborted with its task set.
async fn answer_in_flight(shared: &Shared, closing: &Watch<bool>, tasks: &mut TaskSet) {
    shared.cancel_in_flight();
    let answered = async {
        while !shared.answered() {
            if tasks.join_next().await.is_none() {
                break;
            }
        }
    };
    let window = shared.timer.sleep(shared.app.drain_timeout());
    if let Either::Right(_) = select(pin!(answered), select(window, pin!(closed(closing)))).await {
        tracing::warn!(
            link = shared.link,
            "the RPC server's link stopped delivering, and calls in flight had not written their `unavailable` by the end of the drain window; their callers get no answer"
        );
    }
}

/// Each routed pattern with the instances its handler declares, in order: what `Link::subscribable`
/// checks and `Link::listen` receives.
fn subscriptions(routes: &HashMap<String, Route>) -> Vec<Subscription> {
    let mut subscriptions: Vec<Subscription> = routes.iter().map(|(pattern, route)| Subscription::new(pattern.as_str(), route.instances)).collect();
    subscriptions.sort();
    subscriptions
}

/// A handler as a `prepare` failure names it, `` `Invoices::create` in BillingModule ``: two
/// registrations of one controller type, in two modules, can mount different handlers.
#[derive(Clone)]
struct Who {
    controller: TypeName,
    module: ModuleName,
    name: &'static str,
}

impl Who {
    fn of(handler: &MountedHandler<Rpc>) -> Who {
        Who {
            controller: handler.controller().key().type_name(),
            module: handler.info().module_name().clone(),
            name: handler.name(),
        }
    }

    fn text(&self, names: &Names<'_>) -> String {
        format!("`{}::{}` in {}", names.of(self.controller), self.name, self.module)
    }
}

/// What `#[message]` and `#[event]` check of a pattern at compile time, checked here for one a
/// controller wrote by hand: a subject, channel, queue or topic name is non-empty and holds no
/// whitespace or control character, which no broker accepts in one.
fn check_pattern(pattern: &str) -> Result<(), &'static str> {
    if pattern.is_empty() {
        return Err("a pattern is not empty");
    }
    if pattern.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("a pattern holds no whitespace or control character");
    }
    Ok(())
}

pub(crate) fn shape_name(shape: Shape) -> &'static str {
    match shape {
        Shape::Unary => "unary",
        Shape::ServerStreaming => "server-streaming",
        Shape::ClientStreaming => "client-streaming",
        Shape::Bidi => "bidirectional-streaming",
        _ => "streaming",
    }
}

#[cfg(test)]
mod tests {
    use ulo::BoundAddr;

    use super::server_name;

    #[test]
    fn a_link_binding_addresses_is_named_by_them() {
        let bound = [BoundAddr::new("rpc", "127.0.0.1:7000".parse().expect("an address")), BoundAddr::new("rpc", "[::1]:7000".parse().expect("an address"))];
        assert_eq!(server_name("tcp", &bound, Some("tcp://ignored:1".to_owned())), "tcp 127.0.0.1:7000, [::1]:7000");
    }

    /// The link redacts its endpoint; the server writes it as answered, a comma inside included.
    #[test]
    fn a_link_binding_none_is_named_by_its_endpoint_as_answered() {
        assert_eq!(server_name("rabbitmq", &[], Some("amqp://h/v,x".to_owned())), "rabbitmq amqp://h/v,x");
    }

    #[test]
    fn a_link_with_neither_is_named_alone() {
        assert_eq!(server_name("scripted", &[], None), "scripted");
        assert_eq!(server_name("scripted", &[], Some(String::new())), "scripted");
    }
}
