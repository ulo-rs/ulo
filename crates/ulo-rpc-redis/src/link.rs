use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use redis::aio::{ConnectionManager, ConnectionManagerConfig, PubSubSink, PubSubStream};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use ulo::{AppHandle, BoxError, BoxFuture, Cut, Permanent, Runtime, RuntimeShutDown, Timer};
use ulo_runtime_tokio::Tokio;
use ulo_rpc::link::{Inbound, TaskPanics};
use ulo_rpc::{
    Ack, CallHeaders, CallerGone, Capabilities, Codec, ConnectTimedOut, Delivery, DeliveryMode, ErrorBody, Frame, Link, NoDestination, Ordering as Order,
    Outbound, Pattern, ReplyPath, ReplyTo, Subscription,
};
use ulo_transport::sync::ordered;
use ulo_transport::{Details, ErrorKind};

/// The reserved header a `req` or `open` frame carries in its `h`: the caller's reply channel.
/// Redis Pub/Sub has no reply address of its own, so the whole frame carries it, and the server
/// removes it before the call's headers reach a handler.
const REPLY: &str = "ulo-reply";

/// The channel every server subscribes to beside its patterns, carrying `in`, `in_end` and
/// `cancel` frames. A server acts on the ones whose `id` names a call it holds, so a drained
/// server that unsubscribed its patterns still receives the items of a streamed request it holds.
const CONTROL: &str = "ulo:rpc:control";

/// Frames queued for one side's writer ahead of the next send's wait: each send is queued at its call and waits until it is
/// among this many the writer has not taken.
const WRITE_QUEUE: usize = 64;

/// How long a server's `listen` and a client's connect wait for Redis, unless
/// [`Redis::connect_within`] says otherwise.
const CONNECT_WITHIN: Duration = Duration::from_secs(30);

/// How far past `connect_within` the redis client's own bound on a connection attempt is set: the
/// link's bound starts before the attempt does, so set equal they would end in the same instant
/// and either error could be the one reported.
const LIBRARY_PAST: Duration = Duration::from_secs(1);

/// The publisher's connection manager under the link's bound: one attempt, bounded `within` and a
/// second, so a connect `connect_within` cuts fails `ConnectTimedOut`, and a refused connection
/// fails at once, as on NATS and RabbitMQ. A reconnect after a lost connection is bounded the same
/// way.
fn manager_config(within: Duration) -> ConnectionManagerConfig {
    ConnectionManagerConfig::new().set_connection_timeout(Some(within.saturating_add(LIBRARY_PAST))).set_number_of_retries(0)
}

/// The Redis link.
///
/// Each side publishes through one writer task, fed in order by every send on it, so the frames
/// a side sends reach Redis in the order they were sent: a request's `in` items before its
/// `in_end`, and a `cancel` after the request it names. One publisher connection and one Pub/Sub
/// connection keep that order to the server, the control channel included.
///
/// The link's connections and tasks live on the tokio runtime it holds, the one
/// [`with_handle`](Self::with_handle) names or the one current where it was built, or else the one
/// current at its first use, which it keeps, so its futures and streams may be polled on any
/// executor or on a plain thread. A link that finds no runtime either way refuses in `usable`, so a
/// client is refused where it takes the link and a server's `listen()` fails, and in `connect`.
///
/// A link dropped without `close`, as a server's is when its app drops before the close step,
/// aborts the tasks reading its Pub/Sub connections and its writers, so its connections close.
///
/// A panic in one of the link's tasks, a Pub/Sub reader or a writer, ends a server as a transport
/// failure, the app's shutdown outcome naming the link and the task and holding the panic redacted
/// with the app's secrets; on a client it fails the calls waiting on the connection `Unavailable`
/// holding the panic, and the next call connects again ([`TaskPanics`]).
///
/// A server's `listen` and a client's connect wait for Redis at most
/// [`connect_within`](Self::connect_within), 30 s unset, and a wait that runs out fails with
/// [`ConnectTimedOut`].
///
/// The link reads two things off the receiver count a `PUBLISH` answers. A request or streamed
/// request that no subscriber receives fails the call `Unavailable` with
/// `reason: "no_destination"`. A reply that no subscriber receives means its caller is gone: a
/// client subscribes a reply channel of its own on each connection, never subscribes it again once
/// that connection's Pub/Sub lane ends, and fails the calls waiting there `Unavailable`. The
/// reply's send fails with [`CallerGone`], which the server reads as `Disconnected`, and the server
/// is delivered a `cancel` with no reply path for every call it still holds of that caller, the
/// failed reply's own call among them when that reply was not its last, whose replies fail the
/// same way (`ulo_rpc::Link`, "A lost caller").
///
/// Both readings hold where the server and the client reach one Redis node. The count covers the
/// subscribers connected to the node the publishing connection reached, while the message itself
/// reaches subscribers on every node of a Redis Cluster and on every replica. A server and a client
/// reaching different nodes, across a Cluster's nodes, through a replica read or after a failover
/// behind one address moved either connection, would see a delivered request answered
/// `no_destination` and a waiting caller's calls cancelled.
pub struct Redis {
    pub(crate) url: String,
    pub(crate) codec: Codec,
    pub(crate) runtime: OnceLock<Tokio>,
    pub(crate) connect_within: Duration,
    /// The app's clock, from `prepare`, which times a server's `listen`; a server listening without
    /// one times it on the link's runtime. Asserted unwind-safe, as `app_runtime` is: it is only
    /// waited on.
    pub(crate) timer: AssertUnwindSafe<Option<Arc<dyn Timer>>>,
    /// The app's runtime, read by `prepare`, which redacts a server task's panic with the app's
    /// secrets when it is logged. Asserted unwind-safe, so the link stays `UnwindSafe`: it is
    /// only spawned on.
    pub(crate) app_runtime: AssertUnwindSafe<Option<Arc<dyn Runtime>>>,
    pub(crate) state: Mutex<State>,
    /// The task [`Redis::panic_in`] names, and what it panics with.
    #[cfg(feature = "conformance-probe")]
    pub(crate) planted: Option<ulo_rpc::link::PlantedPanic>,
    /// The link's watched tasks whose futures live, read through [`Redis::live_tasks`].
    #[cfg(feature = "conformance-probe")]
    pub(crate) live_tasks: Arc<std::sync::atomic::AtomicUsize>,
}

/// Each side with its Pub/Sub reader and its writer.
#[derive(Default)]
pub(crate) struct State {
    server: Option<(Arc<ServerSide>, Tasks)>,
    client: Option<(Arc<ClientSide>, Tasks)>,
}

/// A side's two tasks.
pub(crate) struct Tasks {
    reader: AbortHandle,
    writer: AbortHandle,
}

/// A link dropped without `close` aborts the Pub/Sub readers `close` would have aborted, and the
/// writers `close` lets finish: an `AbortHandle` dropped leaves its task running, and a reader
/// holds its side, so the Pub/Sub connection, the side's writer and its publisher connection would
/// stay until the process ends.
impl Drop for State {
    fn drop(&mut self) {
        let sides = [self.server.as_ref().map(|(_, tasks)| tasks), self.client.as_ref().map(|(_, tasks)| tasks)];
        for tasks in sides.into_iter().flatten() {
            tasks.reader.abort();
            tasks.writer.abort();
        }
    }
}

impl Redis {
    /// The link on `url`, `redis://host:6379` or `rediss://host:6380`, connected lazily.
    /// `rediss://` needs the crate's `tls` feature. A url that does not parse, `rediss://` without
    /// that feature among them, is refused where the link is taken: by a server's `prepare`,
    /// failing `bind`, and by `RpcClient::new` as `UnusableLink`, or `RpcClientModule` failing the
    /// app's `connect`.
    pub fn url(url: impl Into<String>) -> Self {
        Redis {
            url: url.into(),
            codec: Codec::Json,
            runtime: Tokio::try_current().map(OnceLock::from).unwrap_or_default(),
            connect_within: CONNECT_WITHIN,
            timer: AssertUnwindSafe(None),
            app_runtime: AssertUnwindSafe(None),
            state: Mutex::new(State::default()),
            #[cfg(feature = "conformance-probe")]
            planted: None,
            #[cfg(feature = "conformance-probe")]
            live_tasks: Arc::default(),
        }
    }

    /// Makes the link's task `planted` names, `Pub/Sub reader` or `writer`, panic once
    /// `planted` fires. For the link's own tests, under the `conformance-probe` feature.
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
        let panics = TaskPanics::new("Redis", runtime);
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

    /// The tokio runtime the link's connections and tasks run on, in place of the one current where
    /// it was built or at its first use.
    pub fn with_handle(mut self, handle: Handle) -> Self {
        self.runtime = OnceLock::from(Tokio::from_handle(handle));
        self
    }

    /// How long the link waits for Redis to take its connections, 30 seconds by default: a
    /// server's `listen`, its publisher connection and its Pub/Sub connection with every channel
    /// subscribed, and a client's connect, its publisher connection and its reply channel's
    /// subscription. The link sets the redis client's own bound on its publisher connection one
    /// second past this one, with no retry, so against a server that accepts the connection and
    /// never answers this bound is the one that ends the wait, and a refused connection fails at
    /// once; a reconnect after a lost connection is bounded the same way. A wait that runs out
    /// fails with [`ConnectTimedOut`], which a server's `listen` returns as `Bind` and `RpcClient`
    /// answers `Unavailable` with `reason: "connect_timed_out"`; the connections are dropped with
    /// the wait, so nothing of them remains. A server's wait is timed on the app's `Timer`, which
    /// `prepare` reads, or on the link's runtime when it listens with none, and a client's on the
    /// runtime its client was built on, the app's inside an app; a clock whose runtime has shut down fails `listen` as `Permanent` `RuntimeShutDown` and
    /// a call `Unavailable` with `reason: "runtime_shut_down"`. A zero bound is refused in
    /// `usable`, so in a server's `prepare` and where a client takes the link.
    pub fn connect_within(mut self, bound: Duration) -> Self {
        self.connect_within = bound;
        self
    }

    fn runtime(&self) -> Result<Tokio, BoxError> {
        if let Some(runtime) = self.runtime.get() {
            return Ok(runtime.clone());
        }
        let current = Tokio::try_current().ok_or(NO_RUNTIME)?;
        Ok(self.runtime.get_or_init(|| current).clone())
    }

    /// What a `ConnectTimedOut` names the server by: the url's host and port, never its
    /// credentials.
    fn timed_out(&self, client: &redis::Client) -> ConnectTimedOut {
        ConnectTimedOut::new(self.connect_within, client.get_connection_info().addr().to_string(), "Redis")
    }
}

/// Pub/Sub has no consumer group: a `PUBLISH` reaches every connection subscribed to the channel.
const FAN_OUT: &str = "Redis Pub/Sub delivers a request, and an event, to every server instance subscribed to its pattern's channel";

const NO_RUNTIME: &str = "the Redis link has no tokio runtime: build it inside one, or give it one with `.with_handle(..)`";

impl Link for Redis {
    const NAME: &'static str = "redis";

    fn endpoint(&self) -> Option<String> {
        Some(ulo::secrets::setting_url(&self.url))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::new(DeliveryMode::FanOut)
            .codec(self.codec)
            .ordering(Order::PerChannel)
            .without_native_backpressure(
                "Redis Pub/Sub pushes each message to its subscriber as it is published, so the link holds no request over the server's bound, which the server refuses",
            )
            .without_unserved_hold("Redis Pub/Sub keeps no message: a request published while no instance subscribes reaches no one")
            .without_durable_replies("Redis Pub/Sub keeps no message for a subscriber whose connection is down, so a reply published meanwhile is gone")
            .without_single_delivery(FAN_OUT)
    }

    fn usable(&self) -> Result<(), BoxError> {
        self.runtime()?.require_io()?;
        if self.connect_within.is_zero() {
            return Err("the Redis link's `connect_within` is zero, so no connection to Redis could be made within it".into());
        }
        client(&self.url)?;
        Ok(())
    }

    async fn prepare(&mut self, app: &AppHandle) -> Result<(), BoxError> {
        self.app_runtime = AssertUnwindSafe(app.runtime().cloned());
        self.timer = AssertUnwindSafe(app.timer().cloned());
        // `listen` binds on the link's runtime: one that has shut down, or has no IO driver, is
        // refused here, before the configuration and before any server binds. The shutdown is
        // asked first, since a runtime that has shut down answers nothing about its driver.
        let runtime = self.runtime()?;
        runtime.run(async {}).await.map_err(Permanent::new)?;
        runtime.require_io().map_err(Permanent::new)?;
        self.usable()?;
        client(&self.url)?;
        Ok(())
    }

    /// Every pattern's channel is subscribed alike: Pub/Sub delivers each message to every
    /// subscriber, which is [`Instances::Every`](ulo_rpc::Instances::Every), and an
    /// [`Instances::One`](ulo_rpc::Instances::One) pattern reaches every instance too, as the
    /// capabilities declare (`without_single_delivery`).
    async fn listen(&self, subscriptions: &[Subscription]) -> Result<Inbound, BoxError> {
        let runtime = self.runtime()?;
        let timer = self.timer.0.clone().unwrap_or_else(|| Arc::new(runtime.clone()));
        let client = client(&self.url)?;
        let timed_out = self.timed_out(&client);
        let patterns: Vec<String> = subscriptions.iter().map(|subscription| subscription.pattern.as_str().to_owned()).collect();
        let connecting = {
            let (client, channels, config) = (client.clone(), server_channels(&patterns, true), manager_config(self.connect_within));
            runtime.run(async move {
                let publisher = ConnectionManager::new_with_config(client.clone(), config).await?;
                // Subscribed before `listen` returns, so a failure leaves nothing subscribed
                // and the first call after `bind` finds the server listening.
                let (sink, stream) = subscribe(&client, &channels).await?;
                Ok::<_, BoxError>((publisher, sink, stream))
            })
        };
        // Dropped at the bound, the connect's task is aborted and its connections with it.
        let (publisher, sink, stream) = match ulo::timeout(&*timer, timed_out.within(), connecting).await {
            Ok(connected) => connected.map_err(Permanent::new)??,
            Err(Cut::Expired) => return Err(timed_out.into()),
            Err(Cut::Refused(refused)) => return Err(Permanent::new(RuntimeShutDown::new(refused)).into()),
        };

        let (phase, _) = watch::channel(Phase::Serving);
        let (deliveries, inbound) = mpsc::unbounded_channel();
        // The sender lives in the side, which the link's state holds, so neither task feeds the
        // stream: a panic in either is raised through its next poll.
        let panics = self.panics(self.app_runtime.0.clone().unwrap_or_else(|| Arc::new(runtime.clone())));
        let inbound = panics.guard(receiver_stream(inbound));
        let (writes, queued) = ordered::channel(WRITE_QUEUE);
        let writer = runtime.handle().spawn(panics.watch("writer", server_writer(publisher, queued))).abort_handle();
        let side = Arc::new(ServerSide {
            client,
            writes,
            codec: self.codec,
            runtime: runtime.clone(),
            connect_within: self.connect_within,
            patterns,
            sink: Mutex::new(Some(sink)),
            calls: Arc::new(Calls::new()),
            phase,
            deliveries: Mutex::new(Some(deliveries)),
        });
        let reader = runtime.handle().spawn(panics.watch("Pub/Sub reader", server_lane(Arc::clone(&side), stream))).abort_handle();
        lock(&self.state).server = Some((side, Tasks { reader, writer }));
        Ok(inbound)
    }

    async fn connect(&self, client_runtime: &Arc<dyn Runtime>) -> Result<Outbound, BoxError> {
        let runtime = self.runtime()?;
        let client = client(&self.url)?;
        let timed_out = self.timed_out(&client);
        let channel = format!("ulo:rpc:reply:{}", uuid::Uuid::new_v4().simple());
        let connecting = {
            let (channel, config) = (channel.clone(), manager_config(self.connect_within));
            runtime.run(async move {
                let publisher = ConnectionManager::new_with_config(client.clone(), config).await?;
                let (sink, stream) = subscribe(&client, std::slice::from_ref(&channel)).await?;
                Ok::<_, BoxError>((publisher, sink, stream))
            })
        };
        // The clock of the runtime the client was handed, the app's inside an app.
        let (publisher, sink, stream) = match ulo::timeout(&**client_runtime, timed_out.within(), connecting).await {
            Ok(connected) => connected??,
            Err(Cut::Expired) => return Err(timed_out.into()),
            Err(Cut::Refused(refused)) => return Err(RuntimeShutDown::new(refused).into()),
        };
        let side = Arc::new(ClientSide {
            publisher: Mutex::new(Some(publisher)),
            codec: self.codec,
            channel,
            // Each call's wire id is this base plus its id, so two callers counting from zero do
            // not collide on the servers' control channel, and a reply's id gives back the call's.
            base: uuid::Uuid::new_v4().as_u64_pair().0,
        });
        let (frames, replies) = mpsc::unbounded_channel();
        let panics = self.panics(Arc::clone(client_runtime));
        let replies = panics.guard(receiver_stream(replies));
        let explaining = panics.clone();
        let reader = runtime.handle().spawn(panics.watch_feeder("Pub/Sub reader", client_lane(Arc::clone(&side), sink, stream, frames))).abort_handle();
        let (writes, queued) = ordered::channel(WRITE_QUEUE);
        let writer = runtime.handle().spawn(panics.watch("writer", client_writer(Arc::clone(&side), queued))).abort_handle();
        lock(&self.state).client = Some((side, Tasks { reader, writer }));

        Ok(Outbound {
            // Queued at the call, so frames are published in the order their sends were called.
            send: Box::new(move |pattern: Pattern, frame: Frame, _reply_to: Option<ReplyTo>| -> BoxFuture<'static, Result<(), BoxError>> {
                let (answer, answered) = oneshot::channel();
                let room = writes.send(Outgoing { pattern, frame, answer });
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
            replies,
        })
    }

    async fn drain(&self) {
        let server = lock(&self.state).server.as_ref().map(|(side, _)| Arc::clone(side));
        let Some(side) = server else { return };
        side.phase.send_replace(Phase::Draining);
        let sink = lock(&side.sink).clone();
        if let Some(mut sink) = sink
            && !side.patterns.is_empty()
        {
            let patterns = side.patterns.clone();
            let unsubscribed = side.runtime.run(async move { sink.unsubscribe(&patterns).await.map_err(BoxError::from) }).await;
            if let Err(error) = unsubscribed.unwrap_or_else(|stopped| Err(stopped.into())) {
                tracing::warn!(%error, "the Redis link could not unsubscribe its patterns");
            }
        }
        // The side is held weakly: its drop clears the table this waits on, and a watcher holding
        // it would keep it and the table after the link's drop.
        let (mut count, watched) = (side.calls.count.subscribe(), Arc::downgrade(&side));
        side.runtime.handle().spawn(async move {
            while count.wait_for(|held| *held == 0).await.is_ok() {
                let Some(side) = watched.upgrade() else { return };
                if side.end_if_idle() {
                    return;
                }
            }
        });
    }

    async fn close(&self) -> Result<(), BoxError> {
        let (server, client) = {
            let mut state = lock(&self.state);
            (state.server.take(), state.client.take())
        };
        // Each writer is left to publish what is queued, and ends with its queue.
        if let Some((side, tasks)) = server {
            side.phase.send_replace(Phase::Closed);
            // Taken before the table is cleared, so no call is held once it is.
            lock(&side.deliveries).take();
            side.calls.clear();
            lock(&side.sink).take();
            tasks.reader.abort();
        }
        if let Some((side, tasks)) = client {
            // The `RpcClient` keeps the connection's send half until its next call replaces it,
            // so the publisher is taken out of it here, closing its connection.
            lock(&side.publisher).take();
            tasks.reader.abort();
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Serving,
    Draining,
    Closed,
}

fn client(url: &str) -> Result<redis::Client, BoxError> {
    redis::Client::open(url).map_err(|error| format!("the Redis link's url does not parse: {error}").into())
}

/// A Pub/Sub connection subscribed to `channels`.
async fn subscribe(client: &redis::Client, channels: &[String]) -> Result<(PubSubSink, PubSubStream), BoxError> {
    let (mut sink, stream) = client.get_async_pubsub().await?.split();
    if !channels.is_empty() {
        sink.subscribe(channels).await?;
    }
    Ok((sink, stream))
}

/// [`subscribe`] under the link's `connect_within`: a Redis that accepts the connection and does
/// not answer fails the attempt where the lane would otherwise wait on it for good.
async fn subscribe_within(client: &redis::Client, channels: &[String], within: Duration) -> Result<(PubSubSink, PubSubStream), BoxError> {
    match tokio::time::timeout(within, subscribe(client, channels)).await {
        Ok(subscribed) => subscribed,
        Err(_) => Err(format!("Redis did not answer within `connect_within`, {within:?}").into()),
    }
}

/// Reads the server's Pub/Sub connection until the link closes, which aborts it. Redis Pub/Sub
/// has no recovery of its own: when the connection drops the stream ends, and this reconnects
/// and subscribes again, the patterns only while serving.
async fn server_lane(side: Arc<ServerSide>, mut stream: PubSubStream) {
    loop {
        while let Some(message) = stream.next().await {
            let channel = message.get_channel_name().to_owned();
            side.on_message(&channel, message.get_payload_bytes()).await;
        }
        if *side.phase.borrow() == Phase::Closed {
            return;
        }
        tracing::warn!("the Redis link lost its Pub/Sub connection; reconnecting");
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let serving = *side.phase.borrow() == Phase::Serving;
            match subscribe_within(&side.client, &server_channels(&side.patterns, serving), side.connect_within).await {
                Ok((sink, next)) => {
                    *lock(&side.sink) = Some(sink);
                    stream = next;
                    break;
                }
                Err(error) => tracing::debug!(%error, "the Redis link could not reconnect yet"),
            }
        }
    }
}

/// The channels a server subscribes to: its patterns while serving, the control channel always.
fn server_channels(patterns: &[String], serving: bool) -> Vec<String> {
    let mut channels = if serving { patterns.to_vec() } else { Vec::new() };
    channels.push(CONTROL.to_owned());
    channels
}

const CLOSED: &str = "the Redis link's client is closed";

/// One frame for the client's writer, its outcome answered on `answer`.
struct Outgoing {
    pattern: Pattern,
    frame: Frame,
    answer: oneshot::Sender<Result<(), BoxError>>,
}

/// Publishes the client's frames one after another, in the order they were queued, until the
/// connection's send half is dropped.
async fn client_writer(side: Arc<ClientSide>, mut queued: ordered::Receiver<Outgoing>) {
    while let Some(Outgoing { pattern, frame, answer }) = queued.recv().await {
        let _ = answer.send(side.send(pattern, frame).await);
    }
}

/// One message for the server's writer: the channel, the encoded frame, and where the outcome goes,
/// the number of subscribers that received it.
struct Publish {
    channel: String,
    bytes: Bytes,
    answer: oneshot::Sender<Result<usize, BoxError>>,
}

/// Publishes the server's replies and refusals one after another, in the order they were queued,
/// until every sender is gone.
async fn server_writer(mut publisher: ConnectionManager, mut queued: ordered::Receiver<Publish>) {
    while let Some(Publish { channel, bytes, answer }) = queued.recv().await {
        let _ = answer.send(publish(&mut publisher, &channel, &bytes).await);
    }
}

/// Queues one message on the server's writer at the call and answers a wait for it to be
/// published, with the number of subscribers that received it.
fn write(writes: &ordered::Sender<Publish>, channel: String, bytes: Bytes) -> impl Future<Output = Result<usize, BoxError>> + Send + 'static {
    let (answer, answered) = oneshot::channel();
    let room = writes.send(Publish { channel, bytes, answer });
    async move {
        let gone = || BoxError::from("the Redis link's server side is closed");
        room.await.map_err(|_| gone())?;
        answered.await.map_err(|_| gone())?
    }
}

/// The server side of a bound link: the writer replies go through, the Pub/Sub sink the drain
/// unsubscribes on, and the calls it holds.
struct ServerSide {
    client: redis::Client,
    /// The server's writer, which every reply and refusal is published through.
    writes: ordered::Sender<Publish>,
    codec: Codec,
    /// The link's runtime, which the drain runs on.
    runtime: Tokio,
    /// The link's `connect_within`, which bounds each attempt to reconnect the Pub/Sub connection.
    connect_within: Duration,
    patterns: Vec<String>,
    sink: Mutex<Option<PubSubSink>>,
    calls: Arc<Calls>,
    phase: watch::Sender<Phase>,
    /// Taken once draining holds no call, or at close, which ends the inbound stream. Its lock is
    /// held while a call is held and handed over, and while the drain's watcher checks that no
    /// call is held and takes it, so the stream never ends between the two.
    deliveries: Mutex<Option<mpsc::UnboundedSender<Delivery>>>,
}

/// A held call's reply path holds the table it is held in and the writer's queue, so a side
/// dropped with calls held, its link dropped without `close`, would keep them, the writer and its
/// publisher connection.
impl Drop for ServerSide {
    fn drop(&mut self) {
        self.calls.clear();
    }
}

impl ServerSide {
    /// Ends the inbound stream if no call is held, answering whether it has ended.
    fn end_if_idle(&self) -> bool {
        let mut deliveries = lock(&self.deliveries);
        if !self.calls.is_empty() {
            return false;
        }
        deliveries.take();
        true
    }

    async fn on_message(self: &Arc<Self>, channel: &str, payload: &[u8]) {
        let frame = match self.codec.decode_frame(payload) {
            Ok(frame) => frame,
            Err(error) => {
                tracing::warn!(%error, channel, "the Redis link dropped a message that does not decode");
                return;
            }
        };
        if let Some((wire, reply)) = self.accept(channel, frame) {
            self.refuse(wire, &reply, channel).await;
        }
    }

    /// Hands `frame` to the server while the inbound stream takes it. A request or streamed
    /// request it no longer takes comes back as its wire id and reply channel, to be refused.
    fn accept(self: &Arc<Self>, channel: &str, frame: Frame) -> Option<(u64, String)> {
        let deliveries = lock(&self.deliveries);
        if channel == CONTROL {
            let sender = deliveries.as_ref()?;
            let delivery = match frame {
                Frame::In { id, data, .. } => self.calls.get(&id.to_string()).map(|(local, path)| (Frame::input(local, data), path)),
                Frame::InEnd { id, .. } => self.calls.get(&id.to_string()).map(|(local, path)| (Frame::in_end(local), path)),
                Frame::Cancel { id, .. } => self.calls.release(&id.to_string()).map(|(local, path)| (Frame::cancel(local), path)),
                _ => None,
            };
            if let Some((frame, path)) = delivery {
                let _ = sender.send(Delivery { frame, reply: Some(path), ack: Ack::none() });
            }
            return None;
        }
        match frame {
            Frame::Evt { headers, data, .. } => {
                if let Some(sender) = deliveries.as_ref() {
                    let frame = Frame::evt(channel, headers, data);
                    let _ = sender.send(Delivery { frame, reply: None, ack: Ack::none() });
                }
                None
            }
            Frame::Req { id, headers, data, .. } => {
                let (headers, reply) = split_reply(headers);
                let Some(reply) = reply else {
                    tracing::warn!(channel, "the Redis link dropped a request naming no reply channel");
                    return None;
                };
                let Some(sender) = deliveries.as_ref() else { return Some((id, reply)) };
                let (local, path) = self.hold(id, reply.clone());
                let frame = Frame::req(local, channel, headers, data);
                if sender.send(Delivery { frame, reply: Some(path), ack: Ack::none() }).is_ok() {
                    return None;
                }
                self.calls.release(&id.to_string());
                Some((id, reply))
            }
            Frame::Open { id, headers, .. } => {
                let (headers, reply) = split_reply(headers);
                let Some(reply) = reply else {
                    tracing::warn!(channel, "the Redis link dropped a streamed request naming no reply channel");
                    return None;
                };
                let Some(sender) = deliveries.as_ref() else { return Some((id, reply)) };
                let (local, path) = self.hold(id, reply.clone());
                let frame = Frame::open(local, channel, headers);
                if sender.send(Delivery { frame, reply: Some(path), ack: Ack::none() }).is_ok() {
                    return None;
                }
                self.calls.release(&id.to_string());
                Some((id, reply))
            }
            other => {
                tracing::warn!(channel, kind = other.kind(), "the Redis link dropped a frame a pattern's channel does not carry");
                None
            }
        }
    }

    /// Answers a request or streamed request that arrived once the inbound stream ended `err` of
    /// kind `unavailable`, as the server answers one during the drain. Redis delivers what it
    /// published before processing the drain's UNSUBSCRIBE, and the server lane may read it after
    /// the stream ended; dropping it would leave the caller to its own `Timeout`.
    async fn refuse(&self, wire: u64, reply: &str, channel: &str) {
        let error = ErrorBody::new(ErrorKind::Unavailable, ulo_transport::SHUTDOWN_MESSAGE, Details::new());
        let refused = match self.codec.encode_frame(&Frame::err(wire, error)) {
            Ok(bytes) => write(&self.writes, reply.to_owned(), bytes).await.map(drop),
            Err(error) => Err(BoxError::from(error)),
        };
        if let Err(error) = refused {
            tracing::warn!(%error, channel, "the Redis link could not refuse a request that arrived after the drain");
        }
    }

    /// Holds a call under its wire id, the key its control frames carry. Each reply goes out
    /// under that id, from which the caller recovers its own.
    ///
    /// A reply that reaches no subscriber fails with [`CallerGone`]: the caller's reply channel is
    /// unique to one client connection and subscribed only while that connection's Pub/Sub lane
    /// reads, so no subscriber means the caller left, and the link delivers `cancel` for every
    /// call it still holds naming that channel ([`lost`](Self::lost)), this one among them when
    /// the failed reply was not its last. A later reply to one of them reaches no subscriber either
    /// and fails the same way.
    fn hold(self: &Arc<Self>, wire: u64, reply: String) -> (u64, ReplyPath) {
        let writes = self.writes.clone();
        let codec = self.codec;
        let calls = Arc::clone(&self.calls);
        // Weak: the side holds this path through its table.
        let side = Arc::downgrade(self);
        let key = wire.to_string();
        let released = key.clone();
        let channel = reply.clone();
        // Queued at the call, so replies are published in the order their sends were called.
        let path = ReplyPath::new(move |frame: Frame| -> BoxFuture<'static, Result<(), BoxError>> {
            if is_terminal(&frame) {
                calls.release(&released);
            }
            let written = codec.encode_frame(&with_id(frame, wire)).map(|bytes| write(&writes, channel.clone(), bytes));
            let (side, channel) = (side.clone(), channel.clone());
            Box::pin(async move {
                if written?.await? > 0 {
                    return Ok(());
                }
                if let Some(side) = side.upgrade() {
                    side.lost(&channel);
                }
                Err(CallerGone::new("no connection subscribes to the caller's Redis reply channel").into())
            })
        });
        let local = self.calls.hold(key, path.clone(), reply);
        (local, path)
    }

    /// The caller whose reply channel is `channel` is gone: every call held naming it is let go,
    /// and the server is delivered a `cancel` with no reply path for each, which it reads as
    /// `Disconnected`. Under the lock that ends the inbound stream, so the drain cannot end it
    /// between the two.
    fn lost(&self, channel: &str) {
        let deliveries = lock(&self.deliveries);
        for local in self.calls.release_replying_to(channel) {
            if let Some(sender) = deliveries.as_ref() {
                let _ = sender.send(Delivery { frame: Frame::cancel(local), reply: None, ack: Ack::none() });
            }
        }
    }
}

/// The calls a server holds, by the wire id their control frames carry, each with its local id,
/// its reply path and its caller's reply channel. The local id is this link's own, unique across
/// every caller.
struct Calls {
    next: AtomicU64,
    held: Mutex<HashMap<String, Held>>,
    count: watch::Sender<usize>,
}

struct Held {
    local: u64,
    path: ReplyPath,
    reply: String,
}

impl Calls {
    fn new() -> Self {
        Calls { next: AtomicU64::new(1), held: Mutex::new(HashMap::new()), count: watch::channel(0).0 }
    }

    fn hold(&self, key: String, path: ReplyPath, reply: String) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut held = lock(&self.held);
        held.insert(key, Held { local: id, path, reply });
        self.count.send_replace(held.len());
        id
    }

    fn get(&self, key: &str) -> Option<(u64, ReplyPath)> {
        lock(&self.held).get(key).map(|call| (call.local, call.path.clone()))
    }

    fn is_empty(&self) -> bool {
        lock(&self.held).is_empty()
    }

    fn release(&self, key: &str) -> Option<(u64, ReplyPath)> {
        let mut held = lock(&self.held);
        let call = held.remove(key);
        self.count.send_replace(held.len());
        call.map(|call| (call.local, call.path))
    }

    /// Lets go of every call whose caller's reply channel is `channel`, answering their local ids.
    fn release_replying_to(&self, channel: &str) -> Vec<u64> {
        let mut held = lock(&self.held);
        let mut released = Vec::new();
        held.retain(|_, call| {
            let gone = call.reply == channel;
            if gone {
                released.push(call.local);
            }
            !gone
        });
        self.count.send_replace(held.len());
        released
    }

    /// Drops every held path, each of which holds this table through its closure.
    fn clear(&self) {
        lock(&self.held).clear();
        self.count.send_replace(0);
    }
}

/// The client side: one reply channel for every reply. Every server subscribed to a pattern
/// answers, so a reply may arrive twice; `RpcClient` drops the second.
struct ClientSide {
    /// `None` once the link has closed.
    publisher: Mutex<Option<ConnectionManager>>,
    codec: Codec,
    channel: String,
    base: u64,
}

impl ClientSide {
    async fn send(&self, pattern: Pattern, frame: Frame) -> Result<(), BoxError> {
        let mut publisher = lock(&self.publisher).clone().ok_or(CLOSED)?;
        match frame {
            Frame::Req { id, pattern: named, headers, data, .. } => {
                let frame = Frame::req(self.wire(id), named, self.with_reply(headers), data);
                self.request(&mut publisher, &pattern, &frame).await
            }
            Frame::Open { id, pattern: named, headers, .. } => {
                let frame = Frame::open(self.wire(id), named, self.with_reply(headers));
                self.request(&mut publisher, &pattern, &frame).await
            }
            evt @ Frame::Evt { .. } => {
                publish(&mut publisher, pattern.as_str(), &self.codec.encode_frame(&evt)?).await?;
                Ok(())
            }
            Frame::In { id, data, .. } => self.control(&mut publisher, &Frame::input(self.wire(id), data)).await,
            Frame::InEnd { id, .. } => self.control(&mut publisher, &Frame::in_end(self.wire(id))).await,
            Frame::Cancel { id, .. } => self.control(&mut publisher, &Frame::cancel(self.wire(id))).await,
            other => Err(format!("a client does not send a `{}` frame", other.kind()).into()),
        }
    }

    fn wire(&self, id: u64) -> u64 {
        self.base.wrapping_add(id)
    }

    fn with_reply(&self, mut headers: CallHeaders) -> CallHeaders {
        headers.insert(REPLY, self.channel.as_str());
        headers
    }

    /// The `PUBLISH` reply counts the subscribers that received the message; zero is the miss
    /// signal.
    async fn request(&self, publisher: &mut ConnectionManager, pattern: &Pattern, frame: &Frame) -> Result<(), BoxError> {
        let receivers = publish(publisher, pattern.as_str(), &self.codec.encode_frame(frame)?).await?;
        if receivers == 0 {
            return Err(Box::new(NoDestination::new(pattern.to_string())));
        }
        Ok(())
    }

    async fn control(&self, publisher: &mut ConnectionManager, frame: &Frame) -> Result<(), BoxError> {
        publish(publisher, CONTROL, &self.codec.encode_frame(frame)?).await?;
        Ok(())
    }
}

/// Reads the client's reply channel until the link closes, which aborts it, or the Pub/Sub
/// connection drops. A drop ends the reply lane: what was published to the channel while it was
/// down is gone, so `RpcClient` fails the calls waiting on it `Unavailable` and connects again for
/// the next.
async fn client_lane(side: Arc<ClientSide>, sink: PubSubSink, mut stream: PubSubStream, frames: mpsc::UnboundedSender<Frame>) {
    // Dropping the sink ends the subscription, so it lives as long as the stream it pairs with.
    let _sink = sink;
    while let Some(message) = stream.next().await {
        let frame = match side.codec.decode_frame(message.get_payload_bytes()) {
            Ok(frame) => frame,
            Err(error) => {
                tracing::warn!(%error, "the Redis link dropped a reply that does not decode");
                continue;
            }
        };
        let Some(wire) = frame.id() else { continue };
        if frames.send(with_id(frame, wire.wrapping_sub(side.base))).is_err() {
            return;
        }
    }
    tracing::warn!("the Redis link lost its reply subscription; the calls waiting on it fail");
}

/// One `PUBLISH`, answering how many subscribers received it. The `ConnectionManager` reconnects
/// after it finds its connection lost, but fails the command that found it, and the link does not
/// retry that one: a reply sent then is lost and its caller waits out its own timeout.
async fn publish(publisher: &mut ConnectionManager, channel: &str, bytes: &[u8]) -> Result<usize, BoxError> {
    Ok(redis::cmd("PUBLISH").arg(channel).arg(bytes).query_async::<usize>(publisher).await?)
}

/// The call's headers without the reserved reply channel, and the channel.
fn split_reply(headers: CallHeaders) -> (CallHeaders, Option<String>) {
    let mut kept = CallHeaders::new();
    let mut reply = None;
    for (name, value) in headers.iter() {
        if name == REPLY {
            reply.get_or_insert_with(|| value.to_owned());
        } else {
            kept.insert(name, value);
        }
    }
    (kept, reply)
}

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
    use super::*;

    /// A Redis that accepts the Pub/Sub connection and never answers fails the reconnect at
    /// `connect_within`, on a paused clock, so the bound is the only thing that ends the wait.
    /// Planted break: `subscribe_within` awaiting `subscribe` with no bound, which leaves the
    /// attempt pending past twice the bound and fails the test there.
    #[tokio::test(start_paused = true)]
    async fn a_pub_sub_reconnect_to_a_redis_that_never_answers_ends_at_connect_within() {
        let silent = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.expect("a loopback port");
        let port = silent.local_addr().expect("the listener's address").port();
        let held = tokio::spawn(async move {
            let mut accepted = Vec::new();
            while let Ok((stream, _)) = silent.accept().await {
                accepted.push(stream);
            }
        });
        let client = redis::Client::open(format!("redis://127.0.0.1:{port}")).expect("the url parses");
        let within = Duration::from_secs(7);
        let channels = ["a".to_owned()];
        let attempt = tokio::time::timeout(within * 2, subscribe_within(&client, &channels, within));
        let failed = attempt.await.expect("the attempt was still waiting on a silent Redis at twice `connect_within`").err().expect("a silent Redis subscribed");
        assert!(failed.to_string().contains("connect_within"), "{failed}");
        held.abort();
    }

    /// The server's shed log names the link by it as answered.
    #[test]
    fn the_endpoint_is_the_url_without_its_credentials() {
        for (url, expected) in [("redis://:pw@cache:6379/2?protocol=resp3", "redis://cache:6379/2"), ("rediss://u:p,w@cache:6380", "rediss://cache:6380"), ("redis://token?x@cache", "redis://[unreadable]")] {
            assert_eq!(Link::endpoint(&Redis::url(url)).as_deref(), Some(expected), "{url}");
        }
    }
}
