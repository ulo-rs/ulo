use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::future::{Either, select};
use futures_util::stream::FuturesUnordered;
use lapin::message::Delivery as AmqpDelivery;
use lapin::options::{
    BasicAckOptions, BasicCancelOptions, BasicConsumeOptions, BasicPublishOptions, BasicQosOptions, BasicRejectOptions,
    ConfirmSelectOptions, ExchangeDeclareOptions, QueueBindOptions, QueueDeclareOptions,
};
use lapin::types::{AMQPValue, FieldTable, ShortString};
use lapin::uri::AMQPUri;
use lapin::protocol::{AMQPErrorKind, AMQPSoftError};
use lapin::{BasicProperties, Channel, Connection, ConnectionProperties, Consumer, ExchangeKind, PublisherConfirm};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use ulo::{AppHandle, BoxError, BoxFuture, Cut, Permanent, Redacted, Refused, Runtime, RuntimeShutDown, TaskEnd, Timer, ValueHandle};
use ulo_runtime_tokio::Tokio;
#[cfg(feature = "conformance-probe")]
use ulo_rpc::link::ClientProbe;
use ulo_rpc::link::{HoldUntil, Inbound, TaskPanics};
use ulo_transport::sync::ordered;
use ulo_transport::{CUT_GRACE, Count, Details, ErrorKind, SHUTDOWN_MESSAGE};
use ulo_rpc::{
    Ack, CallHeaders, Capabilities, Codec, ConnectTimedOut, Data, Delivery, DeliveryMode, ErrorBody, Frame, Instances, Link, NameTooLong,
    NoDestination, NoTimer, Ordering as Order, Outbound, Pattern, ReplyPath, ReplyTo, Subscription,
};

/// The header naming a message's frame kind where the message alone does not tell it: `open` on
/// a pattern's queue, `in`, `in_end` and `cancel` on the control exchange, `opened` on the reply
/// queue. A message on a pattern's queue without it is a `req` when it carries `reply_to` and an
/// `evt` when it does not.
const KIND: &str = "ulo-t";
const OPEN: &str = "open";
const OPENED: &str = "opened";
const IN: &str = "in";
const IN_END: &str = "in_end";
const CANCEL: &str = "cancel";

/// The fanout exchange every server instance binds its own queue to, so each sees every control
/// message and acts on the ones whose `correlation_id` names a call it holds. A streamed request's
/// items and every `cancel` travel here: a pattern's queue hands each message to one consumer,
/// and these have to reach the instance that took the call.
const CONTROL: &str = "ulo.rpc.control";

/// The prefix of each pattern's fanout exchange, which a client publishes the pattern's events to:
/// `ulo.rpc.event.<pattern>`. The pattern's own queue is bound to it, which every instance
/// reaching one instance consumes, and so is a queue of each instance's own for an event declared
/// `every_instance`, so each such instance receives every event. A request travels the default
/// exchange to the pattern's queue, and never this one.
const EVENTS: &str = "ulo.rpc.event.";

/// The fanout exchange of `pattern`'s events.
fn event_exchange(pattern: &str) -> String {
    format!("{EVENTS}{pattern}")
}

/// The queue of an instance's own for `pattern`, an event declared `every_instance`: its event
/// exchange's name and a `.<uuid>` suffix of 33 bytes.
fn own_queue(pattern: &str) -> String {
    format!("{}.{}", event_exchange(pattern), uuid::Uuid::new_v4().simple())
}

/// AMQP 0-9-1 carries an exchange's name, a queue's, a routing key and a header's name as a
/// `shortstr`, whose length is one octet, so none is longer than 255 bytes. lapin's `ShortString`
/// panics on a longer one where it converts with `From`, so every name built from a pattern goes
/// through `try_new`, and a client checks a call's header names before it converts them.
const MAX_NAME: usize = lapin::types::MAX_SHORT_STRING_LENGTH;

/// The longest pattern the link serves: its event exchange is `ulo.rpc.event.<pattern>`.
const MAX_PATTERN: usize = MAX_NAME - EVENTS.len();

/// The longest pattern of an event declared `every_instance`: its queue is
/// `ulo.rpc.event.<pattern>.<uuid>`.
const MAX_EVERY_INSTANCE_PATTERN: usize = MAX_PATTERN - ".".len() - uuid::fmt::Simple::LENGTH;

/// The refusal of a client frame carrying `name`, the `what` the link carries in at most `limit`
/// bytes, which nothing is published for.
fn too_long(what: &'static str, name: &str, limit: usize) -> BoxError {
    Box::new(NameTooLong::new(what, name, limit as u64))
}

/// A request's or a stream's routing key, its pattern, as a `shortstr`, or the frame's refusal
/// naming the pattern as `what`: `"request pattern"` for a `req`, `"stream pattern"` for an `open`.
fn routing_key(what: &'static str, pattern: &Pattern) -> Result<ShortString, BoxError> {
    ShortString::try_new(pattern.as_str().to_owned()).map_err(|_| too_long(what, pattern.as_str(), MAX_NAME))
}

/// An event's exchange `ulo.rpc.event.<pattern>` and its routing key, the pattern, or the frame's
/// refusal naming the pattern and the longest the exchange's name holds.
fn event_names(pattern: &Pattern) -> Result<(ShortString, ShortString), BoxError> {
    let refused = |_| too_long("event pattern", pattern.as_str(), MAX_PATTERN);
    let exchange = ShortString::try_new(event_exchange(pattern.as_str())).map_err(refused)?;
    // The pattern is shorter than its exchange's name, so it fits once the name does.
    let key = ShortString::try_new(pattern.as_str().to_owned()).map_err(refused)?;
    Ok((exchange, key))
}

/// The refusal of a client frame carrying a header name over AMQP's limit.
fn header_names(headers: &CallHeaders) -> Result<(), BoxError> {
    match headers.iter().map(|(name, _)| name).find(|name| name.len() > MAX_NAME) {
        None => Ok(()),
        Some(name) => Err(too_long("header name", name, MAX_NAME)),
    }
}

/// The exchange and the queue `listen` declares for one pattern, the queue bound to the exchange.
struct Declared {
    exchange: ShortString,
    queue: ShortString,
    /// The queue is this instance's own, exclusive and auto-deleted.
    own: bool,
}

/// The names each subscription is served through. A pattern whose exchange or queue name is over
/// AMQP's 255 bytes is refused, every such pattern named with its length, as a `Permanent`
/// failure: the declaration would fail whatever the broker. `Link::subscribable` answers the
/// refusal in `Server::prepare`, and `listen` builds the names again before it connects, each
/// instance's own queue under a fresh uuid.
fn declared(subscriptions: &[Subscription]) -> Result<Vec<Declared>, BoxError> {
    let mut declared = Vec::with_capacity(subscriptions.len());
    let mut refused = Vec::new();
    for Subscription { pattern, instances, .. } in subscriptions {
        let pattern = pattern.as_str();
        let exchange = event_exchange(pattern);
        let exchange_bytes = exchange.len();
        // The shared queue, named after the pattern, is shorter than its exchange's name, so the
        // exchange alone decides whether a pattern reaching one instance fits.
        let (Ok(exchange), Ok(shared)) = (ShortString::try_new(exchange), ShortString::try_new(pattern)) else {
            refused.push(format!(
                "pattern `{pattern}` is {} bytes, and its event exchange `{EVENTS}<pattern>` would be {exchange_bytes} bytes, \
                 past AMQP's {MAX_NAME}-byte limit on a name; the RabbitMQ link serves a pattern of at most {MAX_PATTERN} bytes",
                pattern.len(),
            ));
            continue;
        };
        if *instances != Instances::Every {
            declared.push(Declared { exchange, queue: shared, own: false });
            continue;
        }
        let queue = own_queue(pattern);
        let queue_bytes = queue.len();
        match ShortString::try_new(queue) {
            Ok(queue) => declared.push(Declared { exchange, queue, own: true }),
            Err(_) => refused.push(format!(
                "pattern `{pattern}` is {} bytes and its event is declared `every_instance`, whose queue \
                 `{EVENTS}<pattern>.<uuid>` would be {queue_bytes} bytes, past AMQP's {MAX_NAME}-byte limit on a name; the \
                 RabbitMQ link serves an event declared `every_instance` on a pattern of at most {MAX_EVERY_INSTANCE_PATTERN} bytes",
                pattern.len(),
            )),
        }
    }
    if refused.is_empty() { Ok(declared) } else { Err(Permanent::new(refused.join("; ")).into()) }
}

/// RabbitMQ's direct reply-to pseudo-queue: the client consumes it, without acknowledgments, on
/// the channel it publishes requests on.
const REPLY_TO: &str = "amq.rabbitmq.reply-to";

/// The channel's prefetch when the server's `max_inflight` is `Count::Unlimited`.
const UNLIMITED_PREFETCH: u16 = 64;

/// How long a server's `listen` and a client's connect wait for the broker, unless
/// [`RabbitMq::connect_within`] says otherwise.
const CONNECT_WITHIN: Duration = Duration::from_secs(30);

/// Frames queued for one side's writer ahead of the next send's wait: each send is queued at its call and waits until it is
/// among this many the writer has not taken.
const WRITE_QUEUE: usize = 64;


/// The RabbitMQ link.
///
/// Each side publishes through one writer task, fed in order by every send on it, so the frames a
/// side sends go out on its channel in the order they were sent: a request's `in` items before its
/// `in_end`, and a `cancel` after the request it names. A request's lane and the control exchange
/// are separate queues, so the broker can still deliver a `cancel` ahead of its request.
///
/// The link's connections and tasks live on the tokio runtime it holds, the one
/// [`with_handle`](Self::with_handle) names or the one current where it was built, or else the one
/// current at its first use, which it keeps, so its futures and streams may be polled on any
/// executor or on a plain thread. A link that finds no runtime either way refuses in `usable`, so a
/// client is refused where it takes the link and a server's `listen()` fails, and in `connect`.
///
/// A server's `listen` needs the app's `Timer`, which `prepare` reads, and refuses with
/// [`NoTimer`] on an app that has none.
///
/// A link dropped without `close`, as a server's is when its app drops before the close step,
/// aborts the tasks holding its channels, so its connections close, and a client connect still
/// running.
///
/// A panic in one of the link's tasks, a request lane, the control lane, a writer or the reply
/// router, ends a server as a transport failure, the app's shutdown outcome naming the link and
/// the task and holding the panic redacted with the app's secrets; on a client it fails the calls
/// waiting on the connection `Unavailable` holding the panic, and the next call connects again
/// ([`TaskPanics`]).
pub struct RabbitMq {
    pub(crate) url: String,
    pub(crate) codec: Codec,
    pub(crate) prefetch: u16,
    pub(crate) runtime: OnceLock<Tokio>,
    pub(crate) connect_within: Duration,
    /// The app's clock, kept by `prepare` for `listen`.
    pub(crate) timer: Option<Arc<dyn Timer>>,
    /// The app's runtime, read by `prepare`, which redacts a server task's panic with the app's
    /// secrets when it is logged.
    pub(crate) app_runtime: Option<Arc<dyn Runtime>>,
    pub(crate) state: Mutex<State>,
    #[cfg(feature = "conformance-probe")]
    pub(crate) probe: Arc<ClientProbe>,
    /// The task [`RabbitMq::panic_in`] names, and what it panics with.
    #[cfg(feature = "conformance-probe")]
    pub(crate) planted: Option<ulo_rpc::link::PlantedPanic>,
    /// The link's watched tasks whose futures live, read through [`RabbitMq::live_tasks`].
    #[cfg(feature = "conformance-probe")]
    pub(crate) live_tasks: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Default)]
pub(crate) struct State {
    /// The server side and its consumers' tasks.
    server: Option<(Arc<ServerSide>, Vec<AbortHandle>)>,
    /// Each client side's connection, closed on the runtime it was opened on, and the tasks of
    /// its writer and its reply router: one per `connect` that built a side, since a caller of
    /// `Link::connect` other than `RpcClient` may hold two at once. A side whose connection is no
    /// longer open is let go, its tasks aborted, when the next is recorded.
    clients: Vec<ClientConnection>,
    /// The client's connect, running or answered and not yet taken.
    connecting: Option<Connecting>,
    /// How many times `close` has run, read by a `connect` when it takes a connection and again
    /// when it records it, so a `close` between the two is seen.
    closes: u64,
}

type ClientConnection = (Arc<Connection>, Tokio, [AbortHandle; 2]);

/// A link dropped without `close` aborts the tasks holding its channels: an `AbortHandle` dropped
/// leaves its task running, and a channel keeps its connection open until the process ends.
/// `close` closes the connections instead, and the tasks end with them. A client connect still
/// running is aborted too, which leaves lapin's thread for it.
impl Drop for State {
    fn drop(&mut self) {
        if let Some((_, tasks)) = &self.server {
            tasks.iter().for_each(AbortHandle::abort);
        }
        for (_, _, tasks) in &self.clients {
            tasks.iter().for_each(AbortHandle::abort);
        }
        if let Some(connecting) = &self.connecting {
            connecting.task.abort();
        }
    }
}

/// What a client's connect opens: the connection, its channel and the direct reply-to consumer.
type Opened = (Connection, Channel, Consumer);

/// A client connect the link owns rather than the call that asked for it, run as a task on the
/// link's runtime under `connect_within`. Every `connect` arriving while it runs waits on it, so a
/// call whose own timeout ends its wait leaves the connect running for the next call, and against
/// a silent broker the link opens one connection per bound rather than one per call, each leaving
/// a lapin thread behind.
struct Connecting {
    /// `true` once `outcome` is written. The task holds the sender, so a task that ends unwritten,
    /// dropped by its runtime's shutdown, closes it.
    done: watch::Receiver<bool>,
    /// Taken by the `connect` that builds the client side on it, so each connection is handed out
    /// once; a failure stays for every `connect` that waited on it.
    outcome: Arc<Mutex<Option<Outcome>>>,
    task: AbortHandle,
}

enum Outcome {
    Opened(Box<Opened>),
    Failed(Failure),
}

/// Why a client connect ended without a connection, answered to every `connect` waiting on it.
#[derive(Clone)]
enum Failure {
    TimedOut,
    Refused(Refused),
    Lapin(lapin::Error),
    /// The connect panicked: its message, redacted as a task's panic is.
    Panicked(Arc<Redacted>),
    /// `close` ran while the connect was running or before its connection was taken.
    Closed,
}

/// The error every `connect` waiting on a connect that panicked answers. The panic is its
/// `source()`, so `ulo::is_panic` finds it, on the call's error too.
#[derive(Debug)]
pub(crate) struct ConnectPanicked(Arc<Redacted>);

impl std::fmt::Display for ConnectPanicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the RabbitMQ link's connect panicked: {}", self.0)
    }
}

impl std::error::Error for ConnectPanicked {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// A task's value, the task aborted when this drops.
struct Aborting<T>(ValueHandle<T>);

impl<T> Future for Aborting<T> {
    type Output = Result<T, TaskEnd>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for Aborting<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Connecting {
    /// `opening` runs as a task of its own on `runtime`, so a panic in it ends that task alone and
    /// is answered as `TaskEnd::Panicked`, its message redacted; the task holding the outcome
    /// awaits it under `within` and aborts it when it ends first.
    fn start<F>(runtime: &Tokio, opening: F, within: Duration, clock: Arc<dyn Runtime>) -> Connecting
    where
        F: Future<Output = lapin::Result<Opened>> + Send + 'static,
    {
        let (answered, done) = watch::channel(false);
        let outcome = Arc::new(Mutex::new(None));
        let written = Arc::clone(&outcome);
        let opening = Aborting(ulo::spawn_with(runtime, opening));
        let task = runtime.handle().spawn(async move {
            let answer = match ulo::timeout(&*clock, within, opening).await {
                Ok(Ok(Ok(opened))) => Outcome::Opened(Box::new(opened)),
                Ok(Ok(Err(error))) => Outcome::Failed(Failure::Lapin(error)),
                Ok(Err(TaskEnd::Panicked(message))) => Outcome::Failed(Failure::Panicked(message)),
                // The runtime dropped the connect unfinished, having shut down.
                Ok(Err(_)) => Outcome::Failed(Failure::Refused(Refused::new())),
                Err(Cut::Expired) => Outcome::Failed(Failure::TimedOut),
                Err(Cut::Refused(refused)) => Outcome::Failed(Failure::Refused(refused)),
            };
            // A `close` that ran first wrote its own answer, which stands, and a connection opened
            // after it is dropped here, which closes it.
            lock(&written).get_or_insert(answer);
            answered.send_replace(true);
        });
        Connecting { done, outcome, task: task.abort_handle() }
    }

    /// Whether a `connect` arriving now waits on this one: it is still running, or its connection
    /// has not been taken. A failed connect, or one whose task ended unanswered, is replaced.
    fn joinable(&self) -> bool {
        match &*lock(&self.outcome) {
            Some(Outcome::Opened(_)) => true,
            Some(Outcome::Failed(_)) => false,
            None => !*self.done.borrow() && self.done.has_changed().is_ok(),
        }
    }
}

/// The client's connection, without lapin's auto-recovery: a direct reply-to address lives as long
/// as its channel, so the replies a recovered connection's new channel would wait for are gone. A
/// lost connection ends the reply lane instead, and `RpcClient` connects again for the next call.
async fn open_client(uri: AMQPUri) -> lapin::Result<Opened> {
    let connection = connect_unrecovered(uri).await?;
    let channel = connection.create_channel().await?;
    // Confirm mode is what makes a `mandatory` publish's `basic.return` reach the publisher: lapin
    // resolves the publish's confirmation with the returned message.
    channel.confirm_select(ConfirmSelectOptions::default()).await?;
    channel.exchange_declare(CONTROL.into(), ExchangeKind::Fanout, ExchangeDeclareOptions::default(), FieldTable::default()).await?;
    let replies = channel
        .basic_consume(REPLY_TO.into(), "".into(), BasicConsumeOptions { no_ack: true, ..Default::default() }, FieldTable::default())
        .await?;
    Ok((connection, channel, replies))
}

/// A connection without auto-recovery, which fails with its TCP connect's error once that connect
/// fails.
///
/// lapin makes the TCP connect on its `lapin-io-loop` thread while the caller marks the
/// connection `Connecting` and then queues the protocol header with the reply it waits for. A
/// failure that thread records between those two steps rejects no reply, and lapin's connect
/// waits forever (lapin 4.12 and 4.13), which `connect_within` would end as a timeout against a
/// broker that refused. Without auto-recovery lapin makes the TCP connect once, so its failure is
/// the connection's. `tests/refused_mid_start.rs` builds that interleaving.
async fn connect_unrecovered(uri: AMQPUri) -> lapin::Result<Connection> {
    let (failed, failure) = oneshot::channel::<lapin::Error>();
    let failed = Mutex::new(Some(failed));
    let runtime = lapin::runtime::default_runtime()?;
    let connecting = Connection::connector(
        uri,
        runtime,
        async move |uri, runtime| {
            let tls = lapin::tcp::OwnedTLSConfig::default();
            let connected = lapin::tcp::AMQPUriTcpExt::connect_with_config_async(&uri, tls.as_ref(), &runtime).await.map_err(|error| {
                if runtime.is_runtime_shutdown_error(&error) {
                    lapin::Error::from(lapin::ErrorKind::RuntimeShutdownError(Arc::new(error)))
                } else {
                    lapin::Error::from(error)
                }
            });
            if let Err(error) = &connected
                && let Some(failed) = lock(&failed).take()
            {
                let _ = failed.send(error.clone());
            }
            connected
        },
        ConnectionProperties::default(),
    );
    match select(pin!(connecting), failure).await {
        Either::Left((connected, _)) => connected,
        Either::Right((Ok(error), _)) => Err(error),
        // The connect thread ended without a failed TCP connect, so lapin answers.
        Either::Right((Err(_), connecting)) => connecting.await,
    }
}

impl RabbitMq {
    /// The link on `url`, `amqp://..` or `amqps://..`, parsed in `prepare` and connected lazily.
    pub fn url(url: impl Into<String>) -> Self {
        RabbitMq {
            url: url.into(),
            codec: Codec::Json,
            prefetch: UNLIMITED_PREFETCH,
            runtime: Tokio::try_current().map(OnceLock::from).unwrap_or_default(),
            connect_within: CONNECT_WITHIN,
            timer: None,
            app_runtime: None,
            state: Mutex::new(State::default()),
            #[cfg(feature = "conformance-probe")]
            probe: Arc::default(),
            #[cfg(feature = "conformance-probe")]
            planted: None,
            #[cfg(feature = "conformance-probe")]
            live_tasks: Arc::default(),
        }
    }

    /// The client side as the RPC conformance suite reads it. Built by the `conformance-probe`
    /// feature, which is for the conformance suite, not an application feature.
    #[doc(hidden)]
    #[cfg(feature = "conformance-probe")]
    pub fn probe(&self) -> &ClientProbe {
        &self.probe
    }

    /// Makes the link's task `planted` names, `request lane`, `control lane`, `writer` or `reply
    /// router`, panic once `planted` fires. For the link's own tests, under the
    /// `conformance-probe` feature.
    #[doc(hidden)]
    #[cfg(feature = "conformance-probe")]
    pub fn panic_in(mut self, planted: ulo_rpc::link::PlantedPanic) -> Self {
        self.planted = Some(planted);
        self
    }

    /// How many of the link's lanes, writers, reply routers and event loops have a future that
    /// has not yet dropped, on both sides. For the link's own tests, under the
    /// `conformance-probe` feature.
    #[doc(hidden)]
    #[cfg(feature = "conformance-probe")]
    pub fn live_tasks(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.live_tasks)
    }

    /// Where one side's tasks report a panic: redacted on `runtime` when it is logged.
    fn panics(&self, runtime: Arc<dyn Runtime>) -> TaskPanics {
        let panics = TaskPanics::new("RabbitMQ", runtime);
        #[cfg(feature = "conformance-probe")]
        panics.plant(self.planted.clone());
        #[cfg(feature = "conformance-probe")]
        panics.count_into(Arc::clone(&self.live_tasks));
        panics
    }

    /// The codec every frame is written in, JSON unless set. [`Codec::Cbor`] carries raw `Bytes`
    /// payloads, which a JSON link refuses. A server and the clients that call it use the same
    /// codec.
    pub fn codec(mut self, codec: Codec) -> Self {
        self.codec = codec;
        self
    }

    /// How long the link waits for the broker before it gives up, 30 seconds by default. On a
    /// server it bounds the whole of `listen`: the connection that checks the broker, its close,
    /// the serving connection opened after it, and the queues and consumers set up on that one, so
    /// a broker lost between the two connections fails `listen` here rather than after lapin's
    /// sixteen reconnect attempts. On a client it bounds the connect, which the link runs once for
    /// every call waiting on it: the first call that needs a connection starts it, each call waits
    /// on it under its own timeout, five seconds unset, and a call whose timeout ends first leaves
    /// the connect running for the calls after it. A wait that runs out fails with
    /// [`ConnectTimedOut`], which a server's `listen` returns as `Bind` and `RpcClient` answers
    /// `Unavailable` to every call still waiting, the next call starting a new connect; a connect
    /// that fails is replaced by the next call's the same way. A server's wait is timed on the
    /// app's `Timer`, which `prepare` reads, and a client's on the runtime the connect's first
    /// call was handed, its client's, the app's inside an app; a clock whose runtime has shut down
    /// fails `listen` as `Permanent` `RuntimeShutDown` and a call `Unavailable` with
    /// `reason: "runtime_shut_down"`. A client connect that panics fails every call waiting on
    /// it `Unavailable`, the panic's message redacted and kept as the error's source, so
    /// `ulo::is_panic` is true of the call's error. A zero bound is refused in `usable`, so in a server's
    /// `prepare` and where a client takes the link.
    ///
    /// A connect that runs out leaves lapin's `lapin-io-loop` thread and its socket behind, since
    /// lapin has no way to cancel one: against a silent broker, one
    /// per `listen` and one per bound for a client, however many calls time out meanwhile.
    pub fn connect_within(mut self, bound: Duration) -> Self {
        self.connect_within = bound;
        self
    }

    /// The tokio runtime the link's connections and tasks run on, in place of the one current where
    /// it was built or at its first use.
    pub fn with_handle(mut self, handle: Handle) -> Self {
        self.runtime = OnceLock::from(Tokio::from_handle(handle));
        self
    }

    fn runtime(&self) -> Result<Tokio, BoxError> {
        if let Some(runtime) = self.runtime.get() {
            return Ok(runtime.clone());
        }
        let current = Tokio::try_current().ok_or(NO_RUNTIME)?;
        Ok(self.runtime.get_or_init(|| current).clone())
    }

    /// The client side on a connection its connect opened: its writer and reply router spawned on
    /// the link's runtime and the connection written to the link's state, under one hold of the
    /// state's lock. `closes` is the count of `close`s the `connect` read as it took the
    /// connection: a `close` that ran since found no side to close, so the connection is closed
    /// here and the `connect` answers that the client is closed.
    fn client_side(&self, runtime: Tokio, client: &Arc<dyn Runtime>, (connection, channel, replies): Opened, closes: u64) -> Result<Outbound, BoxError> {
        let mut state = lock(&self.state);
        if state.closes != closes {
            drop(state);
            drop(runtime.handle().spawn(async move {
                let _ = connection.close(200, "close".into()).await;
            }));
            return Err(CLOSED.into());
        }
        let connection = Arc::new(connection);
        let side = Arc::new(ClientSide {
            connection: Arc::clone(&connection),
            channel,
            codec: self.codec,
            id: uuid::Uuid::new_v4().simple().to_string(),
            calls: Mutex::new(HashMap::new()),
            exchanges: Mutex::new(HashSet::new()),
            runtime: runtime.clone(),
            #[cfg(feature = "conformance-probe")]
            probe: Arc::clone(&self.probe),
        });
        let (writes, queued) = ordered::channel(WRITE_QUEUE);
        #[cfg(feature = "conformance-probe")]
        {
            let late = writes.clone();
            let counted = Arc::downgrade(&side);
            self.probe.attach(
                move |call| drop(late.send(Job::Opened(call))),
                move || counted.upgrade().map_or(0, |side| lock(&side.calls).len()),
            );
        }
        let panics = self.panics(Arc::clone(client));
        let writing = runtime.handle().spawn(panics.watch("writer", client_writer(Arc::clone(&side), queued)));
        let (frames, replies_out) = mpsc::unbounded_channel();
        let replies_out = panics.guard(receiver_stream(replies_out));
        let explaining = panics.clone();
        let routing = runtime.handle().spawn(panics.watch_feeder("reply router", route_replies(Arc::clone(&side), replies, frames, writes.clone())));
        state.clients.retain(|(connection, _, tasks)| {
            let open = connection.status().connected();
            if !open {
                tasks.iter().for_each(AbortHandle::abort);
            }
            open
        });
        state.clients.push((connection, runtime.clone(), [writing.abort_handle(), routing.abort_handle()]));
        drop(state);

        Ok(Outbound {
            // Queued at the call, so frames go out in the order their sends were called.
            send: Box::new(move |pattern: Pattern, frame: Frame, _reply_to: Option<ReplyTo>| -> BoxFuture<'static, Result<(), BoxError>> {
                let (answer, answered) = oneshot::channel();
                let room = writes.send(Job::Send { pattern, frame, answer });
                let explaining = explaining.clone();
                Box::pin(async move {
                    let sent = async {
                        room.await.map_err(|_| BoxError::from(CLOSED))?;
                        answered.await.map_err(|_| BoxError::from(CLOSED))?
                    };
                    // A writer that panicked dropped the answer: the call is told the panic.
                    match sent.await {
                        Ok(()) => Ok(()),
                        Err(error) => Err(explaining.explain(error).await),
                    }
                })
            }),
            replies: replies_out,
        })
    }

    /// The error a `connect` that waited on a failed connect answers.
    fn failed(&self, failure: Failure, uri: &AMQPUri) -> BoxError {
        match failure {
            Failure::TimedOut => ConnectTimedOut::new(self.connect_within, address(uri), "RabbitMQ").into(),
            Failure::Refused(refused) => RuntimeShutDown::new(refused).into(),
            Failure::Lapin(error) => error.into(),
            Failure::Panicked(message) => Box::new(ConnectPanicked(message)),
            Failure::Closed => CLOSED.into(),
        }
    }
}

const NO_RUNTIME: &str = "the RabbitMQ link has no tokio runtime: build it inside one, or give it one with `.with_handle(..)`";

/// Why a `cancel` can reach the server ahead of its request.
const CONTROL_LANE: &str = "the link carries a request and its `cancel` on separate lanes, and the broker may deliver the `cancel` first";

impl Link for RabbitMq {
    const NAME: &'static str = "rabbitmq";

    fn endpoint(&self) -> Option<String> {
        Some(ulo::secrets::setting_url(&self.url))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::new(DeliveryMode::Competing)
            .codec(self.codec)
            .ordering(Order::PerQueue)
            .without_durable_replies(
                "the client reads its replies through direct reply-to, `amq.rabbitmq.reply-to`, and the broker discards a reply whose \
                 requesting channel has closed",
            )
            .without_ordered_control(CONTROL_LANE)
    }

    fn usable(&self) -> Result<(), BoxError> {
        self.runtime()?.require_io()?;
        if self.connect_within.is_zero() {
            return Err("the RabbitMQ link's `connect_within` is zero, so no connection to the broker could be made within it".into());
        }
        Ok(())
    }

    async fn prepare(&mut self, app: &AppHandle) -> Result<(), BoxError> {
        self.timer = app.timer().cloned();
        self.app_runtime = app.runtime().cloned();
        // `listen` binds on the link's runtime: one that has shut down, or has no IO driver, is
        // refused here, before the configuration and before any server binds. The shutdown is
        // asked first, since a runtime that has shut down answers nothing about its driver.
        let runtime = self.runtime()?;
        runtime.run(async {}).await.map_err(Permanent::new)?;
        runtime.require_io().map_err(Permanent::new)?;
        self.usable()?;
        uri(&self.url)?;
        Ok(())
    }

    /// The unacknowledged deliveries the pattern consumers take at once, together (`basic.qos`
    /// with `global = true`, which RabbitMQ reads as one window shared by every consumer on the
    /// channel): the server's bound, 1,024 at `Count::Default`, capped at AMQP's 65 535, so the
    /// broker holds a request the server has no place for rather than delivering it to be
    /// refused. `Unlimited` gives 64, since AMQP's own unlimited, 0, would hand an instance its
    /// whole queue.
    fn max_inflight(&mut self, calls: Count) {
        self.prefetch = match calls.max_inflight() {
            Some(calls) => u16::try_from(calls).unwrap_or(u16::MAX),
            None => UNLIMITED_PREFETCH,
        };
    }

    /// A pattern over 241 bytes, or over 208 for an event declared `every_instance`, whose event
    /// exchange `ulo.rpc.event.<pattern>` or queue of the instance's own
    /// `ulo.rpc.event.<pattern>.<uuid>` AMQP cannot name: every such pattern, its length and the
    /// limit, a permanent failure.
    fn subscribable(&self, subscriptions: &[Subscription]) -> Result<(), BoxError> {
        declared(subscriptions).map(drop)
    }

    async fn listen(&self, subscriptions: &[Subscription]) -> Result<Inbound, BoxError> {
        let declared = declared(subscriptions)?;
        let runtime = self.runtime()?;
        let clock = self.timer.clone().ok_or(NoTimer::new("RabbitMQ"))?;
        let (uri, prefetch) = (uri(&self.url)?, self.prefetch);
        let timed_out = ConnectTimedOut::new(self.connect_within, address(&uri), "RabbitMQ");
        let connecting = runtime.run(async move {
            // lapin's auto-recovery retries a first connect too, sixteen times on an
            // exponential backoff, so a broker refusing it would hold `listen` past 30 s, and
            // recovery cannot be turned on once a connection is up. A first connection without
            // it reports the broker's refusal at once and is closed; the serving connection,
            // opened after it, recovers.
            let checked = connect_unrecovered(uri.clone()).await?;
            let _ = checked.close(200, "connected".into()).await;
            let connection = Connection::connect_uri(uri, ConnectionProperties::default().enable_auto_recover()).await?;
            match subscribe(&connection, declared, prefetch).await {
                Ok((channel, consumers, control)) => Ok((connection, channel, consumers, control)),
                Err(error) => {
                    let _ = connection.close(200, "bind failed".into()).await;
                    Err(error)
                }
            }
        });
        let (connection, channel, consumers, control) = match ulo::timeout(&*clock, timed_out.within(), connecting).await {
            Ok(connected) => connected.map_err(Permanent::new)??,
            Err(Cut::Expired) => return Err(timed_out.into()),
            Err(Cut::Refused(refused)) => return Err(Permanent::new(RuntimeShutDown::new(refused)).into()),
        };
        let (phase, _) = watch::channel(Phase::Serving);
        let (deliveries, inbound) = mpsc::unbounded_channel();
        // The sender lives in the side, which the link's state holds, so no task feeds the
        // stream: a panic in one is raised through the stream's next poll.
        let panics = self.panics(self.app_runtime.clone().unwrap_or_else(|| Arc::new(runtime.clone())));
        let inbound = panics.guard(receiver_stream(inbound));
        let (writes, queued) = ordered::channel(WRITE_QUEUE);
        let writer = runtime.handle().spawn(panics.watch("writer", server_writer(channel.clone(), queued))).abort_handle();
        let side = Arc::new(ServerSide {
            connection,
            channel,
            writes,
            writer,
            timer: clock,
            codec: self.codec,
            runtime: runtime.clone(),
            calls: Arc::new(Calls::new()),
            phase,
            tags: consumers.iter().map(Consumer::tag).collect(),
            deliveries: Mutex::new(Some(deliveries)),
        });
        let handle = runtime.handle();
        let mut tasks: Vec<AbortHandle> = consumers
            .into_iter()
            .map(|consumer| handle.spawn(panics.watch("request lane", request_lane(Arc::clone(&side), consumer))).abort_handle())
            .collect();
        tasks.push(handle.spawn(panics.watch("control lane", control_lane(Arc::clone(&side), control))).abort_handle());
        lock(&self.state).server = Some((side, tasks));
        Ok(inbound)
    }

    // Waits on the link's one client connect, starting it when none is running, its bound timed
    // on the clock of the `client` that started it (`Connecting`). The client side is built on the
    // connection in this poll, with no await between taking it and writing the link's state; a
    // `close` on another thread between the two is seen through the state's count of closes.
    async fn connect(&self, client: &Arc<dyn Runtime>) -> Result<Outbound, BoxError> {
        let runtime = self.runtime()?;
        let uri = uri(&self.url)?;
        loop {
            let (mut done, outcome) = {
                let mut state = lock(&self.state);
                match state.connecting.as_ref().filter(|connecting| connecting.joinable()) {
                    Some(connecting) => (connecting.done.clone(), Arc::clone(&connecting.outcome)),
                    None => {
                        let connecting = Connecting::start(&runtime, open_client(uri.clone()), self.connect_within, Arc::clone(client));
                        let joined = (connecting.done.clone(), Arc::clone(&connecting.outcome));
                        state.connecting = Some(connecting);
                        joined
                    }
                }
            };
            let answered = done.wait_for(|done| *done).await.is_ok();
            let taken = {
                let mut state = lock(&self.state);
                let mut written = lock(&outcome);
                match written.take() {
                    Some(Outcome::Opened(opened)) => {
                        if state.connecting.as_ref().is_some_and(|connecting| Arc::ptr_eq(&connecting.outcome, &outcome)) {
                            state.connecting = None;
                        }
                        Ok((*opened, state.closes))
                    }
                    Some(Outcome::Failed(failure)) => {
                        *written = Some(Outcome::Failed(failure.clone()));
                        Err(Some(failure))
                    }
                    None => Err(None),
                }
            };
            #[cfg(test)]
            if taken.is_ok() {
                tests::gate::at_record(&self.url).await;
            }
            return match taken {
                Ok((opened, closes)) => self.client_side(runtime, client, opened, closes),
                Err(Some(failure)) => Err(self.failed(failure, &uri)),
                // Another `connect` took the connection: this one starts the next.
                Err(None) if answered => continue,
                // The task ended unanswered: its runtime dropped it, having shut down.
                Err(None) => Err(match runtime.run(async {}).await {
                    Err(shut_down) => shut_down.into(),
                    Ok(()) => "the RabbitMQ link's connect ended without answering".into(),
                }),
            };
        }
    }

    async fn drain(&self) {
        let server = lock(&self.state).server.as_ref().map(|(side, _)| Arc::clone(side));
        let Some(side) = server else { return };
        side.phase.send_replace(Phase::Draining);
        let cancelling = Arc::clone(&side);
        let _ = side
            .runtime
            .run(async move {
                for tag in &cancelling.tags {
                    if let Err(error) = cancelling.channel.basic_cancel(tag.clone(), BasicCancelOptions::default()).await {
                        tracing::warn!(%error, consumer = tag.as_str(), "the RabbitMQ link could not cancel a consumer");
                    }
                }
            })
            .await;
        // The side is held weakly: its drop clears the table this waits on, and a watcher holding
        // it would keep it and the table after the link's drop.
        let (mut count, watched) = (side.calls.count.subscribe(), Arc::downgrade(&side));
        side.runtime.handle().spawn(async move {
            let _ = count.wait_for(|held| *held == 0).await;
            if let Some(side) = watched.upgrade() {
                lock(&side.deliveries).take();
            }
        });
    }

    async fn close(&self) -> Result<(), BoxError> {
        // One hold of the state's lock, which a `connect` also holds as it takes a connection: a
        // connection is either taken here or by that `connect`, which then sees the count move.
        let (server, clients, untaken) = {
            let mut state = lock(&self.state);
            state.closes += 1;
            // A connect still running is aborted, and a connection no `connect` took is closed;
            // either way the `connect`s waiting on it answer that the client is closed.
            let untaken = state.connecting.take().and_then(|connecting| {
                let untaken = {
                    let mut outcome = lock(&connecting.outcome);
                    let untaken = match outcome.take() {
                        Some(Outcome::Opened(opened)) => Some(opened.0),
                        kept => {
                            *outcome = kept;
                            None
                        }
                    };
                    outcome.get_or_insert(Outcome::Failed(Failure::Closed));
                    untaken
                };
                connecting.task.abort();
                untaken
            });
            (state.server.take(), std::mem::take(&mut state.clients), untaken)
        };
        // Started before the first await, so a `close` cut at its first poll leaves the server's
        // connection to the task, which publishes what the server queued before it.
        let closing = server.map(|(side, tasks)| {
            side.phase.send_replace(Phase::Closed);
            lock(&side.deliveries).take();
            side.close_after_writes(tasks)
        });
        let mut failure = None;
        if let (Some(connection), Some(runtime)) = (untaken, self.runtime.get())
            && let Err(error) = close_on(runtime, async move { connection.close(200, "close".into()).await }).await
        {
            failure = Some(error);
        }
        if let Some(closing) = closing {
            match closing.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failure = Some(error),
                // The task was dropped unfinished, its runtime having shut down.
                Err(_) => failure = Some(RuntimeShutDown::new(Refused::new()).into()),
            }
        }
        // The probe's hooks hold a sender of the client writer's queue, which would keep the writer
        // past the close in a probe build; production builds have no probe.
        #[cfg(feature = "conformance-probe")]
        if !clients.is_empty() {
            self.probe.attach(|_| {}, || 0);
        }
        for (connection, runtime, _) in clients {
            if let Err(error) = close_on(&runtime, async move { connection.close(200, "close".into()).await }).await {
                failure = Some(error);
            }
        }
        match failure {
            Some(error) => Err(format!("the RabbitMQ link did not close cleanly: {error}").into()),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Serving,
    Draining,
    Closed,
}

/// A connection's `close` run on the link's runtime.
async fn close_on(runtime: &Tokio, close: impl Future<Output = lapin::Result<()>> + Send + 'static) -> Result<(), BoxError> {
    Ok(runtime.run(close).await??)
}

/// `url` parsed, its IPv6 host kept: amq-protocol-uri before 10.7 reads the host through
/// `Url::domain`, which answers nothing for an IP literal, and puts `localhost` in its place, so
/// `amqp://[2001:db8::7]` would dial the local machine. The host is written without brackets, as
/// the connection dials it as a `(host, port)` pair.
///
/// amq-protocol-uri quotes the whole url in the refusal of one with no `//` after its scheme
/// (`amqp:user:password@host`), so a refusal holding the url is replaced by a reason of the link's.
fn uri(url: &str) -> Result<AMQPUri, BoxError> {
    let mut parsed = url.parse::<AMQPUri>().map_err(|error| {
        let why = if !url.is_empty() && error.contains(url) { String::from("it is not `amqp://` or `amqps://` followed by a host") } else { error };
        format!("the RabbitMQ link's url does not parse: {why}")
    })?;
    if let Some(host) = ipv6_host(url) {
        parsed.authority.host = host.to_string();
    }
    Ok(parsed)
}

/// The IPv6 literal `url`'s authority names as its host, `[..]` after any userinfo.
fn ipv6_host(url: &str) -> Option<std::net::Ipv6Addr> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    host.strip_prefix('[')?.split_once(']')?.0.parse().ok()
}

/// The broker's `host:port`, without the url's credentials, an IPv6 host in brackets.
fn address(uri: &AMQPUri) -> String {
    let host = &uri.authority.host;
    if host.contains(':') { format!("[{host}]:{}", uri.authority.port) } else { format!("{host}:{}", uri.authority.port) }
}

/// Declares each pattern's queue and consumes it under the prefetch, one window for every pattern
/// under RabbitMQ's reading of `global = true`, then this instance's own queue on the control
/// exchange, on a channel of its own, named by the link so lapin's topology replay declares it again
/// after a reconnect. The control consumer acknowledges nothing and is outside the window, so a
/// request's items and `cancel` reach the server while the window is full.
///
/// A pattern reaching one instance is the queue named after it, which the instances share and the
/// broker hands each message to one consumer of, bound to the pattern's fanout exchange for its
/// events. A pattern reaching every instance, an event declared `every_instance`, is a queue of this
/// instance's own, exclusive to its connection and auto-deleted, so the broker deletes it once the
/// drain cancels its consumer or the connection closes, bound to the same exchange, which copies
/// each event to every queue bound to it: an event emitted while no instance consumes such a queue
/// reaches none. Its name is chosen by [`declared`] rather than by the broker, for the topology
/// replay.
async fn subscribe(connection: &Connection, declared: Vec<Declared>, prefetch: u16) -> Result<(Channel, Vec<Consumer>, Consumer), BoxError> {
    refuse_non_durable(connection, &declared).await?;
    let channel = connection.create_channel().await?;
    channel.basic_qos(prefetch, BasicQosOptions { global: true }).await?;
    let mut consumers = Vec::with_capacity(declared.len());
    for Declared { exchange, queue, own } in declared {
        channel.exchange_declare(exchange.clone(), ExchangeKind::Fanout, event_exchange_options(), FieldTable::default()).await?;
        let options = if own { QueueDeclareOptions { exclusive: true, auto_delete: true, ..Default::default() } } else { pattern_queue_options() };
        channel.queue_declare(queue.clone(), options, FieldTable::default()).await?;
        channel.queue_bind(queue.clone(), exchange, "".into(), QueueBindOptions::default(), FieldTable::default()).await?;
        // An empty tag has the broker assign one; a fixed tag would repeat across the patterns
        // sharing the channel, which the broker refuses.
        let consumer = channel.basic_consume(queue, "".into(), BasicConsumeOptions::default(), FieldTable::default()).await?;
        consumers.push(consumer);
    }

    let control = connection.create_channel().await?;
    control
        .exchange_declare(CONTROL.into(), ExchangeKind::Fanout, ExchangeDeclareOptions::default(), FieldTable::default())
        .await?;
    let queue: ShortString = format!("{CONTROL}.{}", uuid::Uuid::new_v4().simple()).into();
    control
        .queue_declare(queue.clone(), QueueDeclareOptions { auto_delete: true, ..Default::default() }, FieldTable::default())
        .await?;
    control.queue_bind(queue.clone(), CONTROL.into(), "".into(), QueueBindOptions::default(), FieldTable::default()).await?;
    let control_consumer = control
        .basic_consume(queue, "".into(), BasicConsumeOptions { no_ack: true, ..Default::default() }, FieldTable::default())
        .await?;
    Ok((channel, consumers, control_consumer))
}

/// A pattern's queue: durable, so a broker restart keeps the requests queued on it.
fn pattern_queue_options() -> QueueDeclareOptions {
    QueueDeclareOptions { durable: true, ..Default::default() }
}

/// A pattern's event exchange: durable, so it outlives a broker restart with the queues bound to it.
fn event_exchange_options() -> ExchangeDeclareOptions {
    ExchangeDeclareOptions { durable: true, ..Default::default() }
}

/// `delivery_mode` 2: the broker writes the message to disk, so a durable queue keeps it across a
/// restart.
const PERSISTENT: u8 = 2;

/// A declaration's refusal. The broker answers a declaration that disagrees with the queue or
/// exchange it holds with `PRECONDITION_FAILED`, naming the argument that differs: `durable`, for
/// one declared non-durable, is refused naming the fix, and any other, a queue type, an exchange
/// type or an argument the link does not send, as the broker words it. Either is permanent: the
/// broker keeps the queue or exchange as it is until it is deleted.
fn declare_refused(what: &str, name: &str, error: lapin::Error) -> BoxError {
    match inequivalent(&error) {
        Some(Inequivalent::Durable) => non_durable(what, name),
        Some(Inequivalent::Other) => Permanent::new(error).into(),
        None => error.into(),
    }
}

/// Which argument a declaration's `PRECONDITION_FAILED` names as differing from the queue or
/// exchange the broker holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inequivalent {
    Durable,
    Other,
}

/// The argument `error` names as differing, when it is the broker's `PRECONDITION_FAILED` for a
/// declaration; `None` for any other error.
fn inequivalent(error: &lapin::Error) -> Option<Inequivalent> {
    match error.kind() {
        lapin::ErrorKind::ProtocolError(refused) if matches!(refused.kind(), AMQPErrorKind::Soft(AMQPSoftError::PRECONDITIONFAILED)) => {
            Some(if refused.get_message().as_str().contains("inequivalent arg 'durable'") { Inequivalent::Durable } else { Inequivalent::Other })
        }
        _ => None,
    }
}

/// The refusal for a queue or exchange a broker holds non-durable, which a durable declaration
/// cannot replace.
fn non_durable(what: &str, name: &str) -> BoxError {
    let delete = if what == "queue" { format!("`rabbitmqctl delete_queue {name}`") } else { format!("`rabbitmqadmin delete exchange name={name}`") };
    Permanent::new(format!(
        "the broker holds the {what} `{name}` non-durable, and this link declares it durable, which the broker refuses to redeclare; \
         let the requests on it drain, delete it with {delete} or the management UI, and start the server again"
    ))
    .into()
}

/// Declares every durable queue and exchange `declared` names on a channel of its own, before
/// the serving channel does: a broker holding one declared non-durable closes the declaring
/// channel with `PRECONDITION_FAILED`, which on the serving channel would fail the start with the
/// broker's text. The refusal names the queue or exchange and the fix ([`declare_refused`]).
/// AMQP's passive declaration answers only whether a queue exists, not whether it is durable, so
/// the durable declaration itself is the probe; what it creates the serving channel declares
/// next in any case.
async fn refuse_non_durable(connection: &Connection, declared: &[Declared]) -> Result<(), BoxError> {
    let probe = connection.create_channel().await?;
    for Declared { exchange, queue, own } in declared {
        if let Err(error) = probe.exchange_declare(exchange.clone(), ExchangeKind::Fanout, event_exchange_options(), FieldTable::default()).await {
            return Err(declare_refused("exchange", exchange.as_str(), error));
        }
        if *own {
            continue;
        }
        if let Err(error) = probe.queue_declare(queue.clone(), pattern_queue_options(), FieldTable::default()).await {
            return Err(declare_refused("queue", queue.as_str(), error));
        }
    }
    let _ = probe.close(200, "checked".into()).await;
    Ok(())
}

/// The server side of a bound link: the channel its pattern consumers and replies share, the
/// calls it holds, and where deliveries go.
struct ServerSide {
    connection: Connection,
    channel: Channel,
    /// The server's writer, which every reply and `opened` is published through.
    writes: ordered::Sender<Write>,
    /// The writer's task, aborted when the connection is let go at [`CUT_GRACE`].
    writer: AbortHandle,
    /// The app's clock, which [`CUT_GRACE`] is timed on.
    timer: Arc<dyn Timer>,
    codec: Codec,
    /// The link's runtime, where an `Ack`'s settlement runs: `Ack::ack` and `reject` are
    /// synchronous, and lapin's acknowledgment is a future.
    runtime: Tokio,
    calls: Arc<Calls>,
    phase: watch::Sender<Phase>,
    /// The pattern consumers' tags, cancelled by the drain.
    tags: Vec<ShortString>,
    /// Taken once draining holds no call, or at close, which ends the inbound stream.
    deliveries: Mutex<Option<mpsc::UnboundedSender<Delivery>>>,
}

/// A held call's reply path holds the table it is held in and the writer's queue, so a side
/// dropped with calls held, its link dropped without `close`, would keep them, the writer and the
/// channel it publishes on, which keeps the connection open.
impl Drop for ServerSide {
    fn drop(&mut self) {
        self.calls.clear();
    }
}

impl ServerSide {
    /// Queues the `err` of kind `unavailable` with the shutdown phrase for every call the side
    /// holds, and a flush behind them, in one hold of the table's lock, which every reply path
    /// takes to queue a frame, so a call's own answer is queued before them or dropped; then spawns
    /// the task that closes the connection once the writer reaches the flush, answering the
    /// close's outcome on the receiver. The task does not wait on the receiver, so a `close` cut short leaves it running.
    /// It ends at [`CUT_GRACE`] on the app's clock if the connection has not closed by then, and
    /// aborts `tasks` and the writer as it ends, so the side's last handles on the connection go
    /// and lapin closes it. A clock whose runtime has shut down cannot time the grace, and the
    /// connection is let go at once.
    fn close_after_writes(self: Arc<Self>, tasks: Vec<AbortHandle>) -> oneshot::Receiver<Result<(), BoxError>> {
        let (flush, flushed) = oneshot::channel();
        // Each answered call's delivery, acknowledged once its `Unavailable` is published and
        // before the connection closes.
        let mut answered_calls = Vec::new();
        {
            let mut table = self.calls.close();
            for (_, call) in table.held.drain() {
                let error = ErrorBody::new(ErrorKind::Unavailable, SHUTDOWN_MESSAGE, Details::new());
                match self.codec.encode_frame(&Frame::err(call.id, error)) {
                    Ok(bytes) => {
                        let published = write(&self.writes, call.reply, call.correlation, None, bytes);
                        if let Some(settlement) = call.settlement {
                            answered_calls.push((published, settlement));
                        }
                    }
                    Err(error) => tracing::debug!(%error, "the RabbitMQ link could not encode the shutdown answer of a call it held at `close`"),
                }
            }
            self.calls.count.send_replace(0);
            drop(self.writes.send(Write::Flush(flush)));
        }
        let (answer, answered) = oneshot::channel();
        let grace = self.timer.try_sleep(CUT_GRACE);
        let runtime = self.runtime.handle().clone();
        drop(runtime.spawn(async move {
            let outcome = {
                let closing = async {
                    let _ = flushed.await;
                    // An answer that did not publish leaves its request unacknowledged, for the
                    // broker to hand to the next instance: its caller was told nothing.
                    for (published, settlement) in answered_calls {
                        if published.await.is_ok()
                            && let Err(error) = settlement.settle(true).await
                        {
                            tracing::warn!(%error, "the RabbitMQ link could not settle a delivery it answered at `close`");
                        }
                    }
                    self.connection.close(200, "close".into()).await.map_err(BoxError::from)
                };
                match select(pin!(closing), grace).await {
                    Either::Left((closed, _)) => closed,
                    Either::Right((Ok(()), _)) => Err(format!("its connection had not closed {} s after `close` began", CUT_GRACE.as_secs()).into()),
                    Either::Right((Err(refused), _)) => Err(RuntimeShutDown::new(refused).into()),
                }
            };
            tasks.iter().for_each(AbortHandle::abort);
            if outcome.is_err() {
                self.writer.abort();
            }
            drop(self);
            let _ = answer.send(outcome);
        }));
        answered
    }

    fn deliver(&self, delivery: Delivery) {
        if let Some(deliveries) = lock(&self.deliveries).as_ref() {
            let _ = deliveries.send(delivery);
        }
    }

    async fn on_request(&self, delivery: AmqpDelivery) {
        let pattern = delivery.routing_key.as_str().to_owned();
        let headers = delivery.properties.headers().as_ref();
        let kind = kind_of(headers);
        let call_headers = call_headers(headers);
        let reply_to = delivery.properties.reply_to().as_ref().map(|reply| reply.as_str().to_owned());
        let correlation = delivery.properties.correlation_id().as_ref().map(|id| id.as_str().to_owned());
        let settlement = Arc::new(Settlement(Mutex::new(Some(delivery.acker))));
        let runtime = self.runtime.handle().clone();
        // Settled once the handler completes, so the queue redelivers a call whose server died
        // mid-handler: at-least-once. A call `close` answers `Unavailable` is settled there.
        let ack = {
            let settlement = Arc::clone(&settlement);
            Ack::new(move |accepted| {
                runtime.spawn(async move {
                    if let Err(error) = settlement.settle(accepted).await {
                        tracing::warn!(%error, "the RabbitMQ link could not settle a delivery");
                    }
                });
            })
        };
        let data = Data::new(delivery.data);
        match (reply_to, kind.as_deref()) {
            (None, None) => self.deliver(Delivery { frame: Frame::evt(pattern, call_headers, data), reply: None, ack }),
            (Some(reply), None) => {
                let key = held_key(correlation.as_deref(), &self.calls);
                // A request delivered once `close` has closed the table is left unsettled, and
                // the broker hands it on once the connection closes.
                let Some((id, path)) = self.hold(key, reply, correlation, Some(settlement)) else { return };
                self.deliver(Delivery { frame: Frame::req(id, pattern, call_headers, data), reply: Some(path), ack });
            }
            (Some(reply), Some(OPEN)) => {
                let key = held_key(correlation.as_deref(), &self.calls);
                let Some((id, path)) = self.hold(key, reply.clone(), correlation.clone(), Some(settlement)) else { return };
                // The caller holds the request's items until this arrives, so they reach the
                // control exchange after the call is held here.
                if let Err(error) = write(&self.writes, reply, correlation, Some(OPENED), Bytes::new()).await {
                    tracing::warn!(%error, pattern, "the RabbitMQ link could not acknowledge a streamed request");
                }
                self.deliver(Delivery { frame: Frame::open(id, pattern, call_headers), reply: Some(path), ack });
            }
            (_, Some(kind)) => {
                tracing::warn!(pattern, kind, "the RabbitMQ link rejected a message of an unknown kind");
                ack.reject();
            }
        }
    }

    fn on_control(&self, delivery: AmqpDelivery) {
        let Some(key) = delivery.properties.correlation_id().as_ref().map(|id| id.as_str().to_owned()) else { return };
        let frame = match kind_of(delivery.properties.headers().as_ref()).as_deref() {
            Some(IN) => self.calls.get(&key).map(|(id, path)| (Frame::input(id, Data::new(delivery.data)), path)),
            Some(IN_END) => self.calls.get(&key).map(|(id, path)| (Frame::in_end(id), path)),
            Some(CANCEL) => self.calls.release(&key).map(|call| (Frame::cancel(call.id), call.path)),
            _ => None,
        };
        if let Some((frame, path)) = frame {
            self.deliver(Delivery { frame, reply: Some(path), ack: Ack::none() });
        }
    }

    /// Holds a call under `key`, its `correlation_id`, the key its control messages carry; `None`
    /// once `close` has closed the table. `settlement` is the call's delivery, which `close`
    /// acknowledges when it answers the call.
    fn hold(&self, key: String, reply: String, correlation: Option<String>, settlement: Option<Arc<Settlement>>) -> Option<(u64, ReplyPath)> {
        let writes = self.writes.clone();
        let codec = self.codec;
        let calls = Arc::clone(&self.calls);
        let released = key.clone();
        let (to, correlated) = (reply.clone(), correlation.clone());
        // Queued at the call, so replies go out in the order their sends were called, and under
        // the table's lock, so a frame is queued before `close`'s answers and flush or not at all.
        let path = ReplyPath::new(move |frame: Frame| -> BoxFuture<'static, Result<(), BoxError>> {
            let mut table = lock(&calls.held);
            if table.closed {
                return Box::pin(std::future::ready(Err(BoxError::from(SERVER_CLOSED))));
            }
            if is_terminal(&frame) {
                calls.remove(&mut table, &released);
            }
            let written = codec.encode_frame(&frame).map(|bytes| write(&writes, to.clone(), correlated.clone(), None, bytes));
            drop(table);
            Box::pin(async move { written?.await })
        });
        let id = self.calls.hold(key, Held { id: 0, path: path.clone(), reply, correlation, settlement })?;
        Some((id, path))
    }
}

/// One reply-queue message for the server's writer, its outcome answered on `answer`.
struct Reply {
    reply: String,
    correlation: Option<String>,
    kind: Option<&'static str>,
    body: Bytes,
    answer: oneshot::Sender<Result<(), BoxError>>,
}

/// What the server's writer takes, in order.
enum Write {
    Reply(Reply),
    /// `close`'s, answered once every reply queued before it has been published.
    Flush(oneshot::Sender<()>),
}

/// Publishes the server's replies one after another, in the order they were queued, until every
/// sender is gone. The server's channel is not in confirm mode, so each publish is done once lapin
/// has written it.
async fn server_writer(channel: Channel, mut queued: ordered::Receiver<Write>) {
    while let Some(write) = queued.recv().await {
        match write {
            Write::Reply(Reply { reply, correlation, kind, body, answer }) => {
                #[cfg(test)]
                tests::gate::at_publish(&reply).await;
                let _ = answer.send(publish_reply(&channel, reply, correlation, kind, &body).await);
            }
            Write::Flush(flushed) => {
                let _ = flushed.send(());
            }
        }
    }
}

/// Queues one message on the server's writer at the call and answers a wait for it to be
/// published.
fn write(
    writes: &ordered::Sender<Write>,
    reply: String,
    correlation: Option<String>,
    kind: Option<&'static str>,
    body: Bytes,
) -> impl Future<Output = Result<(), BoxError>> + Send + 'static {
    let (answer, answered) = oneshot::channel();
    let room = writes.send(Write::Reply(Reply { reply, correlation, kind, body, answer }));
    async move {
        let gone = || BoxError::from(SERVER_CLOSED);
        room.await.map_err(|_| gone())?;
        answered.await.map_err(|_| gone())?
    }
}

async fn publish_reply(channel: &Channel, reply: String, correlation: Option<String>, kind: Option<&str>, body: &[u8]) -> Result<(), BoxError> {
    let mut properties = BasicProperties::default();
    if let Some(correlation) = correlation {
        properties = properties.with_correlation_id(correlation.into());
    }
    if let Some(headers) = amqp_headers(&CallHeaders::new(), kind) {
        properties = properties.with_headers(headers);
    }
    channel.basic_publish("".into(), reply.into(), BasicPublishOptions::default(), body, properties).await?;
    Ok(())
}

/// A pattern consumer's deliveries until it is cancelled or its channel closes. lapin yields an
/// `Err` while it recovers a dropped connection and carries on after it.
async fn request_lane(side: Arc<ServerSide>, mut consumer: Consumer) {
    while let Some(delivery) = consumer.next().await {
        match delivery {
            Ok(delivery) => side.on_request(delivery).await,
            Err(error) => tracing::warn!(%error, "the RabbitMQ link's consumer is recovering"),
        }
    }
}

async fn control_lane(side: Arc<ServerSide>, mut consumer: Consumer) {
    while let Some(delivery) = consumer.next().await {
        match delivery {
            Ok(delivery) => side.on_control(delivery),
            Err(error) => tracing::warn!(%error, "the RabbitMQ link's control consumer is recovering"),
        }
    }
}

const SERVER_CLOSED: &str = "the RabbitMQ link's server side is closed";

/// The calls a server holds, by the key their control messages carry, each with its local id, its
/// reply path and where its replies go. The local id is this link's own, unique across every
/// caller.
struct Calls {
    next: AtomicU64,
    held: Mutex<Table>,
    count: watch::Sender<usize>,
}

#[derive(Default)]
struct Table {
    held: HashMap<String, Held>,
    /// Set by `close` once it has answered the calls held: a reply sent after it is dropped.
    closed: bool,
}

struct Held {
    id: u64,
    path: ReplyPath,
    reply: String,
    correlation: Option<String>,
    /// The request's delivery, which `close` acknowledges once the call is answered
    /// `Unavailable`: the caller has its answer, so the call is done and a redelivery would run
    /// it a second time.
    settlement: Option<Arc<Settlement>>,
}

/// A request's broker delivery, settled once: whichever of the handler's completion and `close`
/// gets there first settles it, and the other finds it gone.
struct Settlement(Mutex<Option<lapin::Acker>>);

impl Settlement {
    async fn settle(&self, accepted: bool) -> lapin::Result<()> {
        let Some(acker) = lock(&self.0).take() else { return Ok(()) };
        let settled = if accepted { acker.ack(BasicAckOptions::default()).await } else { acker.reject(BasicRejectOptions { requeue: false }).await };
        settled.map(drop)
    }
}

/// The key a call is held under: the `correlation_id` its control messages carry, or, for a
/// request a non-ulo publisher sent without one, a number `calls` draws, unique for the side's
/// life. Keying by `reply_to` would let two such requests from one publisher overwrite each other,
/// and a delivery tag repeats on the channel lapin's recovery opens, while a call delivered on
/// the lost one may still be held.
fn held_key(correlation: Option<&str>, calls: &Calls) -> String {
    correlation.map_or_else(|| format!("uncorrelated:{}", calls.next.fetch_add(1, Ordering::Relaxed)), str::to_owned)
}

impl Calls {
    fn new() -> Self {
        Calls { next: AtomicU64::new(1), held: Mutex::new(Table::default()), count: watch::channel(0).0 }
    }

    /// Holds `call` under `key`, unless `close` has closed the table: `close` answered every call
    /// it held and set the count to zero, and a call held after it would be answered by nothing.
    fn hold(&self, key: String, mut call: Held) -> Option<u64> {
        let mut table = lock(&self.held);
        if table.closed {
            return None;
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        call.id = id;
        table.held.insert(key, call);
        self.count.send_replace(table.held.len());
        Some(id)
    }

    fn get(&self, key: &str) -> Option<(u64, ReplyPath)> {
        lock(&self.held).held.get(key).map(|call| (call.id, call.path.clone()))
    }

    fn release(&self, key: &str) -> Option<Held> {
        self.remove(&mut lock(&self.held), key)
    }

    fn remove(&self, table: &mut Table, key: &str) -> Option<Held> {
        let call = table.held.remove(key);
        self.count.send_replace(table.held.len());
        call
    }

    /// The table, closed: every reply sent from here on is dropped. The caller drains what it
    /// holds.
    fn close(&self) -> MutexGuard<'_, Table> {
        let mut table = lock(&self.held);
        table.closed = true;
        table
    }

    /// Drops every held path, each of which holds this table through its closure.
    fn clear(&self) {
        lock(&self.held).held.clear();
        self.count.send_replace(0);
    }
}

/// The client side: one confirm-mode channel for every publish and for the direct reply-to
/// consumer, each call's `correlation_id` `<id>.<call>`, and the connection, on which each event
/// exchange is declared over a channel of its own.
struct ClientSide {
    connection: Arc<Connection>,
    channel: Channel,
    codec: Codec,
    id: String,
    calls: Mutex<HashMap<u64, ClientCall>>,
    /// The event exchanges declared, so each is declared before its first event and once: a
    /// publish to an exchange that does not exist closes the channel.
    exchanges: Mutex<HashSet<String>>,
    /// The link's runtime, on which a held `cancel`'s hold runs out.
    runtime: Tokio,
    #[cfg(feature = "conformance-probe")]
    probe: Arc<ClientProbe>,
}

enum ClientCall {
    Unary,
    /// A streamed request: until the server acknowledges the `open`, its `in` and `in_end` frames
    /// wait in `held`, and the writer publishes them in order once it does.
    /// `until` is the deadline its `open` carried.
    Streaming { opened: bool, held: VecDeque<Frame>, until: HoldUntil },
    /// A streamed request cancelled before the server acknowledged its `open`: the `cancel` waits
    /// for the acknowledgment and is published alone, the frames held before it dropped. The entry
    /// stays until then, or until the hold runs out, the call's deadline or `CANCEL_HOLD` after
    /// the `cancel` for an `open` carrying none, when it is dropped.
    Cancelled,
}

const CLOSED: &str = "the RabbitMQ link's client is closed";

/// What the client's writer takes, in order: a frame to send, or the server's `opened` for a
/// streamed request, which releases the frames held for it.
enum Job {
    Send { pattern: Pattern, frame: Frame, answer: oneshot::Sender<Result<(), BoxError>> },
    Opened(u64),
}

/// The broker's confirmations the writer waits on while it publishes the next frames.
type Confirming = FuturesUnordered<BoxFuture<'static, ()>>;

/// Publishes the client's frames in the order they were queued, waiting for each confirmation
/// beside the publishes that follow, until every sender is gone.
async fn client_writer(side: Arc<ClientSide>, mut queued: ordered::Receiver<Job>) {
    let mut confirming = Confirming::new();
    loop {
        let job = tokio::select! {
            job = queued.recv() => match job {
                Some(job) => job,
                None => break,
            },
            Some(()) = confirming.next(), if !confirming.is_empty() => continue,
        };
        match job {
            Job::Send { pattern, frame, answer } => side.send(pattern, frame, answer, &mut confirming).await,
            Job::Opened(call) => {
                for frame in side.opened(call) {
                    side.publish_held(call, frame, &mut confirming).await;
                }
            }
        }
    }
    while confirming.next().await.is_some() {}
}

impl ClientSide {
    async fn send(self: &Arc<Self>, pattern: Pattern, frame: Frame, answer: oneshot::Sender<Result<(), BoxError>>, confirming: &mut Confirming) {
        match frame {
            Frame::Req { id, headers, data, .. } => {
                let key = match header_names(&headers).and_then(|()| routing_key("request pattern", &pattern)) {
                    Ok(key) => key,
                    Err(refused) => return drop(answer.send(Err(refused))),
                };
                lock(&self.calls).insert(id, ClientCall::Unary);
                let published = self.publish_request(key, id, &headers, None, data.as_bytes()).await;
                self.settle(published, Some(id), pattern, answer, confirming);
            }
            Frame::Evt { headers, data, .. } => {
                if let Err(refused) = header_names(&headers) {
                    return drop(answer.send(Err(refused)));
                }
                let mut properties = BasicProperties::default().with_delivery_mode(PERSISTENT);
                if let Some(table) = amqp_headers(&headers, None) {
                    properties = properties.with_headers(table);
                }
                let (exchange, key) = match event_names(&pattern) {
                    Ok(names) => names,
                    Err(refused) => return drop(answer.send(Err(refused))),
                };
                if let Err(error) = self.declare_events(&exchange).await {
                    let _ = answer.send(Err(error));
                    return;
                }
                // A fanout exchange routes on no key, so the routing key carries the pattern, which
                // the server reads off the delivery as it does a request's.
                let published = self.channel.basic_publish(exchange, key, BasicPublishOptions::default(), data.as_bytes(), properties).await;
                self.settle(published, None, pattern, answer, confirming);
            }
            Frame::Open { id, headers, .. } => {
                let key = match header_names(&headers).and_then(|()| routing_key("stream pattern", &pattern)) {
                    Ok(key) => key,
                    Err(refused) => return drop(answer.send(Err(refused))),
                };
                lock(&self.calls).insert(id, ClientCall::Streaming { opened: false, held: VecDeque::new(), until: HoldUntil::at_open(&headers) });
                let published = self.publish_request(key, id, &headers, Some(OPEN), &[]).await;
                self.settle(published, Some(id), pattern, answer, confirming);
            }
            Frame::In { id, data, .. } => {
                self.control(id, Frame::input(id, data), confirming).await;
                let _ = answer.send(Ok(()));
            }
            Frame::InEnd { id, .. } => {
                self.control(id, Frame::in_end(id), confirming).await;
                let _ = answer.send(Ok(()));
            }
            Frame::Cancel { id, .. } => {
                let call = lock(&self.calls).remove(&id);
                match call {
                    Some(ClientCall::Unary) => {
                        let published = self.publish_control(id, CANCEL, &[]).await;
                        self.settle(published, None, pattern, answer, confirming);
                    }
                    Some(ClientCall::Streaming { opened: true, .. }) => {
                        self.publish_held(id, Frame::cancel(id), confirming).await;
                        let _ = answer.send(Ok(()));
                    }
                    // The server takes the `open` and holds the call, so the `cancel` follows once it
                    // acknowledges it.
                    Some(ClientCall::Streaming { opened: false, until, .. }) => {
                        lock(&self.calls).insert(id, ClientCall::Cancelled);
                        self.expire_cancelled(id, until);
                        let _ = answer.send(Ok(()));
                    }
                    Some(ClientCall::Cancelled) | None => {
                        let _ = answer.send(Ok(()));
                    }
                }
            }
            other => {
                let _ = answer.send(Err(format!("a client does not send a `{}` frame", other.kind()).into()));
            }
        }
    }

    /// Declares `exchange`, a pattern's event exchange, unless this side already has; the
    /// declaration matches the server's, so whichever side declares it first, the other's agrees.
    ///
    /// The declaration runs on a channel of its own, closed after it: a broker refusing it closes
    /// the channel it arrived on, and on the publishing channel that would fail every call in
    /// flight on the client. An exchange the broker holds non-durable, declared by something other
    /// than this link, is refused with `PRECONDITION_FAILED` naming `durable`; it exists and routes
    /// as it stands, so events are published to it, and the first is logged at `warn` naming it. A
    /// server's `listen` refuses that exchange until it is deleted. Any other refusal fails the
    /// event.
    async fn declare_events(&self, exchange: &ShortString) -> Result<(), BoxError> {
        if lock(&self.exchanges).contains(exchange.as_str()) {
            return Ok(());
        }
        let declaring = self.connection.create_channel().await?;
        match declaring.exchange_declare(exchange.clone(), ExchangeKind::Fanout, event_exchange_options(), FieldTable::default()).await {
            Ok(()) => drop(declaring.close(200, "declared".into()).await),
            Err(error) if inequivalent(&error) == Some(Inequivalent::Durable) => tracing::warn!(
                exchange = exchange.as_str(),
                "the broker holds this event exchange non-durable, and the client declares it durable; events are published to it as \
                 it stands, a broker restart loses it, and a server refuses to start until it is deleted"
            ),
            Err(error) => return Err(declare_refused("exchange", exchange.as_str(), error)),
        }
        lock(&self.exchanges).insert(exchange.as_str().to_owned());
        Ok(())
    }

    /// Answers a publish once the broker confirms it: a refusal or a request returned for want of
    /// a queue fails it, and a request that failed is forgotten.
    fn settle(
        self: &Arc<Self>,
        published: lapin::Result<PublisherConfirm>,
        call: Option<u64>,
        pattern: Pattern,
        answer: oneshot::Sender<Result<(), BoxError>>,
        confirming: &mut Confirming,
    ) {
        let side = Arc::clone(self);
        let confirm = match published {
            Ok(confirm) => confirm,
            Err(error) => {
                if let Some(call) = call {
                    lock(&side.calls).remove(&call);
                }
                let _ = answer.send(Err(error.into()));
                return;
            }
        };
        confirming.push(Box::pin(async move {
            let outcome = match confirm.await {
                Ok(confirmation) if confirmation.is_nack() => Err(format!("the RabbitMQ broker refused a frame on `{pattern}`").into()),
                // Only a request is published `mandatory`, so only a request comes back returned.
                Ok(confirmation) => match (call, confirmation.take_message()) {
                    (Some(_), Some(_)) => Err(BoxError::from(NoDestination::new(pattern.to_string()))),
                    _ => Ok(()),
                },
                Err(error) => Err(error.into()),
            };
            if outcome.is_err()
                && let Some(call) = call
            {
                lock(&side.calls).remove(&call);
            }
            let _ = answer.send(outcome);
        }));
    }

    /// Drops call `id`'s held `cancel` once the hold runs out, if no `opened` released it first.
    fn expire_cancelled(self: &Arc<Self>, id: u64, until: HoldUntil) {
        let side = Arc::downgrade(self);
        let hold = until.remaining(self.fallback_hold());
        self.runtime.handle().spawn(async move {
            tokio::time::sleep(hold).await;
            if let Some(side) = side.upgrade() {
                let mut calls = lock(&side.calls);
                if matches!(calls.get(&id), Some(ClientCall::Cancelled)) {
                    calls.remove(&id);
                }
            }
        });
    }

    /// How long a held `cancel` whose `open` carried no deadline is kept.
    fn fallback_hold(&self) -> Duration {
        #[cfg(feature = "conformance-probe")]
        return self.probe.hold();
        #[cfg(not(feature = "conformance-probe"))]
        ulo_rpc::link::CANCEL_HOLD
    }

    /// A streamed request's `in` or `in_end`: published once the server has acknowledged the
    /// `open`, held until then, and dropped for a call that has ended.
    async fn control(&self, id: u64, frame: Frame, confirming: &mut Confirming) {
        let held = {
            let mut calls = lock(&self.calls);
            match calls.get_mut(&id) {
                Some(ClientCall::Streaming { opened: false, held, .. }) => {
                    held.push_back(frame);
                    return;
                }
                Some(ClientCall::Streaming { opened: true, .. }) => frame,
                _ => return,
            }
        };
        self.publish_held(id, held, confirming).await;
    }

    /// The frames held for a streamed request the server has now acknowledged, which the writer
    /// publishes before anything queued after the acknowledgment.
    fn opened(&self, id: u64) -> VecDeque<Frame> {
        let mut calls = lock(&self.calls);
        match calls.get_mut(&id) {
            Some(ClientCall::Streaming { opened, held, .. }) if !*opened => {
                *opened = true;
                std::mem::take(held)
            }
            Some(ClientCall::Cancelled) => {
                calls.remove(&id);
                VecDeque::from([Frame::cancel(id)])
            }
            _ => VecDeque::new(),
        }
    }

    /// Publishes one control frame of a streamed request; a failure is logged, as the call's
    /// caller has gone on.
    async fn publish_held(&self, call: u64, frame: Frame, confirming: &mut Confirming) {
        let (kind, body) = match frame {
            Frame::In { data, .. } => (IN, data.into_bytes()),
            Frame::InEnd { .. } => (IN_END, Bytes::new()),
            Frame::Cancel { .. } => (CANCEL, Bytes::new()),
            _ => return,
        };
        match self.publish_control(call, kind, &body).await {
            Ok(confirm) => confirming.push(Box::pin(async move {
                if let Err(error) = confirm.await {
                    tracing::debug!(%error, kind, "the RabbitMQ link could not publish a control frame");
                }
            })),
            Err(error) => tracing::debug!(%error, kind, "the RabbitMQ link could not publish a control frame"),
        }
    }

    fn correlation(&self, call: u64) -> String {
        format!("{}.{call}", self.id)
    }

    fn call_of(&self, correlation: &str) -> Option<u64> {
        correlation.strip_prefix(self.id.as_str())?.strip_prefix('.')?.parse().ok()
    }

    /// A `mandatory` publish through the default exchange: a queue named after the pattern takes
    /// it, and with none the broker returns it, which is the miss signal.
    async fn publish_request(&self, pattern: ShortString, call: u64, headers: &CallHeaders, kind: Option<&str>, body: &[u8]) -> lapin::Result<PublisherConfirm> {
        let mut properties = BasicProperties::default().with_reply_to(REPLY_TO.into()).with_correlation_id(self.correlation(call).into()).with_delivery_mode(PERSISTENT);
        if let Some(table) = amqp_headers(headers, kind) {
            properties = properties.with_headers(table);
        }
        let options = BasicPublishOptions { mandatory: true, ..Default::default() };
        self.channel.basic_publish("".into(), pattern, options, body, properties).await
    }

    async fn publish_control(&self, call: u64, kind: &str, body: &[u8]) -> lapin::Result<PublisherConfirm> {
        let mut properties = BasicProperties::default().with_correlation_id(self.correlation(call).into());
        if let Some(table) = amqp_headers(&CallHeaders::new(), Some(kind)) {
            properties = properties.with_headers(table);
        }
        self.channel.basic_publish(CONTROL.into(), "".into(), BasicPublishOptions::default(), body, properties).await
    }
}

/// Routes the direct reply-to deliveries until the consumer ends or fails; either ends the reply
/// lane, so `RpcClient` fails the calls waiting on it `Unavailable`. A streamed request's
/// `opened` goes to the writer, behind the frames already queued.
async fn route_replies(side: Arc<ClientSide>, mut replies: Consumer, frames: mpsc::UnboundedSender<Frame>, writes: ordered::Sender<Job>) {
    while let Some(delivery) = replies.next().await {
        let delivery = match delivery {
            Ok(delivery) => delivery,
            Err(error) => {
                tracing::warn!(%error, "the RabbitMQ link lost its reply consumer; the calls waiting on it fail");
                break;
            }
        };
        let Some(call) = delivery.properties.correlation_id().as_ref().and_then(|id| side.call_of(id.as_str())) else { continue };
        if kind_of(delivery.properties.headers().as_ref()).as_deref() == Some(OPENED) {
            #[cfg(feature = "conformance-probe")]
            if side.probe.withholds(call) {
                continue;
            }
            if writes.send(Job::Opened(call)).await.is_err() {
                break;
            }
            continue;
        }
        let frame = match side.codec.decode_frame(&delivery.data) {
            Ok(frame) => with_id(frame, call),
            Err(error) => {
                tracing::warn!(%error, "the RabbitMQ link dropped a reply that does not decode");
                continue;
            }
        };
        if is_terminal(&frame) {
            lock(&side.calls).remove(&call);
        }
        if frames.send(frame).is_err() {
            break;
        }
    }
}

/// AMQP headers from a call's headers. A field table is a map, so a name repeated in the call is
/// written as an array of its values, in order, which [`call_headers`] reads back as the repeats.
fn amqp_headers(headers: &CallHeaders, kind: Option<&str>) -> Option<FieldTable> {
    if headers.is_empty() && kind.is_none() {
        return None;
    }
    let mut table = FieldTable::default();
    for (name, value) in headers.iter() {
        let value = AMQPValue::LongString(value.into());
        match table.inner().get(name) {
            None => drop(table.insert(name.into(), value)),
            Some(AMQPValue::FieldArray(values)) => {
                let mut values = values.clone();
                values.push(value);
                table.insert(name.into(), AMQPValue::FieldArray(values));
            }
            Some(first) => {
                let values = vec![first.clone(), value];
                table.insert(name.into(), AMQPValue::FieldArray(values.into()));
            }
        }
    }
    if let Some(kind) = kind {
        table.insert(KIND.into(), AMQPValue::LongString(kind.into()));
    }
    Some(table)
}

fn header_text(value: &AMQPValue) -> Option<String> {
    match value {
        AMQPValue::LongString(text) => Some(String::from_utf8_lossy(text.as_bytes()).into_owned()),
        AMQPValue::ShortString(text) => Some(text.as_str().to_owned()),
        AMQPValue::Boolean(value) => Some(value.to_string()),
        AMQPValue::ShortShortInt(value) => Some(value.to_string()),
        AMQPValue::ShortShortUInt(value) => Some(value.to_string()),
        AMQPValue::ShortInt(value) => Some(value.to_string()),
        AMQPValue::ShortUInt(value) => Some(value.to_string()),
        AMQPValue::LongInt(value) => Some(value.to_string()),
        AMQPValue::LongUInt(value) => Some(value.to_string()),
        AMQPValue::LongLongInt(value) => Some(value.to_string()),
        AMQPValue::Float(value) => Some(value.to_string()),
        AMQPValue::Double(value) => Some(value.to_string()),
        AMQPValue::Timestamp(value) => Some(value.to_string()),
        AMQPValue::ByteArray(bytes) => std::str::from_utf8(bytes.as_slice()).ok().map(str::to_owned),
        _ => None,
    }
}

fn kind_of(headers: Option<&FieldTable>) -> Option<String> {
    headers?.inner().iter().find(|(name, _)| name.as_str() == KIND).and_then(|(_, value)| header_text(value))
}

/// The call's headers from the AMQP headers: text, numbers, booleans, timestamps and UTF-8 byte
/// arrays as text, and an array of them as the name repeated once per element; tables, decimals,
/// void values and byte arrays that are not UTF-8, which a header string cannot carry, are left
/// out.
fn call_headers(headers: Option<&FieldTable>) -> CallHeaders {
    let mut out = CallHeaders::new();
    if let Some(headers) = headers {
        for (name, value) in headers.inner() {
            if name.as_str() == KIND {
                continue;
            }
            match value {
                AMQPValue::FieldArray(values) => {
                    for text in values.as_slice().iter().filter_map(header_text) {
                        out.insert(name.as_str(), text);
                    }
                }
                value => {
                    if let Some(text) = header_text(value) {
                        out.insert(name.as_str(), text);
                    }
                }
            }
        }
    }
    out
}

/// The reply frame with the caller's own `id`, read from the `correlation_id`: the server wrote
/// its local id.
fn with_id(frame: Frame, id: u64) -> Frame {
    match frame {
        Frame::Res { data, .. } => Frame::res(id, data),
        Frame::Err { error, .. } => Frame::err(id, error),
        Frame::Item { data, .. } => Frame::item(id, data),
        Frame::End { .. } => Frame::end(id),
        other => other,
    }
}

fn is_terminal(frame: &Frame) -> bool {
    matches!(frame, Frame::Res { .. } | Frame::Err { .. } | Frame::End { .. })
}

fn receiver_stream<T: Send + 'static>(receiver: mpsc::UnboundedReceiver<T>) -> futures_core::stream::BoxStream<'static, T> {
    futures_util::stream::unfold(receiver, |mut receiver| async move { receiver.recv().await.map(|item| (item, receiver)) }).boxed()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use ulo_rpc::{ErrorKind, RpcClient};

    use super::*;

    /// The text of the error a `Permanent` refusal wraps, which the startup report prints; the
    /// marker's own `Display` is its label.
    fn wrapped_text(refused: &BoxError) -> String {
        refused.downcast_ref::<Permanent>().and_then(std::error::Error::source).map_or_else(|| refused.to_string(), ToString::to_string)
    }

    fn broker_refusal(kind: AMQPErrorKind, text: &str) -> lapin::Error {
        lapin::ErrorKind::ProtocolError(lapin::protocol::AMQPError::new(kind, text.into())).into()
    }

    /// A declaration's `PRECONDITION_FAILED` naming `durable` is told from one naming another
    /// argument and from any other refusal: the first is an exchange a client publishes to as it
    /// stands and a server refuses naming the fix, the second a server refuses with the broker's
    /// text, and the third fails as it came. The texts are RabbitMQ 4.1's. Planted break:
    /// `inequivalent` answering `Durable` for every `PRECONDITION_FAILED`.
    #[test]
    fn a_declaration_refused_over_durable_is_told_from_every_other_refusal() {
        let precondition = || AMQPErrorKind::Soft(AMQPSoftError::PRECONDITIONFAILED);
        let durable = broker_refusal(
            precondition(),
            "PRECONDITION_FAILED - inequivalent arg 'durable' for exchange 'ulo.rpc.event.e' in vhost '/': received 'true' but current is 'false'",
        );
        let ttl = broker_refusal(
            precondition(),
            "PRECONDITION_FAILED - inequivalent arg 'x-message-ttl' for queue 'q' in vhost '/': received none but current is the value '60000' of type 'signedint'",
        );
        let access = broker_refusal(AMQPErrorKind::Soft(AMQPSoftError::ACCESSREFUSED), "ACCESS_REFUSED - access to exchange 'e' in vhost '/' refused for user 'guest'");
        assert_eq!(
            [inequivalent(&durable), inequivalent(&ttl), inequivalent(&access)],
            [Some(Inequivalent::Durable), Some(Inequivalent::Other), None]
        );
    }

    /// A name repeated in a call reaches the broker as an array of its values and a reader returns
    /// the repeats in order, so no value is lost between two ulo peers. Planted break:
    /// `amqp_headers` inserting each pair into the table, the last of a repeated name winning.
    #[test]
    fn a_repeated_header_name_survives_the_field_table() {
        let mut sent = CallHeaders::new();
        sent.insert("x-tag", "a");
        sent.insert("x-other", "z");
        sent.insert("x-tag", "b");
        sent.insert("x-tag", "c");
        let table = amqp_headers(&sent, None).expect("a table");
        let read = call_headers(Some(&table));
        assert_eq!(read.iter().filter(|(name, _)| *name == "x-tag").map(|(_, value)| value).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!(read.get("x-other"), Some("z"));
    }

    /// A header an AMQP publisher writes as a float, a timestamp, UTF-8 bytes or an array reaches
    /// the handler as text, and one that has no text form does not. Planted break: `header_text`
    /// without the `Float`, `Double`, `Timestamp` and `ByteArray` arms.
    #[test]
    fn headers_written_as_other_scalar_types_reach_the_handler_as_text() {
        let mut table = FieldTable::default();
        table.insert("float".into(), AMQPValue::Float(1.5));
        table.insert("double".into(), AMQPValue::Double(2.25));
        table.insert("stamp".into(), AMQPValue::Timestamp(1_700_000_000));
        table.insert("bytes".into(), AMQPValue::ByteArray(b"raw".to_vec().into()));
        table.insert("binary".into(), AMQPValue::ByteArray(vec![0xff, 0xfe].into()));
        table.insert("table".into(), AMQPValue::FieldTable(FieldTable::default()));
        table.insert("many".into(), AMQPValue::FieldArray(vec![AMQPValue::LongInt(1), AMQPValue::Boolean(true)].into()));
        let read = call_headers(Some(&table));
        assert_eq!(read.get("float"), Some("1.5"));
        assert_eq!(read.get("double"), Some("2.25"));
        assert_eq!(read.get("stamp"), Some("1700000000"));
        assert_eq!(read.get("bytes"), Some("raw"));
        assert_eq!(read.iter().filter(|(name, _)| *name == "many").map(|(_, value)| value).collect::<Vec<_>>(), ["1", "true"]);
        assert!(read.get("binary").is_none() && read.get("table").is_none(), "a value with no text form reached the handler: {read:?}");
    }

    /// Two requests from one publisher with a `reply_to` and no `correlation_id` are held apart.
    /// Planted break: `held_key` answering the `reply_to`.
    #[test]
    fn requests_without_a_correlation_id_are_held_apart() {
        let calls = Calls::new();
        assert_ne!(held_key(None, &calls), held_key(None, &calls));
        assert_eq!(held_key(Some("client.7"), &calls), "client.7");
    }

    /// One URL, redacted whole: a comma inside the password does not split it.
    #[test]
    fn the_endpoint_is_the_url_without_its_credentials() {
        let rows = [("amqp://user:pw@broker:5672/%2f?heartbeat=10", "amqp://broker:5672/%2f"), ("amqp://u:123,456@h/v", "amqp://h/v"), ("amqp://u:123?456@h/v", "amqp://[unreadable]")];
        for (url, expected) in rows {
            let endpoint = Link::endpoint(&RabbitMq::url(url)).expect("an endpoint");
            assert_eq!(endpoint, expected, "{url}");
            assert!(!endpoint.contains("123") && !endpoint.contains("u:"), "a credential reached the endpoint: {endpoint}");
        }
    }

    /// The host a link dials is the one its url names, an IPv6 literal included, and a connect
    /// bound's message names it as `[host]:port`: amq-protocol-uri 10.6 reads
    /// `amqp://[::1]` as `localhost`. Planted break: `uri` without the IPv6 host.
    #[test]
    fn an_ipv6_host_is_dialled_as_named_and_reported_in_brackets() {
        let rows = [
            ("amqp://[2001:db8::7]:5673/v", "2001:db8::7", "[2001:db8::7]:5673"),
            ("amqps://ulo:hunter2@[::1]", "::1", "[::1]:5671"),
            ("amqp://u:p%5B@[fe80::1]:5672/%2f?heartbeat=10", "fe80::1", "[fe80::1]:5672"),
            ("amqp://10.0.0.7:5672", "10.0.0.7", "10.0.0.7:5672"),
            ("amqp://broker", "broker", "broker:5672"),
        ];
        for (url, host, shown) in rows {
            let parsed = uri(url).expect("the url parses");
            assert_eq!((parsed.authority.host.as_str(), address(&parsed).as_str()), (host, shown), "{url}");
        }
    }

    /// A url refused as unparsable is not quoted in the refusal, which `prepare` returns whole and
    /// the core's userinfo strip does not read without a `://`. Planted break: amq-protocol-uri's
    /// message passed through.
    #[test]
    fn a_url_that_does_not_parse_is_refused_without_its_credentials() {
        let refused = uri("amqp:guest:hunter2-sentinel@broker").expect_err("a url with no `//` is refused").to_string();
        assert!(refused.starts_with("the RabbitMQ link's url does not parse: "), "{refused}");
        assert!(!refused.contains("hunter2-sentinel"), "{refused}");
        let port = uri("amqp://guest:hunter2-sentinel@broker:port").expect_err("a port that is not a number is refused").to_string();
        assert!(port.contains("invalid port number") && !port.contains("hunter2-sentinel"), "{port}");
    }

    /// A call held once `close` has closed the table is refused, so no call waits on an answer
    /// the link never sends, and the count `close` wrote stays as it was. Planted break:
    /// `Calls::hold` inserting into a closed table.
    #[test]
    fn a_call_is_not_held_once_close_has_closed_the_table() {
        let calls = Calls::new();
        let path = ReplyPath::new(|_| -> BoxFuture<'static, Result<(), BoxError>> { Box::pin(std::future::ready(Ok(()))) });
        let held = || Held { id: 0, path: path.clone(), reply: "reply".to_owned(), correlation: None, settlement: None };
        assert!(calls.hold("before".to_owned(), held()).is_some(), "an open table refused a call");
        drop(calls.close());
        assert_eq!(calls.hold("after".to_owned(), held()), None, "a closed table held a call");
        assert!(calls.get("after").is_none(), "the refused call is in the table");
        assert_eq!(*calls.count.borrow(), 1, "the refused call was counted");
    }

    /// The server's writer stopped before it publishes a reply to a named queue, for a test to
    /// run `close` while the reply waits.
    pub(super) mod gate {
        use super::*;

        type Stop = (String, oneshot::Sender<()>, oneshot::Receiver<()>);

        static AT_PUBLISH: Mutex<Vec<Stop>> = Mutex::new(Vec::new());

        /// Stops the writer at its next reply to `reply`: the first receiver answers once it has
        /// stopped there, and the sender releases it.
        #[cfg_attr(not(feature = "integration"), allow(dead_code))]
        pub(crate) fn stop(reply: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (arrived, stopped) = oneshot::channel();
            let (release, released) = oneshot::channel();
            lock(&AT_PUBLISH).push((reply.to_owned(), arrived, released));
            (stopped, release)
        }

        pub(crate) async fn at_publish(reply: &str) {
            at(&AT_PUBLISH, reply).await;
        }

        static AT_RECORD: Mutex<Vec<Stop>> = Mutex::new(Vec::new());

        /// Stops the next `connect` on the link of `url` between taking its connection and
        /// recording its side, answered as [`stop`] answers.
        #[cfg_attr(not(feature = "integration"), allow(dead_code))]
        pub(crate) fn stop_record(url: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (arrived, stopped) = oneshot::channel();
            let (release, released) = oneshot::channel();
            lock(&AT_RECORD).push((url.to_owned(), arrived, released));
            (stopped, release)
        }

        pub(crate) async fn at_record(url: &str) {
            at(&AT_RECORD, url).await;
        }

        async fn at(stops: &Mutex<Vec<Stop>>, key: &str) {
            let stop = {
                let mut stops = lock(stops);
                stops.iter().position(|(stopped, _, _)| stopped == key).map(|at| stops.remove(at))
            };
            if let Some((_, arrived, released)) = stop {
                let _ = arrived.send(());
                let _ = released.await;
            }
        }
    }

    /// The names `listen` declares for one pattern of `bytes` bytes, or its refusal's text.
    fn names(bytes: usize, instances: Instances) -> Result<(String, String, bool), String> {
        match declared(&[Subscription::new("p".repeat(bytes), instances)]) {
            Ok(declared) => {
                let [Declared { exchange, queue, own }] = <[Declared; 1]>::try_from(declared).unwrap_or_else(|_| panic!("one pattern declared other than once"));
                Ok((exchange.to_string(), queue.to_string(), own))
            }
            Err(refused) => {
                assert!(refused.is::<Permanent>(), "a pattern AMQP cannot name is refused as retryable: {refused}");
                Err(wrapped_text(&refused))
            }
        }
    }

    /// A pattern reaching one instance is served up to 241 bytes, where its event exchange
    /// `ulo.rpc.event.<pattern>` is 255 bytes, AMQP's limit on a name, and refused one byte past
    /// it with the pattern, its length and the limit named. Planted break: the exchange's length
    /// left unchecked, the shared queue alone measured.
    #[test]
    fn a_pattern_is_served_up_to_the_length_its_event_exchange_fits_in_255_bytes() {
        let (exchange, queue, own) = names(241, Instances::One).expect("a 241-byte pattern is served");
        assert_eq!((exchange.len(), queue.len(), own), (255, 241, false), "the names a 241-byte pattern is declared under");
        assert_eq!(exchange, format!("ulo.rpc.event.{queue}"), "the event exchange of a 241-byte pattern");

        let refused = names(242, Instances::One).expect_err("a 242-byte pattern was served");
        let pattern = "p".repeat(242);
        for part in [format!("pattern `{pattern}` is 242 bytes"), "would be 256 bytes".to_owned(), "AMQP's 255-byte limit".to_owned(), "at most 241 bytes".to_owned()] {
            assert!(refused.contains(&part), "the refusal of a 242-byte pattern does not say `{part}`: {refused}");
        }
        let every = names(242, Instances::Every).expect_err("a 242-byte pattern declared `every_instance` was served");
        assert_eq!(every, refused, "a pattern no mode can serve is refused other than for its exchange when declared `every_instance`");
    }

    /// An event declared `every_instance` is served on a pattern up to 208 bytes, where its
    /// queue `ulo.rpc.event.<pattern>.<uuid>` is 255 bytes, and refused one byte past it naming
    /// the pattern, its length and the limit, the same pattern reaching one instance still served.
    /// Planted break: the instance's own queue left unchecked, refused at the broker instead.
    #[test]
    fn an_every_instance_event_is_served_up_to_the_length_its_queue_fits_in_255_bytes() {
        let (exchange, queue, own) = names(208, Instances::Every).expect("a 208-byte pattern declared `every_instance` is served");
        assert_eq!((exchange.len(), queue.len(), own), (222, 255, true), "the names a 208-byte pattern declared `every_instance` is declared under");
        let suffix = queue.strip_prefix(&format!("{exchange}.")).unwrap_or_else(|| panic!("the instance's queue `{queue}` is not its exchange's name and a suffix"));
        assert!(uuid::Uuid::try_parse(suffix).is_ok(), "the instance's queue ends in `{suffix}`, not a uuid");

        let refused = names(209, Instances::Every).expect_err("a 209-byte pattern declared `every_instance` was served");
        let pattern = "p".repeat(209);
        for part in [
            format!("pattern `{pattern}` is 209 bytes and its event is declared `every_instance`"),
            "would be 256 bytes".to_owned(),
            "AMQP's 255-byte limit".to_owned(),
            "at most 208 bytes".to_owned(),
        ] {
            assert!(refused.contains(&part), "the refusal of a 209-byte `every_instance` pattern does not say `{part}`: {refused}");
        }
        assert!(names(209, Instances::One).is_ok(), "a 209-byte pattern reaching one instance is refused");
    }

    /// Every pattern AMQP cannot name is in the one refusal, each with its own reason.
    #[test]
    fn every_unusable_pattern_is_named_in_one_refusal() {
        let subscriptions = [
            Subscription::new("a".repeat(300), Instances::One),
            Subscription::new("fits", Instances::Every),
            Subscription::new("b".repeat(230), Instances::Every),
        ];
        let refused = wrapped_text(&declared(&subscriptions).err().expect("two unusable patterns were served"));
        assert!(refused.contains("is 300 bytes, and its event exchange"), "the 300-byte pattern is not named: {refused}");
        assert!(refused.contains("is 230 bytes and its event is declared `every_instance`"), "the 230-byte pattern is not named: {refused}");
        assert!(!refused.contains("`fits`"), "a pattern that fits is named: {refused}");
    }

    /// The `NameTooLong` a client frame's name is refused with: what it is, the name and the limit.
    fn too_long_of(refused: BoxError) -> (&'static str, usize, u64) {
        let named = refused.downcast_ref::<NameTooLong>().unwrap_or_else(|| panic!("refused other than as `NameTooLong`: {refused}"));
        (named.what, named.name.len(), named.limit)
    }

    /// A client frame whose name AMQP cannot carry is refused as `NameTooLong`, which
    /// `RpcClient` answers `BadRequest` with `name_too_long`: an event's pattern past 241 bytes,
    /// where its exchange's name passes 255, a request's or a stream's past 255, and a header name
    /// past 255, each served one byte shorter. Planted break: the refusals written as plain
    /// errors, which the client answers `Unavailable`.
    #[test]
    fn a_client_name_amqp_cannot_carry_is_refused_as_name_too_long() {
        let pattern = |bytes: usize| Pattern::from("p".repeat(bytes));
        let (exchange, key) = event_names(&pattern(241)).expect("an event on a 241-byte pattern is published");
        assert_eq!((exchange.as_str().len(), key.as_str().len()), (255, 241), "the exchange and routing key of an event on a 241-byte pattern");
        let event = event_names(&pattern(242)).expect_err("an event on a 242-byte pattern was published");
        assert_eq!(too_long_of(event), ("event pattern", 242, 241), "the refusal of an event on a 242-byte pattern");

        assert_eq!(routing_key("request pattern", &pattern(255)).expect("a request on a 255-byte pattern is published").as_str().len(), 255);
        let request = routing_key("request pattern", &pattern(256)).expect_err("a request on a 256-byte pattern was published");
        assert_eq!(too_long_of(request), ("request pattern", 256, 255), "the refusal of a request on a 256-byte pattern");

        let mut headers = CallHeaders::new();
        headers.insert("h".repeat(255), "v");
        header_names(&headers).expect("a 255-byte header name is published");
        headers.insert("h".repeat(256), "v");
        let header = header_names(&headers).expect_err("a 256-byte header name was published");
        assert_eq!(too_long_of(header), ("header name", 256, 255), "the refusal of a 256-byte header name");
    }

    /// The link refuses the subscriptions `Server::prepare` hands it with the refusal
    /// `listen` would make, so the server reports it as `Configure` before any server binds, and
    /// accepts the ones `listen` serves. Planted break: `subscribable` left at its default.
    #[test]
    fn subscribable_refuses_what_listen_would() {
        let link = RabbitMq::url("amqp://guest:guest@127.0.0.1:5672/%2f");
        let served = [Subscription::new("p".repeat(241), Instances::One), Subscription::new("e".repeat(208), Instances::Every)];
        link.subscribable(&served).expect("patterns whose names are 255 bytes are accepted");
        let unusable = [Subscription::new("p".repeat(242), Instances::One), Subscription::new("e".repeat(209), Instances::Every)];
        let refused = link.subscribable(&unusable).expect_err("patterns AMQP cannot name were accepted");
        assert!(refused.is::<Permanent>(), "a pattern AMQP cannot name is refused as retryable: {refused}");
        assert_eq!(wrapped_text(&refused), wrapped_text(&declared(&unusable).err().expect("`listen` refuses them")), "the refusal differs from `listen`'s");
    }

    /// A client connect that panics fails the call waiting on it `Unavailable` holding the
    /// panic, so `ulo::is_panic` is true of the call's error, its message redacted. A panicking
    /// future stands in for `open_client` through `Connecting::start`, held at a gate until the
    /// call has joined the connect. Planted break: the panic answered as a plain error.
    #[tokio::test]
    async fn a_connect_that_panics_fails_the_call_holding_the_redacted_panic() {
        let runtime = Tokio::current();
        let clock: Arc<dyn Runtime> = Arc::new(runtime.clone());
        let link = RabbitMq::url("amqp://ulo:hunter2@127.0.0.1:1");
        let (release, released) = oneshot::channel::<()>();
        let opening = async move {
            let _ = released.await;
            panic!("connecting to amqp://ulo:hunter2@127.0.0.1:1");
        };
        let connecting = Connecting::start(&runtime, opening, CONNECT_WITHIN, Arc::clone(&clock));
        // The connect's own handle, its task's and this one: a call that joins adds a fourth.
        let outcome = Arc::clone(&connecting.outcome);
        lock(&link.state).connecting = Some(connecting);
        let client = RpcClient::new(link, clock).expect("the link is usable");
        let caller = client.clone();
        let calling = tokio::spawn(async move { caller.request::<_, u32>("panics.call", &()).await });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&outcome) < 4 {
            assert!(std::time::Instant::now() < deadline, "the call did not join the running connect within 5 s");
            tokio::task::yield_now().await;
        }
        release.send(()).expect("the connect waits at its gate");
        let failed = calling.await.expect("the call's task completes").expect_err("a call over a connect that panicked succeeded");
        assert_eq!((failed.kind(), failed.reason()), (ErrorKind::Unavailable, None), "{failed:?}");
        let message = failed.message().to_owned();
        assert!(message.contains("connect panicked: connecting to amqp://[redacted]@127.0.0.1:1"), "the call does not carry the panic: {message}");
        assert!(!message.contains("hunter2"), "the call repeats the url's password: {message}");
        assert!(ulo::is_panic(&BoxError::from(failed)), "the call's error does not hold the panic: {message}");

        // The panicked connect is not joined: the next call starts its own, which the closed port
        // refuses as an ordinary error.
        let next = client.request::<_, u32>("panics.call", &()).await.expect_err("nothing listens on port 1");
        assert!(!ulo::is_panic(&BoxError::from(next)), "the next call joined the connect that panicked");
    }

    /// A connect `close` cuts short ends with its task: the opening future is dropped, not left
    /// running beside a closed link. Planted break: the opening task not aborted with the task
    /// holding its outcome.
    #[tokio::test]
    async fn close_drops_the_opening_it_cuts_short() {
        struct Flag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let runtime = Tokio::current();
        let clock: Arc<dyn Runtime> = Arc::new(runtime.clone());
        let link = RabbitMq::url("amqp://127.0.0.1:1");
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Flag(Arc::clone(&dropped));
        let opening = async move {
            let _held = flag;
            std::future::pending::<lapin::Result<Opened>>().await
        };
        lock(&link.state).connecting = Some(Connecting::start(&runtime, opening, CONNECT_WITHIN, clock));
        tokio::task::yield_now().await;
        link.close().await.expect("the link closes");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !dropped.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "the opening `close` cut short was still held 5 s later");
            tokio::task::yield_now().await;
        }
    }

    /// A server's `close` publishes the answers queued before it, then closes the
    /// connection, from a task its own future does not hold, ending at `CUT_GRACE` on the app's
    /// clock. Each test builds a server side on a connection to a broker in a container, holds a
    /// call whose reply queue a caller consumes on a connection of its own, and stops the writer
    /// before it publishes the call's answer.
    #[cfg(feature = "integration")]
    mod cut_close {
        use std::net::{Ipv4Addr, SocketAddr};
        use std::time::Instant;

        use testcontainers::core::{IntoContainerPort, WaitFor};
        use testcontainers::runners::AsyncRunner;
        use testcontainers::{ContainerAsync, GenericImage};
        use ulo_rpc::{Details, ErrorBody};
        use ulo_rpc_conformance::relay::{reachable, unshadowed};
        use ulo_rpc_conformance::{report, startup_failed};

        use super::*;

        pub(super) async fn rabbitmq() -> (AMQPUri, ContainerAsync<GenericImage>) {
            let (container, addrs) = unshadowed("the RabbitMQ container", || async {
                let container = GenericImage::new("rabbitmq", "4.1-alpine")
                    .with_exposed_port(5672.tcp())
                    .with_wait_for(WaitFor::message_on_stdout("Server startup complete"))
                    .start()
                    .await
                    .unwrap_or_else(|error| startup_failed!("the RabbitMQ container did not start: {}", report(&error)));
                let port = container
                    .get_host_port_ipv4(5672)
                    .await
                    .unwrap_or_else(|error| startup_failed!("the AMQP port is not mapped: {}", report(&error)));
                (container, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))])
            })
            .await;
            reachable(addrs[0], Duration::from_secs(10)).await;
            (uri(&format!("amqp://guest:guest@{}/%2f", addrs[0])).expect("the url parses"), container)
        }

        /// A clock that moves only when the test advances it, and records each sleep asked of it.
        #[derive(Clone, Default)]
        struct Scripted(Arc<Mutex<Script>>);

        #[derive(Default)]
        struct Script {
            elapsed: Duration,
            asked: Vec<Duration>,
            waiting: Vec<std::task::Waker>,
        }

        impl Scripted {
            fn advance(&self, by: Duration) {
                let waiting = {
                    let mut script = lock(&self.0);
                    script.elapsed += by;
                    std::mem::take(&mut script.waiting)
                };
                waiting.into_iter().for_each(std::task::Waker::wake);
            }

            fn asked(&self) -> Vec<Duration> {
                lock(&self.0).asked.clone()
            }
        }

        impl Timer for Scripted {
            fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
                let sleeping = self.try_sleep(d);
                Box::pin(async move {
                    let _ = sleeping.await;
                })
            }

            fn now(&self) -> Instant {
                Instant::now()
            }

            fn try_sleep(&self, d: Duration) -> BoxFuture<'static, Result<(), Refused>> {
                let script = Arc::clone(&self.0);
                let until = {
                    let mut script = lock(&script);
                    script.asked.push(d);
                    script.elapsed + d
                };
                Box::pin(std::future::poll_fn(move |cx| {
                    let mut script = lock(&script);
                    if script.elapsed >= until {
                        return Poll::Ready(Ok(()));
                    }
                    script.waiting.push(cx.waker().clone());
                    Poll::Pending
                }))
            }
        }

        /// A server's link holding a call whose answer goes to `reply`, which a caller consumes,
        /// and the call's reply path, with the writer stopped before the answer's publish.
        struct Held {
            link: RabbitMq,
            path: ReplyPath,
            status: lapin::ConnectionStatus,
            replies: Consumer,
            _caller: Connection,
            stopped: oneshot::Receiver<()>,
            release: oneshot::Sender<()>,
            /// Answers once the task standing in for a pattern consumer has been aborted.
            consumer_gone: oneshot::Receiver<()>,
        }

        /// Sends on its sender when dropped, as an aborted task drops what its future holds.
        struct OnDrop(Option<oneshot::Sender<()>>);

        impl Drop for OnDrop {
            fn drop(&mut self) {
                if let Some(gone) = self.0.take() {
                    let _ = gone.send(());
                }
            }
        }

        async fn held(uri: &AMQPUri, reply: &str, clock: &Scripted) -> Held {
            let caller = Connection::connect_uri(uri.clone(), ConnectionProperties::default()).await.expect("the caller connects");
            let consuming = caller.create_channel().await.expect("the caller's channel opens");
            consuming
                .queue_declare(reply.into(), QueueDeclareOptions { exclusive: true, ..Default::default() }, FieldTable::default())
                .await
                .expect("the reply queue is declared");
            let replies = consuming
                .basic_consume(reply.into(), "".into(), BasicConsumeOptions { no_ack: true, ..Default::default() }, FieldTable::default())
                .await
                .expect("the caller consumes its reply queue");

            let connection = Connection::connect_uri(uri.clone(), ConnectionProperties::default()).await.expect("the server connects");
            let channel = connection.create_channel().await.expect("the server's channel opens");
            let status = connection.status().clone();
            let runtime = Tokio::current();
            let (writes, queued) = ordered::channel(WRITE_QUEUE);
            let writer = runtime.handle().spawn(server_writer(channel.clone(), queued)).abort_handle();
            let (gone, consumer_gone) = oneshot::channel();
            let held = OnDrop(Some(gone));
            let consumer = runtime
                .handle()
                .spawn(async move {
                    let _held = held;
                    std::future::pending::<()>().await;
                })
                .abort_handle();
            let side = Arc::new(ServerSide {
                connection,
                channel,
                writes,
                writer,
                timer: Arc::new(clock.clone()),
                codec: Codec::Json,
                runtime,
                calls: Arc::new(Calls::new()),
                phase: watch::channel(Phase::Serving).0,
                tags: Vec::new(),
                deliveries: Mutex::new(None),
            });
            let (_id, path) = side.hold("call".to_owned(), reply.to_owned(), Some("call".to_owned()), None).expect("the table is open");
            let link = RabbitMq::url("amqp://127.0.0.1:1");
            lock(&link.state).server = Some((side, vec![consumer]));
            let (stopped, release) = gate::stop(reply);
            Held { link, path, status, replies, _caller: caller, stopped, release, consumer_gone }
        }

        fn unavailable() -> Frame {
            Frame::err(1, ErrorBody::new(ErrorKind::Unavailable, "shutting down", Details::new()))
        }

        /// The writer stopping at its gate, within 10 s: a publish that never comes fails the
        /// test rather than holding it.
        async fn stops(stopped: oneshot::Receiver<()>, what: &str) {
            match tokio::time::timeout(Duration::from_secs(10), stopped).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => panic!("{what}: the gate was dropped"),
                Err(_) => panic!("{what}: the writer published nothing for 10 s"),
            }
        }

        /// The caller reads the call's answer, within 10 s.
        async fn answered(replies: &mut Consumer) -> Frame {
            let delivery = tokio::time::timeout(Duration::from_secs(10), replies.next())
                .await
                .expect("the caller read no answer within 10 s")
                .expect("the caller's consumer ended")
                .expect("the caller's consumer failed");
            Codec::Json.decode_frame(&delivery.data).expect("the answer decodes")
        }

        /// The consumer's task aborted, within 10 s.
        async fn consumer_aborted(consumer_gone: oneshot::Receiver<()>) {
            tokio::time::timeout(Duration::from_secs(10), consumer_gone)
                .await
                .expect("the consumer's task was still running 10 s after the close ended")
                .expect("the consumer's task ended unaborted");
        }

        async fn until_closed(status: &lapin::ConnectionStatus) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !status.closed() {
                assert!(Instant::now() < deadline, "the server's connection was still open 10 s after it was let go");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        /// A `close` the writer holds up, its connection's close waiting for the writer to publish
        /// the answer queued before it: the close is still running 2 s after it began, the caller
        /// reads the answer once the writer goes on, and the connection closes after it. Planted
        /// break: the connection closed in `close` itself, ahead of the writer, which loses the
        /// answer.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_close_publishes_the_answers_queued_before_it_and_then_closes() {
            let (uri, _container) = rabbitmq().await;
            let clock = Scripted::default();
            let Held { link, path, status, mut replies, _caller, stopped, release, consumer_gone } = tokio::time::timeout(Duration::from_secs(30), held(&uri, "cut.answered", &clock)).await.expect("the server side and its caller were not set up within 30 s");
            drop(path.send(unavailable()));
            stops(stopped, "the writer stops before the answer's publish").await;

            let link = Arc::new(link);
            let closing = tokio::spawn({
                let link = Arc::clone(&link);
                async move { link.close().await }
            });
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(!closing.is_finished(), "the close ended while the answer queued before it was unpublished");
            assert!(!status.closed(), "the connection closed while the answer queued before it was unpublished");
            release.send(()).expect("the writer waits at its gate");
            let Frame::Err { error, .. } = answered(&mut replies).await else { panic!("the caller read an answer other than an `err`") };
            assert_eq!(error.kind, ErrorKind::Unavailable, "the answer the caller read");
            tokio::time::timeout(Duration::from_secs(10), closing)
                .await
                .expect("the close outlived the answer's publish by 10 s")
                .expect("the close's task")
                .expect("the close ends clean");
            assert!(status.closed(), "the close ended with the connection open");
            consumer_aborted(consumer_gone).await;
            assert_eq!(clock.asked(), [CUT_GRACE], "the sleeps the close asked of the app's clock");
        }

        /// A `close` polled once and dropped, as a spent shutdown cap leaves it, with the answer
        /// queued before it unpublished: the caller reads the answer once the writer goes on, and
        /// the connection closes after it, the task outliving the close.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_close_cut_at_its_first_poll_still_publishes_its_answers_and_closes() {
            let (uri, _container) = rabbitmq().await;
            let clock = Scripted::default();
            let Held { link, path, status, mut replies, _caller, stopped, release, consumer_gone: _ } = tokio::time::timeout(Duration::from_secs(30), held(&uri, "cut.short", &clock)).await.expect("the server side and its caller were not set up within 30 s");
            drop(path.send(unavailable()));
            drop(path);
            stops(stopped, "the writer stops before the answer's publish").await;

            {
                let mut close = pin!(link.close());
                assert!(futures_util::poll!(close.as_mut()).is_pending(), "the close ended while the writer held the answer");
            }
            drop(link);
            release.send(()).expect("the writer waits at its gate");
            let Frame::Err { error, .. } = answered(&mut replies).await else { panic!("the caller read an answer other than an `err`") };
            assert_eq!(error.kind, ErrorKind::Unavailable, "the answer the caller read");
            until_closed(&status).await;
        }

        /// A `close` cut at its first poll answers the call it holds, which the server has not
        /// answered, `unavailable` with the shutdown phrase, the answer published once the writer
        /// goes on; a reply the call sends after it is refused, and the connection closes. Planted
        /// break: the held calls dropped without an answer, the caller left to its own `Timeout`.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_close_cut_at_its_first_poll_answers_the_calls_it_holds() {
            let (uri, _container) = rabbitmq().await;
            let clock = Scripted::default();
            let Held { link, path, status, mut replies, _caller, stopped, release, consumer_gone: _ } = tokio::time::timeout(Duration::from_secs(30), held(&uri, "cut.unanswered", &clock)).await.expect("the server side and its caller were not set up within 30 s");

            {
                let mut close = pin!(link.close());
                assert!(futures_util::poll!(close.as_mut()).is_pending(), "the close ended while the writer held its answer");
            }
            drop(link);
            stops(stopped, "the writer stops before the close's answer is published").await;
            let late = tokio::time::timeout(Duration::from_secs(10), path.send(unavailable())).await.expect("a reply sent after the close waited 10 s");
            assert!(late.is_err(), "a reply sent after the close was taken");
            drop(path);
            release.send(()).expect("the writer waits at its gate");
            let Frame::Err { id, error, .. } = answered(&mut replies).await else { panic!("the caller read an answer other than an `err`") };
            assert_eq!((id, error.kind, error.message.as_str()), (1, ErrorKind::Unavailable, SHUTDOWN_MESSAGE), "the answer the caller read");
            until_closed(&status).await;
        }

        /// A writer that never publishes holds the connection until `CUT_GRACE` on the app's clock
        /// and no longer: a millisecond short of it the close is still running and the connection
        /// open; at it the close fails naming the grace, and the connection closes, the writer
        /// aborted with it. Planted break: no grace, the close waiting on the writer.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_close_whose_writer_never_publishes_ends_at_the_grace() {
            let (uri, _container) = rabbitmq().await;
            let clock = Scripted::default();
            let Held { link, path, status, replies: _replies, _caller, stopped, release: _release, consumer_gone } = tokio::time::timeout(Duration::from_secs(30), held(&uri, "cut.grace", &clock)).await.expect("the server side and its caller were not set up within 30 s");
            drop(path.send(unavailable()));
            stops(stopped, "the writer stops before the answer's publish").await;

            let link = Arc::new(link);
            let closing = tokio::spawn({
                let link = Arc::clone(&link);
                async move { link.close().await }
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while clock.asked().is_empty() {
                assert!(Instant::now() < deadline, "the close asked the app's clock for no grace within 10 s");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(clock.asked(), [CUT_GRACE], "the sleeps the close asked of the app's clock");
            clock.advance(CUT_GRACE - Duration::from_millis(1));
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!closing.is_finished() && !status.closed(), "the close let go of the connection short of the grace");
            clock.advance(Duration::from_millis(1));
            let failed = tokio::time::timeout(Duration::from_secs(10), closing)
                .await
                .expect("the close outlived the grace by 10 s")
                .expect("the close's task")
                .expect_err("a close whose writer never published ended clean");
            assert!(failed.to_string().contains("had not closed 2 s after `close` began"), "the failure does not name the grace: {failed}");
            until_closed(&status).await;
            consumer_aborted(consumer_gone).await;
        }
    }

    /// `close` closes every client side's connection, whichever `connect` built it and
    /// whenever `close` runs on another thread. Each test connects through the link to a broker in
    /// a container and reads a side's connection as closed when its reply stream ends, or when the
    /// broker's `rabbitmqctl list_connections` no longer lists it: a reply stream also ends when
    /// its router's task is aborted, its connection open.
    #[cfg(feature = "integration")]
    mod client_close {
        use std::time::Instant;

        use testcontainers::{ContainerAsync, GenericImage};

        use super::cut_close::rabbitmq;
        use super::*;

        fn link_on(uri: &AMQPUri) -> RabbitMq {
            RabbitMq::url(format!("amqp://guest:guest@{}:{}/%2f", uri.authority.host, uri.authority.port))
        }

        /// Fails unless `side`'s reply stream ends within 10 s, which it does once its
        /// connection has closed.
        async fn ends(side: &mut Outbound, what: &str) {
            match tokio::time::timeout(Duration::from_secs(10), side.replies.next()).await {
                Ok(None) => {}
                Ok(Some(_)) => panic!("{what}: a reply arrived on a side nothing called through"),
                Err(_) => panic!("{what}: the side's connection was still open 10 s after `close`"),
            }
        }

        /// Two `connect`s on one link build two sides, and `close` closes both connections.
        /// Planted break: the second side's record replacing the first's.
        #[tokio::test(flavor = "multi_thread")]
        async fn close_closes_every_side_a_connect_built() {
            let (uri, _container) = rabbitmq().await;
            let link = link_on(&uri);
            let client: Arc<dyn Runtime> = Arc::new(Tokio::current());
            let mut first = link.connect(&client).await.expect("the first connect");
            let mut second = link.connect(&client).await.expect("the second connect");
            link.close().await.expect("the link closes");
            ends(&mut first, "the first side").await;
            ends(&mut second, "the second side").await;
        }

        /// A `close` that runs to its end while a `connect` holds the connection it took, before
        /// the connect records its side, leaves no connection open: the connect closes it and
        /// answers that the client is closed. The connect is held at that point by a gate.
        /// Planted break: the side recorded whatever `close` did meanwhile.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_close_between_a_connect_taking_its_connection_and_recording_it_closes_it() {
            let (uri, _container) = rabbitmq().await;
            let link = Arc::new(link_on(&uri));
            let (stopped, release) = gate::stop_record(&link.url);
            let connecting = tokio::spawn({
                let link = Arc::clone(&link);
                async move {
                    let client: Arc<dyn Runtime> = Arc::new(Tokio::current());
                    link.connect(&client).await
                }
            });
            tokio::time::timeout(Duration::from_secs(30), stopped).await.expect("the connect took no connection within 30 s").expect("the gate");
            link.close().await.expect("the link closes");
            release.send(()).expect("the connect waits at the gate");
            let answered = tokio::time::timeout(Duration::from_secs(10), connecting).await.expect("the connect ended").expect("the connect's task");
            match answered {
                Ok(mut side) => {
                    ends(&mut side, "the side recorded after `close`").await;
                    panic!("a connect whose connection `close` passed over built a side");
                }
                Err(error) => assert_eq!(error.to_string(), CLOSED, "the connect's answer"),
            }
            assert!(lock(&link.state).clients.is_empty(), "the link holds a side after `close`");
        }

        /// The client connections the broker holds, as `rabbitmqctl` lists them. An exec that does
        /// not end, which Docker's API does under load, fails the test at 30 s rather than holding it.
        async fn client_connections(container: &ContainerAsync<GenericImage>) -> usize {
            use testcontainers::core::{CmdWaitFor, ExecCommand};
            let command = ExecCommand::new(["rabbitmqctl", "list_connections", "-q", "name"]).with_cmd_ready_condition(CmdWaitFor::exit_code(0));
            let listed = async {
                let mut ran = container.exec(command).await.expect("rabbitmqctl runs");
                ran.stdout_to_vec().await.expect("rabbitmqctl's output")
            };
            let stdout = tokio::time::timeout(Duration::from_secs(30), listed).await.expect("`rabbitmqctl list_connections` did not end within 30 s");
            String::from_utf8_lossy(&stdout).lines().filter(|line| line.contains(" -> ")).count()
        }

        /// Waits until the broker holds no client connection, failing after 15 s with the count.
        async fn none_open(container: &ContainerAsync<GenericImage>, what: &str) {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let open = client_connections(container).await;
                if open == 0 {
                    return;
                }
                assert!(Instant::now() < deadline, "{what}: the broker still holds {open} connection(s) 15 s after `close`");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }

        /// A second `connect` leaves the first side working: recording it lets go only of sides
        /// whose connection has closed. Planted break: the record letting go of every earlier side.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_second_connect_leaves_the_first_side_working() {
            let (uri, container) = rabbitmq().await;
            let link = link_on(&uri);
            let client: Arc<dyn Runtime> = Arc::new(Tokio::current());
            let first = link.connect(&client).await.expect("the first connect");
            let _second = link.connect(&client).await.expect("the second connect");
            let event = Frame::evt("chk.live", CallHeaders::new(), Data::new(Bytes::from_static(b"1")));
            let sent = tokio::time::timeout(Duration::from_secs(10), (first.send)(Pattern::from("chk.live"), event, None)).await.expect("the send ends");
            if let Err(error) = sent {
                assert_ne!(error.to_string(), CLOSED, "the first side was let go when the second was recorded");
            }
            assert_eq!(client_connections(&container).await, 2, "the broker's client connections before `close`");
            link.close().await.expect("the link closes");
            none_open(&container, "two sides").await;
        }

        /// Two `connect`s each holding the connection it took when `close` runs both answer that the
        /// client is closed, and the broker is left no connection. Planted break: `close` not
        /// counting itself.
        #[tokio::test(flavor = "multi_thread")]
        async fn two_connects_past_their_take_both_answer_closed_at_a_close() {
            let (uri, container) = rabbitmq().await;
            let link = Arc::new(link_on(&uri));
            let spawn_connect = |link: &Arc<RabbitMq>| {
                let link = Arc::clone(link);
                tokio::spawn(async move {
                    let client: Arc<dyn Runtime> = Arc::new(Tokio::current());
                    link.connect(&client).await
                })
            };
            let (first_stopped, first_release) = gate::stop_record(&link.url);
            let first = spawn_connect(&link);
            tokio::time::timeout(Duration::from_secs(30), first_stopped).await.expect("the first connect took no connection").expect("the gate");
            let (second_stopped, second_release) = gate::stop_record(&link.url);
            let second = spawn_connect(&link);
            tokio::time::timeout(Duration::from_secs(30), second_stopped).await.expect("the second connect took no connection").expect("the gate");
            link.close().await.expect("the link closes");
            first_release.send(()).expect("the first connect waits");
            second_release.send(()).expect("the second connect waits");
            for (what, connecting) in [("the first", first), ("the second", second)] {
                match tokio::time::timeout(Duration::from_secs(10), connecting).await.expect("the connect ended").expect("the connect's task") {
                    Ok(_) => panic!("{what} connect built a side after `close`"),
                    Err(error) => assert_eq!(error.to_string(), CLOSED, "{what} connect's answer"),
                }
            }
            assert!(lock(&link.state).clients.is_empty(), "the link holds a side after `close`");
            none_open(&container, "two connects past their take").await;
        }

        /// A `connect` dropped while its connect runs leaves the connection to the link, which
        /// `close` closes. Planted break: the untaken connection kept open rather than closed.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_connect_dropped_while_it_waits_leaves_its_connection_to_close() {
            use futures_util::FutureExt;
            let (uri, container) = rabbitmq().await;
            let link = link_on(&uri);
            let client: Arc<dyn Runtime> = Arc::new(Tokio::current());
            assert!(link.connect(&client).now_or_never().is_none(), "a connect answered at its first poll");
            let mut done = lock(&link.state).connecting.as_ref().map(|connecting| connecting.done.clone()).expect("the connect left its connect running");
            tokio::time::timeout(Duration::from_secs(30), done.wait_for(|done| *done)).await.expect("the connect ended").expect("the connect answered");
            assert_eq!(client_connections(&container).await, 1, "the broker's client connections before `close`");
            link.close().await.expect("the link closes");
            none_open(&container, "an untaken connection").await;
        }
    }
}
