use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::Ipv6Addr;
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use rdkafka::admin::{AdminClient, AdminOptions, NewTopic, TopicReplication};
use rdkafka::client::{ClientContext, DefaultClientContext};
use rdkafka::config::ClientConfig;
use rdkafka::consumer::{BaseConsumer, CommitMode, Consumer, StreamConsumer};
use rdkafka::error::KafkaError;
use rdkafka::message::{Header, Headers, Message, OwnedHeaders, OwnedMessage};
use rdkafka::producer::{DeliveryResult, FutureProducer, FutureRecord, ProducerContext, ThreadedProducer};
use rdkafka::types::RDKafkaErrorCode;
use rdkafka::util::Timeout;
use rdkafka::{Offset, TopicPartitionList};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use ulo::{AppHandle, BoxError, BoxFuture, Cut, Permanent, Refused, Runtime, RuntimeShutDown, Secret, Timer};
use ulo_runtime_tokio::Tokio;
#[cfg(feature = "conformance-probe")]
use ulo_rpc::link::ClientProbe;
use ulo_rpc::link::{HoldUntil, Inbound, TaskPanics};
use ulo_rpc::{
    Ack, CallHeaders, Capabilities, Codec, ConnectTimedOut, Data, Delivery, DeliveryMode, Frame, FrameTooLarge, Instances, Link, NameInvalid, NameTooLong,
    NoDestination, NoTimer, Ordering as Order, Outbound, Pattern, ReplyPath, ReplyTo, Subscription,
};
use ulo_transport::sync::ordered;
use ulo_transport::Count;

/// The header naming a record's frame kind where the record alone does not tell it: `open` on a
/// pattern's topic, `in`, `in_end` and `cancel` on the control topic, `opened` on the reply topic.
/// A record on a pattern's topic without it is a `req` when it carries `ulo-reply-to` and an `evt`
/// when it does not.
const KIND: &str = "ulo-t";
const REPLY_TO: &str = "ulo-reply-to";
const CORRELATION: &str = "ulo-correlation-id";
const OPEN: &str = "open";
const OPENED: &str = "opened";
const IN: &str = "in";
const IN_END: &str = "in_end";
const CANCEL: &str = "cancel";

/// The topic every server instance reads from its end, outside the consumer group, so each sees
/// every control record and acts on the ones whose correlation id names a call it holds. A
/// streamed request's items and every `cancel` travel here: the group hands a pattern's partition
/// to one instance, and these have to reach the instance that took the call.
const CONTROL: &str = "ulo.rpc.control";

/// The producer's `message.max.bytes`, librdkafka's default, written out so the link can declare
/// it as its `max_frame`. A broker configured lower refuses with `MSG_SIZE_TOO_LARGE`, which the
/// link reports the same way.
const MAX_MESSAGE: u64 = 1_000_000;

/// How long librdkafka keeps trying to deliver one record, in place of its five-minute default.
/// Longer than [`PROPAGATION`], so a record to a topic the broker does not have fails as an
/// unknown topic, the miss signal, rather than racing the delivery timeout.
const DELIVERY_TIMEOUT: &str = "45000";

/// How long librdkafka holds a record for a topic whose metadata has not arrived before it fails
/// it as an unknown topic: its default, set so [`DELIVERY_TIMEOUT`] is measured against it.
const PROPAGATION: &str = "30000";

/// How long a record waits for room in librdkafka's queue before its produce fails.
const QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

/// Frames queued for one side's writer ahead of the next send's wait: each send is queued at its call and waits until it is
/// among this many the writer has not taken.
const WRITE_QUEUE: usize = 64;

/// How long a server's `listen` may take, unless [`Kafka::connect_within`] says otherwise.
const CONNECT_WITHIN: Duration = Duration::from_secs(30);

/// How often a server reads the partition count of each topic it reads every partition of, the
/// interval at which librdkafka refreshes its own metadata, `topic.metadata.refresh.interval.ms`.
const METADATA_REFRESH: Duration = Duration::from_secs(300);

/// The bound on each metadata and watermark read an own consumer's assignment makes.
const METADATA_TIMEOUT: Duration = Duration::from_secs(10);

/// The Kafka link: an RPC [`Server`](ulo_rpc::Server) or [`RpcClient`](ulo_rpc::RpcClient) over a
/// Kafka cluster, each pattern a topic.
///
/// Built with [`Kafka::brokers`] and configured with the builder methods below. The crate root
/// states how calls are delivered, what a caller sees when nothing handles a pattern, how a lost
/// broker is handled, and what the cluster needs.
///
/// ```
/// use std::time::Duration;
/// use ulo_rpc_kafka::Kafka;
///
/// let link = Kafka::brokers("kafka-1:9092,kafka-2:9092")
///     .group("billing")
///     .topic_partitions(6)
///     .replication_factor(3)
///     .connect_within(Duration::from_secs(60));
/// # drop(link);
/// ```
///
/// Each side produces through one writer task, fed in order by every send on it, so the records a
/// side sends are queued with librdkafka in the order they were sent: a request's `in` items
/// before its `in_end`, and a `cancel` after the request it names. A request's topic and the
/// control topic are separate, so the broker can still deliver a `cancel` ahead of its request.
///
/// The link's clients and tasks live on the tokio runtime it holds, the one
/// [`with_handle`](Self::with_handle) names or the one current where it was built, or else the one
/// current at its first use, which it keeps, so its futures and streams may be polled on any
/// executor or on a plain thread. A link that finds no runtime either way is refused where a client
/// takes it ([`RpcClient::new`](ulo_rpc::RpcClient::new) answers
/// [`UnusableLink`](ulo_rpc::UnusableLink)), and fails a server's `listen`.
///
/// A server's `listen` returns once every consumer of its own is assigned, so a control record or
/// an event declared `every_instance` produced after `listen` returns is read, and fails as `Bind`,
/// with [`ConnectTimedOut`], when it has not returned within
/// [`connect_within`](Self::connect_within).
///
/// A link dropped without `close`, as a server's is when its app drops before the close step,
/// aborts the tasks reading its consumers and its writers, so each consumer leaves its group and
/// its connections close, on a thread of its own as at `close`.
///
/// A panic in one of the link's tasks, a request lane, the control lane, a writer, the partition
/// watcher or the reply router, ends a server as a transport failure, the app's shutdown outcome
/// naming the link and the task and holding the panic redacted with the app's secrets; on a
/// client it fails the calls waiting on the connection `Unavailable` holding the panic, and the
/// next call connects again.
pub struct Kafka {
    pub(crate) brokers: String,
    pub(crate) runtime: OnceLock<Tokio>,
    pub(crate) group: Option<String>,
    pub(crate) reply_topic: Option<String>,
    pub(crate) codec: Codec,
    pub(crate) partitions: i32,
    pub(crate) replication: i32,
    pub(crate) connect_within: Duration,
    pub(crate) sasl: Option<Sasl>,
    /// Awaited immediately before the consumers of the server's own are assigned, the last step
    /// of `listen`, with the topics they are assigned, its error failing `listen`: [`no_hold`],
    /// which a test replaces with one that holds the assignment or refuses it.
    pub(crate) before_assign: fn(&[&str]) -> BoxFuture<'static, Result<(), BoxError>>,
    /// The root module's full type path, written by `prepare` when no `group` is set.
    pub(crate) default_group: Option<String>,
    /// The server's in-flight bound, from `Link::max_inflight`; `None` for no bound.
    pub(crate) max_inflight: Option<usize>,
    /// The app's clock, from `prepare`, which times the anchor's retries.
    pub(crate) timer: Option<Arc<dyn Timer>>,
    /// The client's producer, made in `connect` after its reply consumer: [`producer`], which a
    /// test replaces.
    pub(crate) client_producer: fn(&ClientConfig) -> Result<FutureProducer, BoxError>,
    /// The app's runtime, read by `prepare`, which redacts a server task's panic with the app's
    /// secrets when it is logged.
    pub(crate) app_runtime: Option<Arc<dyn Runtime>>,
    pub(crate) state: Mutex<State>,
    #[cfg(feature = "conformance-probe")]
    pub(crate) probe: Arc<ClientProbe>,
    /// The task [`Kafka::panic_in`] names, and what it panics with.
    #[cfg(feature = "conformance-probe")]
    pub(crate) planted: Option<ulo_rpc::link::PlantedPanic>,
    /// The link's watched tasks whose futures live, read through [`Kafka::live_tasks`].
    #[cfg(feature = "conformance-probe")]
    pub(crate) live_tasks: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Default)]
pub(crate) struct State {
    /// The server side and the tasks reading its consumers.
    server: Option<(Arc<ServerSide>, Vec<AbortHandle>)>,
    client: Option<Arc<ClientSide>>,
}

/// A link dropped without `close` aborts the tasks reading its consumers and its writers, which
/// `close` lets finish: an `AbortHandle` or a `JoinHandle` dropped leaves its task running, and
/// each holds its side, so its consumers stay in
/// their groups and its producers connected until the process ends. Each consumer is `Detached`,
/// so its drop runs on a thread of its own; the client's producer is dropped on one too, as
/// `close` drops it.
impl Drop for State {
    fn drop(&mut self) {
        if let Some((_, tasks)) = &self.server {
            tasks.iter().for_each(AbortHandle::abort);
        }
        if let Some(side) = &self.client {
            if let Some(routing) = lock(&side.routing).take() {
                routing.abort();
            }
            if let Some(writing) = lock(&side.writing).take() {
                writing.abort();
            }
            if let Some(producer) = lock(&side.producer).take() {
                drop(drop_detached(producer));
            }
        }
    }
}

impl Kafka {
    /// The link on `brokers`, a comma-separated list of `[scheme://]host:port` entries, connected
    /// lazily. The scheme is `plaintext`, the same as none, or `ssl`, which selects
    /// `security.protocol=SSL` and which the crate's `tls` feature compiles in; either is read in
    /// any case. The host is a DNS name of ASCII letters, digits, `-` and `_`, an IPv4 address,
    /// or an IPv6 address in brackets, `[::1]` or `[fe80::1%en0]`. The port is required, though
    /// librdkafka defaults it, and `host:port` with the port's leading zeros dropped is at most 255
    /// bytes, past which librdkafka cuts it. Space around an entry and an empty entry are ignored.
    ///
    /// Any other entry is refused where a client takes the link and by a server's `prepare`, and
    /// so is one holding `@`: a broker carries no credentials, which [`sasl`](Self::sasl) takes.
    /// `ssl://` entries mixed with plaintext ones are refused there too. Nothing connects here: the
    /// server side connects at `listen`, the client side on its first call.
    ///
    /// The runtime the link spawns on is the tokio runtime current here; built outside one, the
    /// link takes the runtime current at its first use, and [`with_handle`](Self::with_handle)
    /// names one for a link used outside every runtime.
    ///
    /// ```
    /// let link = ulo_rpc_kafka::Kafka::brokers("kafka-1:9092, kafka-2:9092");
    /// # drop(link);
    /// ```
    pub fn brokers(brokers: impl Into<String>) -> Self {
        Kafka {
            brokers: brokers.into(),
            runtime: Tokio::try_current().map(OnceLock::from).unwrap_or_default(),
            group: None,
            reply_topic: None,
            codec: Codec::Json,
            partitions: 1,
            replication: 1,
            connect_within: CONNECT_WITHIN,
            sasl: None,
            before_assign: no_hold,
            default_group: None,
            max_inflight: Count::Default.max_inflight(),
            timer: None,
            client_producer: producer,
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

    /// Names the brokers as the setting is reported, each entry keeping its scheme, which the
    /// list librdkafka takes drops.
    fn connect_timed_out(&self) -> ConnectTimedOut {
        ConnectTimedOut::new(self.connect_within, ulo::secrets::setting_url_list(&self.brokers), "Kafka")
    }

    /// The client side as the RPC conformance suite reads it. Built by the `conformance-probe`
    /// feature, which is for the conformance suite, not an application feature.
    #[doc(hidden)]
    #[cfg(feature = "conformance-probe")]
    pub fn probe(&self) -> &ClientProbe {
        &self.probe
    }

    /// Makes the link's task `planted` names, `request lane`, `control lane`, `writer`, `partition
    /// watcher` or `reply router`, panic once `planted` fires. For the link's own tests, under the
    /// `conformance-probe` feature.
    #[doc(hidden)]
    #[cfg(feature = "conformance-probe")]
    pub fn panic_in(mut self, planted: ulo_rpc::link::PlantedPanic) -> Self {
        self.planted = Some(planted);
        self
    }

    /// How many of the link's lanes, writers, reply routers, partition watchers and event loops
    /// have a future that has not yet dropped, on both sides. For the link's own tests, under the
    /// `conformance-probe` feature.
    #[doc(hidden)]
    #[cfg(feature = "conformance-probe")]
    pub fn live_tasks(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        Arc::clone(&self.live_tasks)
    }

    /// Where one side's tasks report a panic: redacted on `runtime` when it is logged.
    fn panics(&self, runtime: Arc<dyn Runtime>) -> TaskPanics {
        let panics = TaskPanics::new("Kafka", runtime);
        #[cfg(feature = "conformance-probe")]
        panics.plant(self.planted.clone());
        #[cfg(feature = "conformance-probe")]
        panics.count_into(Arc::clone(&self.live_tasks));
        panics
    }

    /// The consumer group server instances share, in place of the application's root module's full
    /// type path. Every instance of one service names the same group, and Kafka assigns each
    /// partition of a pattern's topic to one member. A server's `prepare` refuses an empty name. A
    /// client ignores it.
    pub fn group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }

    /// The topic the client reads its replies on, one per logical client and reused across its
    /// restarts. Unset, each connection of the client creates `ulo.rpc.reply.<id>` under a fresh id,
    /// and the link deletes none of them. Each connection reads every partition of the topic from
    /// its end at the connect, outside any consumer group and committing no offset, and drops a
    /// reply to a call that is not its own, so clients running at once may share a topic, each
    /// reading the others' replies and discarding them. A server ignores it.
    ///
    /// A name Kafka names no topic, by the rule patterns follow, or one colliding with the link's
    /// control topic `ulo.rpc.control` once `.` and `_` are read as one character, is refused
    /// where a client takes the link: [`RpcClient::new`](ulo_rpc::RpcClient::new) refuses it as
    /// [`UnusableLink`](ulo_rpc::UnusableLink) and `RpcClientModule` fails the app's `connect`,
    /// its source [`NameInvalid`] or [`NameTooLong`].
    pub fn reply_topic(mut self, topic: impl Into<String>) -> Self {
        self.reply_topic = Some(topic.into());
        self
    }

    /// How frames are encoded: [`Codec::Json`] unset, or [`Codec::Cbor`], which carries raw bytes
    /// where JSON carries them as an array of numbers. A client and the servers it calls use the
    /// same codec.
    pub fn codec(mut self, codec: Codec) -> Self {
        self.codec = codec;
        self
    }

    /// Partitions for each topic the link creates, a handler's topic at `listen` and the client's
    /// reply topic; 1 unset. The control topic is created with one. A topic that already exists
    /// keeps its own. A value below 1 is refused where the link is taken: by a server's `prepare`,
    /// and by `RpcClient::new` as `UnusableLink`.
    pub fn topic_partitions(mut self, partitions: i32) -> Self {
        self.partitions = partitions;
        self
    }

    /// The replication factor for each topic the link creates, the control topic included; 1
    /// unset. A topic that already exists keeps its own. A value below 1 is refused where the link
    /// is taken: by a server's `prepare`, and by `RpcClient::new` as `UnusableLink`.
    pub fn replication_factor(mut self, replication: i32) -> Self {
        self.replication = replication;
        self
    }

    /// How long a server's `listen` may take, 30 seconds by default, timed on the app's `Timer`:
    /// the topics' creation, the starting commit, the consumers' creation and the assignment of
    /// each consumer of the server's own. A `listen` still running at the bound fails as `Bind`
    /// with [`ConnectTimedOut`] naming the link and its brokers; a
    /// `Timer` whose runtime has shut down fails it as `Permanent` `RuntimeShutDown`. A zero bound
    /// is refused by `prepare`. A client ignores the bound, a zero one included: its connect is
    /// bounded by the call's own timeout.
    pub fn connect_within(mut self, bound: Duration) -> Self {
        self.connect_within = bound;
        self
    }

    /// Logs in to the brokers with SASL, `mechanism` over `user` and `password`, on every client
    /// the link creates. `security.protocol` follows the brokers: `sasl_ssl` when they are
    /// `ssl://` entries, which needs the crate's `tls` feature, and `sasl_plaintext` otherwise.
    ///
    /// Under `sasl_plaintext` nothing is encrypted, so a [`Plain`](SaslMechanism::Plain) password
    /// crosses the network in clear, and a SCRAM exchange hands anyone reading it the salt, the
    /// iteration count and a proof to test guesses at the password against offline. The link
    /// refuses neither: name the brokers `ssl://` where the network is not trusted.
    ///
    /// [`ScramSha256`](SaslMechanism::ScramSha256) and [`ScramSha512`](SaslMechanism::ScramSha512)
    /// need librdkafka built with OpenSSL, which the `tls` feature does; without it they are
    /// refused where a client takes the link and by a server's `prepare`, naming the feature, and
    /// `Plain` needs nothing. A user or a password holding a NUL byte is refused there too, and so
    /// is one starting with white space, which librdkafka strips from the front of every setting.
    ///
    /// The user and the password are never printed: not by `Debug`, not by an error the link
    /// reports. Register the password with the app (`m.secret(..)`) so a message an application
    /// writes around one is redacted as well.
    ///
    /// ```
    /// use ulo::Secret;
    /// use ulo_rpc_kafka::{Kafka, SaslMechanism};
    ///
    /// let password = Secret::new(std::env::var("KAFKA_PASSWORD").unwrap_or_default());
    /// // `ssl://` and the SCRAM mechanisms need the crate's `tls` feature.
    /// let link = Kafka::brokers("ssl://kafka-1:9093").sasl(SaslMechanism::ScramSha512, "billing", password);
    /// # drop(link);
    /// ```
    pub fn sasl(mut self, mechanism: SaslMechanism, user: impl Into<String>, password: Secret<String>) -> Self {
        self.sasl = Some(Sasl { mechanism, user: Secret::new(user.into()), password });
        self
    }

    /// The tokio runtime the link's clients and tasks run on, in place of the one current where it
    /// was built or at its first use. A link never used inside a runtime needs this.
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
}

const NO_RUNTIME: &str = "the Kafka link has no tokio runtime: build it inside one, or give it one with `.with_handle(..)`";

/// The longest topic name Kafka accepts, `Topic.MAX_NAME_LENGTH`.
const MAX_TOPIC: usize = 249;

/// What a topic name is made of, as Kafka's `Topic.validate` checks it.
const TOPIC_CHARACTERS: &str = "ASCII letters, digits, `.`, `_` and `-`, and neither `.` nor `..` alone";

/// Why Kafka refuses `name` as a topic's name: `None` for a name it accepts. The broker answers
/// such a topic `InvalidTopic` at its creation and at every produce.
fn unusable_topic(name: &str) -> Option<Unusable> {
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    if let Some(invalid) = name.chars().find(|&c| !valid(c)) {
        Some(Unusable::Character(invalid))
    } else if name.is_empty() || name == "." || name == ".." {
        Some(Unusable::Reserved)
    } else if name.len() > MAX_TOPIC {
        Some(Unusable::Length)
    } else {
        None
    }
}

/// What makes a name no topic's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unusable {
    /// The first character Kafka's names do not hold.
    Character(char),
    /// Empty, `.` or `..`.
    Reserved,
    Length,
}

impl Unusable {
    /// The reason a startup refusal gives for `subject`, such as "pattern `a/b`".
    fn reason(self, subject: &str, name: &str) -> String {
        match self {
            Unusable::Character(invalid) => format!(
                "{subject} holds `{}`, which a Kafka topic's name cannot: a name is {TOPIC_CHARACTERS}",
                invalid.escape_debug()
            ),
            Unusable::Reserved => format!("{subject} is not a Kafka topic's name, which is {TOPIC_CHARACTERS}"),
            Unusable::Length => format!("{subject} is {} bytes, past Kafka's {MAX_TOPIC}-character limit on a topic's name", name.len()),
        }
    }
}

/// The refusal of a client frame on `pattern`, `what` it is, when Kafka names no topic so.
fn topic_of(what: &'static str, pattern: &Pattern) -> Result<(), BoxError> {
    named(what, pattern.as_str())
}

/// `name`, `what` it is, refused as `NameInvalid` or `NameTooLong` when Kafka names no topic so.
fn named(what: &'static str, name: &str) -> Result<(), BoxError> {
    match unusable_topic(name) {
        None => Ok(()),
        Some(Unusable::Character(_) | Unusable::Reserved) => Err(Box::new(NameInvalid::new(what, name, TOPIC_CHARACTERS))),
        Some(Unusable::Length) => Err(Box::new(NameTooLong::new(what, name, MAX_TOPIC as u64))),
    }
}

/// A client's `reply_topic(..)` refused as a pattern is, and refused where it collides with the
/// link's control topic, which every server creates and the client's reply consumer would then
/// read.
fn reply_topic_of(topic: &str) -> Result<(), BoxError> {
    named("reply topic", topic)?;
    if collision_key(topic) == collision_key(CONTROL) {
        return Err(format!(
            "the reply topic `{topic}` collides with the link's control topic `{CONTROL}`: Kafka reads `.` and `_` in a topic's name as one character"
        )
        .into());
    }
    Ok(())
}

/// `name` as Kafka compares topics for a collision, `.` and `_` read as one character: two
/// topics alike under it cannot both exist, and the second one's creation fails `InvalidTopic`.
fn collision_key(name: &str) -> String {
    name.replace('.', "_")
}

/// The patterns of `subscriptions` Kafka names no topic so, and those whose topics collide with
/// another's or with the link's control topic once `.` and `_` are read as one, every one named
/// with its reason, as a `Permanent` failure: the topic's creation would fail whatever the broker.
fn topics(subscriptions: &[Subscription]) -> Result<(), BoxError> {
    let mut refused = Vec::new();
    let mut seen: HashMap<String, String> = HashMap::from([(collision_key(CONTROL), CONTROL.to_owned())]);
    for Subscription { pattern, .. } in subscriptions {
        let pattern = pattern.as_str();
        if let Some(unusable) = unusable_topic(pattern) {
            refused.push(unusable.reason(&format!("pattern `{pattern}`"), pattern));
            continue;
        }
        match seen.get(&collision_key(pattern)) {
            Some(first) if first == CONTROL => refused.push(format!(
                "pattern `{pattern}` collides with the link's control topic `{CONTROL}`: Kafka reads `.` and `_` in a topic's name as one character"
            )),
            Some(first) => refused.push(format!(
                "patterns `{first}` and `{pattern}` collide as Kafka topics: Kafka reads `.` and `_` in a topic's name as one character, so the second topic cannot be created"
            )),
            None => {
                seen.insert(collision_key(pattern), pattern.to_owned());
            }
        }
    }
    if refused.is_empty() { Ok(()) } else { Err(Permanent::new(refused.join("; ")).into()) }
}

/// Why a `cancel` can reach the server ahead of its request.
const CONTROL_LANE: &str = "the link carries a request and its `cancel` on separate lanes, and the broker may deliver the `cancel` first";

impl Link for Kafka {
    const NAME: &'static str = "kafka";

    /// Each comma-separated broker, as the setting is read.
    fn endpoint(&self) -> Option<String> {
        Some(ulo::secrets::setting_url_list(&self.brokers))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::new(DeliveryMode::Competing)
            .codec(self.codec)
            .ordering(Order::PerPartition)
            .max_frame(Some(MAX_MESSAGE))
            .without_miss_signal(
                "the broker's `auto.create.topics.enable`, on by default, creates the topic a request to an unhandled pattern names, and the \
                 caller sees its own `Timeout`",
            )
            .without_ordered_control(CONTROL_LANE)
    }

    /// Refuses, besides a link with no runtime, brokers naming no broker, an entry that is not
    /// `[scheme://]host:port` as [`brokers`](Kafka::brokers) reads one or holds `@`, or `ssl://`
    /// entries mixed with plaintext ones or without the `tls` feature; a [`sasl`](Kafka::sasl)
    /// mechanism the build lacks or a user or password holding a NUL byte; a `topic_partitions` or
    /// `replication_factor` below 1; and a `reply_topic(..)` Kafka names no topic, by the rule a
    /// pattern follows, as `NameInvalid` or `NameTooLong`. `RpcClient::new` refuses the client as
    /// `UnusableLink` and `RpcClientModule`'s init hook fails the app's `connect`, so a client that
    /// could never connect or create its reply topic fails at startup. A server's `prepare`
    /// reports it too.
    fn usable(&self) -> Result<(), BoxError> {
        self.runtime()?;
        self.config()?;
        if self.partitions < 1 || self.replication < 1 {
            return Err(format!(
                "the Kafka link's `topic_partitions` ({}) and `replication_factor` ({}) must each be at least 1",
                self.partitions, self.replication
            )
            .into());
        }
        match &self.reply_topic {
            Some(topic) => reply_topic_of(topic),
            None => Ok(()),
        }
    }

    async fn prepare(&mut self, app: &AppHandle) -> Result<(), BoxError> {
        self.usable()?;
        if self.connect_within.is_zero() {
            return Err("the Kafka link's `connect_within` is zero, so no server could listen within it".into());
        }
        match &self.group {
            Some(group) if group.is_empty() => return Err("the Kafka link's group is empty".into()),
            Some(_) => {}
            None => self.default_group = Some(format!("{:#}", app.root().name())),
        }
        self.timer = app.timer().cloned();
        self.app_runtime = app.runtime().cloned();
        // `listen` connects on the link's runtime: one that has shut down is refused here, beside
        // the configuration, before any server listens.
        self.runtime()?.run(async {}).await.map_err(Permanent::new)?;
        Ok(())
    }

    /// The bound at which the request lane pauses its partitions, so a request over it waits in
    /// its topic: `Count::max_inflight`'s reading, 1,024 at `Default`.
    fn max_inflight(&mut self, calls: Count) {
        self.max_inflight = calls.max_inflight();
    }

    /// Each pattern is its topic's name, so one Kafka names no topic is refused: over 249 bytes,
    /// holding a character other than an ASCII letter, a digit, `.`, `_` or `-`, which the
    /// refusal names, or `.` or `..` alone. So are two patterns whose topics Kafka reads as
    /// colliding, alike once `.` and `_` are one character, and a pattern colliding so with the
    /// link's control topic `ulo.rpc.control`.
    fn subscribable(&self, subscriptions: &[Subscription]) -> Result<(), BoxError> {
        topics(subscriptions)
    }

    /// A pattern reaching one instance is a topic of the group's consumer, which Kafka assigns
    /// each partition of to one member. Those reaching every instance, events declared
    /// `every_instance`, are read by a consumer of this instance's own, assigned every partition of
    /// them at its end outside any group's rebalancing, as the control consumer is: its
    /// `group.id`, `<group>.every.<uuid>`, is this instance's and commits nothing, so the broker
    /// keeps no group or offset for it. Each partition's end is read before the assignment and
    /// the consumer assigned that offset (`own_consumer`), and `listen` returns once both
    /// consumers are assigned, its last step, so a record produced after `listen` returns is read.
    ///
    /// A partition added to such a topic after `listen` is not read: an event produced there reaches
    /// none of the instances already listening, and one started later reads it from its end. Each
    /// instance reads the partition count of the topics it reads every partition of every five
    /// minutes, librdkafka's metadata refresh interval, and logs a `warn` naming the topic and both
    /// counts when it has changed (`watch_partitions`).
    async fn listen(&self, subscriptions: &[Subscription]) -> Result<Inbound, BoxError> {
        topics(subscriptions)?;
        let group = self
            .group
            .clone()
            .or_else(|| self.default_group.clone())
            .ok_or("the Kafka link's group is unset: `listen` ran before `prepare`")?;
        let runtime = self.runtime()?;
        let base = self.config()?;
        let timer = self.timer.clone().ok_or(NoTimer::new("Kafka"))?;
        let timed_out = self.connect_timed_out();
        let (every, shared): (Vec<&Subscription>, Vec<&Subscription>) =
            subscriptions.iter().partition(|subscription| subscription.instances == Instances::Every);
        let topics: Vec<String> = shared.iter().map(|subscription| subscription.pattern.as_str().to_owned()).collect();
        let own: Vec<String> = every.iter().map(|subscription| subscription.pattern.as_str().to_owned()).collect();
        let (partitions, replication, before_assign) = (self.partitions, self.replication, self.before_assign);
        let anchoring = Arc::clone(&timer);
        let connecting = runtime.run(async move {
            let timer = anchoring;
            // Created here, not on the first produce, so a stopped server's topic still exists
            // and a miss is the caller's `Timeout` whether or not the broker auto-creates
            // topics; the consumer also gets its partitions at once rather than after a
            // metadata refresh. The admin API refuses an empty list as an invalid argument, and a
            // server whose patterns are all events declared `every_instance` has no group topic.
            for list in [&topics, &own] {
                if !list.is_empty() {
                    create_topics(&base, list, partitions, replication).await?;
                }
            }
            create_topics(&base, &[CONTROL.to_owned()], 1, replication).await?;
            anchor(&base, &group, &topics, &timer).await?;

            let mut config = base.clone();
            config
                .set("group.id", &group)
                .set("enable.auto.commit", "true")
                .set("enable.auto.offset.store", "false")
                .set("auto.offset.reset", "latest");
            let consumer: Arc<Detached<StreamConsumer>> = Arc::new(Detached::new(config.create()?));
            let names: Vec<&str> = topics.iter().map(String::as_str).collect();
            // librdkafka refuses an empty subscription as an invalid argument too.
            if !names.is_empty() {
                consumer.subscribe(&names)?;
            }

            let every = if own.is_empty() {
                None
            } else {
                Some(own_consumer(&base, format!("{group}.every.{}", uuid::Uuid::new_v4().simple()), own).await?)
            };
            let control = own_consumer(&base, format!("{group}.control.{}", uuid::Uuid::new_v4().simple()), vec![CONTROL.to_owned()]).await?;
            // Detached from its creation, so its drop, wherever the writer ends or the runtime
            // drops it, runs on a thread of its own rather than on a worker.
            let producer = Detached::new(producer(&base)?);
            // Assigned last, so `listen` returns as soon as both are reading.
            let assigned: Vec<&str> = every.iter().chain([&control]).flat_map(|own| own.topics.iter().map(|(topic, _)| topic.as_str())).collect();
            before_assign(&assigned).await?;
            let every = every.map(Unassigned::assign).transpose()?;
            let control = control.assign()?;
            Ok::<_, BoxError>((consumer, every, control, producer))
        });
        // Dropping `connecting` at the bound aborts its task; a blocking librdkafka call it was
        // waiting on ends on its own thread within that call's timeout.
        let (consumer, every, control, producer) = match ulo::timeout(&*timer, timed_out.within(), connecting).await {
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
        let writer = runtime.handle().spawn(panics.watch("writer", server_writer(producer, queued))).abort_handle();
        let (control, control_topics) = control;
        let mut watched = vec![(Arc::clone(&control), control_topics)];
        watched.extend(every.as_ref().map(|(every, topics)| (Arc::clone(every), topics.clone())));
        let side = Arc::new(ServerSide {
            consumer,
            every: every.as_ref().map(|(every, _)| Arc::clone(every)),
            writes,
            codec: self.codec,
            runtime: runtime.clone(),
            calls: Arc::new(Calls::new()),
            phase,
            deliveries: Mutex::new(Some(deliveries)),
            inflight: Arc::new(watch::channel(0).0),
            limit: self.max_inflight,
        });
        // The writer is aborted with the lanes when the link drops; `close` lets it finish.
        let mut tasks = vec![
            runtime.handle().spawn(panics.watch("request lane", request_lane(Arc::clone(&side), Arc::clone(&side.consumer)))).abort_handle(),
            runtime.handle().spawn(panics.watch("control lane", control_lane(Arc::clone(&side), control))).abort_handle(),
            writer,
            runtime.handle().spawn(panics.watch("partition watcher", watch_partitions(side.phase.subscribe(), watched, timer))).abort_handle(),
        ];
        if let Some((every, _)) = every {
            tasks.push(runtime.handle().spawn(panics.watch("request lane", request_lane(Arc::clone(&side), every))).abort_handle());
        }
        lock(&self.state).server = Some((side, tasks));
        Ok(inbound)
    }

    async fn connect(&self, client_runtime: &Arc<dyn Runtime>) -> Result<Outbound, BoxError> {
        let runtime = self.runtime()?;
        let base = self.config()?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let reply_topic = self.reply_topic.clone().unwrap_or_else(|| format!("ulo.rpc.reply.{id}"));
        let (partitions, replication, client_producer) = (self.partitions, self.replication, self.client_producer);
        let group = format!("{reply_topic}.{id}");
        let (replies, producer) = {
            let reply_topic = reply_topic.clone();
            runtime
                .run(async move {
                    create_topics(&base, std::slice::from_ref(&reply_topic), partitions, replication).await?;

                    // The connection's own consumer, assigned every partition of the reply topic
                    // at its end outside any group, so a second client naming the same topic
                    // reads every reply too and drops the ones that are not its own. A call's
                    // request goes out only after `connect` returns, so an offset read here
                    // precedes every reply to it.
                    let (replies, _) = own_consumer(&base, group, vec![reply_topic.clone()]).await?.assign()?;
                    Ok::<_, BoxError>((replies, client_producer(&base)?))
                })
                .await??
        };

        let (closed, closing) = oneshot::channel();
        let side = Arc::new(ClientSide {
            producer: Mutex::new(Some(producer)),
            codec: self.codec,
            id,
            reply_topic,
            calls: Mutex::new(HashMap::new()),
            closed: Mutex::new(Some(closed)),
            routing: Mutex::new(None),
            writing: Mutex::new(None),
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
        let panics = self.panics(Arc::clone(client_runtime));
        let writing = runtime.handle().spawn(panics.watch("writer", client_writer(Arc::clone(&side), queued)));
        *lock(&side.writing) = Some(writing.abort_handle());
        let (frames, replies_out) = mpsc::unbounded_channel();
        let replies_out = panics.guard(receiver_stream(replies_out));
        let explaining = panics.clone();
        let routing = runtime.handle().spawn(panics.watch_feeder("reply router", route_replies(Arc::clone(&side), replies, frames, closing, writes.clone())));
        *lock(&side.routing) = Some(routing);
        lock(&self.state).client = Some(Arc::clone(&side));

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

    async fn drain(&self) {
        let server = lock(&self.state).server.as_ref().map(|(side, _)| Arc::clone(side));
        let Some(side) = server else { return };
        side.phase.send_replace(Phase::Draining);
        pause(&side.consumer);
        if let Some(every) = &side.every {
            pause(every);
        }
        if let Err(error) = side.consumer.commit_consumer_state(CommitMode::Async) {
            tracing::debug!(%error, "the Kafka link had no offset to commit at the drain");
        }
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
        let (server, client) = {
            let mut state = lock(&self.state);
            (state.server.take(), state.client.take())
        };
        if let Some((side, _)) = server {
            side.phase.send_replace(Phase::Closed);
            side.calls.clear();
            lock(&side.deliveries).take();
            // A synchronous commit blocks its thread until the broker answers, or until
            // librdkafka's request timeout once the broker is gone, so it runs on one of its own.
            let consumer = Arc::clone(&side.consumer);
            match blocking(move || consumer.commit_consumer_state(CommitMode::Sync)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::debug!(%error, "the Kafka link had no offset to commit at close"),
                Err(error) => tracing::warn!(%error, "the Kafka link's commit at close failed"),
            }
        }
        if let Some(side) = client {
            // The probe's hooks hold a sender of the client writer's queue, which would keep the
            // writer and the side past the close in a probe build; production builds have no probe.
            #[cfg(feature = "conformance-probe")]
            self.probe.attach(|_| {}, || 0);
            side.close().await;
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

/// The broker list as librdkafka takes it, and whether it asked for SSL.
struct Brokers {
    list: String,
    ssl: bool,
}

impl Brokers {
    fn parse(text: &str) -> Result<Brokers, BoxError> {
        // librdkafka logs `bootstrap.servers`. No refusal here quotes the setting: a userinfo may
        // hold a comma, and `@` is checked ahead of the split into entries, so such a list is
        // refused for its credentials without being quoted.
        if text.contains('@') {
            return Err("the Kafka link's brokers hold an `@`: a broker is `host:port` and carries no credentials, which `Kafka::sasl` takes".into());
        }
        let mut entries = Vec::new();
        let mut ssl = None;
        for (position, entry) in (1..).zip(text.split(',')) {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let lower = entry.to_ascii_lowercase();
            let (secure, address) = if lower.starts_with("ssl://") {
                (true, &entry["ssl://".len()..])
            } else if lower.starts_with("plaintext://") {
                (false, &entry["plaintext://".len()..])
            } else {
                (false, entry)
            };
            if *ssl.get_or_insert(secure) != secure {
                return Err("the Kafka link's brokers mix `ssl://` and plaintext entries".into());
            }
            if !is_host_port(address) {
                return Err(format!(
                    "entry {position} of the Kafka link's brokers is not `[scheme://]host:port`: a scheme is `plaintext` or `ssl`, \
                     and a host a DNS name, an IPv4 address or a bracketed IPv6 address"
                )
                .into());
            }
            entries.push(address.to_owned());
        }
        if entries.is_empty() {
            return Err("the Kafka link names no broker".into());
        }
        let ssl = ssl.unwrap_or(false);
        if ssl && !cfg!(feature = "tls") {
            return Err("the Kafka link's brokers ask for `ssl://`, which needs the crate's `tls` feature".into());
        }
        Ok(Brokers { list: entries.join(","), ssl })
    }

    fn config(&self, sasl: Option<&Sasl>) -> ClientConfig {
        let mut config = ClientConfig::new();
        config.set("bootstrap.servers", &self.list);
        match (sasl, self.ssl) {
            (Some(sasl), ssl) => {
                config.set("security.protocol", if ssl { "sasl_ssl" } else { "sasl_plaintext" });
                config.set("sasl.mechanism", sasl.mechanism.name());
                config.set("sasl.username", sasl.user.expose().as_str());
                config.set("sasl.password", sasl.password.expose().as_str());
            }
            (None, true) => {
                config.set("security.protocol", "ssl");
            }
            (None, false) => {}
        }
        config
    }
}

/// How a SASL login proves itself to the broker.
///
/// Kerberos and OAuth are not mechanisms of [`Kafka::sasl`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SaslMechanism {
    /// `PLAIN`: the user and the password sent as they are.
    Plain,
    /// `SCRAM-SHA-256`, which needs the crate's `tls` feature.
    ScramSha256,
    /// `SCRAM-SHA-512`, which needs the crate's `tls` feature.
    ScramSha512,
}

impl SaslMechanism {
    /// The name librdkafka's `sasl.mechanism` takes.
    fn name(self) -> &'static str {
        match self {
            SaslMechanism::Plain => "PLAIN",
            SaslMechanism::ScramSha256 => "SCRAM-SHA-256",
            SaslMechanism::ScramSha512 => "SCRAM-SHA-512",
        }
    }

    /// librdkafka builds SCRAM only with OpenSSL, which the `tls` feature enables.
    fn built(self) -> bool {
        matches!(self, SaslMechanism::Plain) || cfg!(feature = "tls")
    }
}

/// The login [`Kafka::sasl`] sets. Both secrets print as `Secret([redacted])`.
#[derive(Clone, Debug)]
pub(crate) struct Sasl {
    mechanism: SaslMechanism,
    user: Secret<String>,
    password: Secret<String>,
}

impl Sasl {
    /// What the link refuses before any client exists, quoting neither the user nor the password.
    /// rdkafka refuses a NUL only as each client is created, as `FFI nul error`.
    fn usable(&self) -> Result<(), BoxError> {
        if !self.mechanism.built() {
            return Err(format!(
                "the Kafka link's SASL mechanism {} needs the crate's `tls` feature: librdkafka builds SCRAM only with OpenSSL",
                self.mechanism.name()
            )
            .into());
        }
        if self.user.expose().contains('\0') {
            return Err("the Kafka link's SASL user holds a NUL byte".into());
        }
        if self.password.expose().contains('\0') {
            return Err("the Kafka link's SASL password holds a NUL byte".into());
        }
        // librdkafka left-trims a string setting by C's `isspace`, so the broker would be sent
        // another login than the one given.
        let trimmed = |value: &str| value.bytes().next().is_some_and(|first| matches!(first, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'));
        if trimmed(self.user.expose()) {
            return Err("the Kafka link's SASL user starts with white space, which librdkafka drops".into());
        }
        if trimmed(self.password.expose()) {
            return Err("the Kafka link's SASL password starts with white space, which librdkafka drops".into());
        }
        Ok(())
    }
}

impl Kafka {
    /// The settings every client the link creates starts from: the brokers, and the SASL login.
    fn config(&self) -> Result<ClientConfig, BoxError> {
        let brokers = Brokers::parse(&self.brokers)?;
        if let Some(sasl) = &self.sasl {
            sasl.usable()?;
        }
        Ok(brokers.config(self.sasl.as_ref()))
    }
}

/// Whether `address` is `host:port`. librdkafka takes more and reads it otherwise: a missing port
/// as 9092, an empty host as `localhost`, an unbracketed IPv6 address as a host with no port, and
/// `h:9092?x=y:1` or `h/x:9092` as a host name, which it logs.
fn is_host_port(address: &str) -> bool {
    let Some((host, port)) = address.rsplit_once(':') else { return false };
    // `u16::from_str` takes a leading `+`.
    if !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err() {
        return false;
    }
    // librdkafka writes `host:port` into 255 bytes, the port without leading zeros, and cuts the
    // rest, the port first: a 250-byte host on port 65535 is dialled on port 6553.
    if host.len() + 1 + port.trim_start_matches('0').len().max(1) > 255 {
        return false;
    }
    // `_` is in no DNS host name, and container and service names hold it.
    let word = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    match host.strip_prefix('[') {
        Some(bracketed) => bracketed.strip_suffix(']').is_some_and(|inner| {
            // `Ipv6Addr` reads no zone, which `getaddrinfo` does: an interface's name or index.
            let (address, zone) = inner.split_once('%').map_or((inner, None), |(address, zone)| (address, Some(zone)));
            address.parse::<Ipv6Addr>().is_ok() && zone.is_none_or(|zone| zone.split('.').all(word))
        }),
        // An IPv4 address is such a name too. A trailing dot is a fully qualified name's.
        None => host.strip_suffix('.').unwrap_or(host).split('.').all(word),
    }
}

/// The broker refused the link's SASL login: the user or the password is wrong, the mechanism
/// is not one the broker enables for the user, or the broker's listener takes no SASL. Fails a
/// server's `listen` and a client's connect in place of the [`ConnectTimedOut`] or the admin
/// client's own timeout the refusal otherwise ends in. librdkafka's own text for the refusal is not carried, since nothing bounds what it
/// quotes, and the error names neither the user nor the password.
#[derive(Debug)]
#[non_exhaustive]
pub struct LoginRejected {
    _private: (),
}

impl std::fmt::Display for LoginRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the Kafka broker rejected the link's SASL login: check the user, the password, the mechanism and that the broker's listener takes SASL")
    }
}

impl std::error::Error for LoginRejected {}

/// A client context that records librdkafka's report of a rejected login, which reaches an
/// application no other way, and passes every other report on as the default context does.
struct LoginWatch {
    rejected: watch::Sender<bool>,
}

impl LoginWatch {
    fn new() -> (LoginWatch, watch::Receiver<bool>) {
        let (rejected, watching) = watch::channel(false);
        (LoginWatch { rejected }, watching)
    }
}

impl ProducerContext for LoginWatch {
    type DeliveryOpaque = ();

    fn delivery(&self, _: &DeliveryResult<'_>, (): ()) {}
}

impl ClientContext for LoginWatch {
    fn error(&self, error: KafkaError, reason: &str) {
        if matches!(error, KafkaError::Global(RDKafkaErrorCode::Authentication)) {
            tracing::warn!("a Kafka broker rejected the link's SASL login");
            self.rejected.send_replace(true);
        } else {
            DefaultClientContext.error(error, reason);
        }
    }
}

/// Creates `topics`, an existing one being no failure. The admin client is [`Detached`]: its drop
/// joins its polling thread, which polls with a 100 ms timeout, and on a runtime worker that drop
/// stalls every task scheduled there for as long.
async fn create_topics(base: &ClientConfig, topics: &[String], partitions: i32, replication: i32) -> Result<(), BoxError> {
    let (watch, mut rejected) = LoginWatch::new();
    // A client that polls the main queue, where librdkafka puts its report of a rejected login: the
    // admin client polls its results' queue alone. Made only where the link logs in.
    let _login: Option<Detached<ThreadedProducer<LoginWatch>>> =
        if base.get("sasl.mechanism").is_some() { Some(Detached::new(base.create_with_context(watch)?)) } else { None };
    let admin: Detached<AdminClient<DefaultClientContext>> = Detached::new(base.create()?);
    let new: Vec<NewTopic<'_>> =
        topics.iter().map(|topic| NewTopic::new(topic, partitions, TopicReplication::Fixed(replication))).collect();
    // The admin client is the first one the link creates on either side, so it meets a broker
    // refusing the login first, and the request it waits on then never answers.
    let results = tokio::select! {
        results = admin.create_topics(&new, &AdminOptions::new()) => results?,
        Ok(_) = rejected.wait_for(|rejected| *rejected) => return Err(LoginRejected { _private: () }.into()),
    };
    for result in results {
        if let Err((topic, code)) = result
            && code != RDKafkaErrorCode::TopicAlreadyExists
        {
            return Err(format!("the Kafka link could not create the topic `{topic}`: {code}").into());
        }
    }
    Ok(())
}

/// Commits the end offset of each of `topics`' partitions on which `group` has none committed, so
/// a partition the group has never consumed starts where the group first bound. Left at
/// `auto.offset.reset`, such a partition would start at its end each time it is assigned, and a
/// record produced while no instance consumed it, or while a rebalance moved it, would be skipped.
/// Kafka accepts a commit from outside a group only while the group is empty, so an instance
/// joining a running group leaves the offsets to the instances already in it.
///
/// Reading the committed offsets asks the group's coordinator, which a broker that has just
/// started, or is moving the coordinator, may not have ready: those three errors are retried
/// within the call's own timeout (`coordinator_retried`), waiting on the app's `timer` between
/// attempts, until the timer refuses a wait, which fails `listen` as a permanent `RuntimeShutDown`; any other fails `listen` at once. Each broker call blocks its thread and runs on one
/// of its own ([`blocking`]).
async fn anchor(base: &ClientConfig, group: &str, topics: &[String], timer: &Arc<dyn Timer>) -> Result<(), BoxError> {
    let mut config = base.clone();
    config.set("group.id", group).set("enable.auto.commit", "false");
    let consumer: Arc<Detached<BaseConsumer>> = Arc::new(Detached::new(config.create()?));
    let timeout = Timeout::After(ANCHOR_TIMEOUT);
    let reader = Arc::clone(&consumer);
    let topics = topics.to_vec();
    let every = blocking(move || -> Result<TopicPartitionList, BoxError> {
        let mut every = TopicPartitionList::new();
        for topic in &topics {
            let metadata = reader.fetch_metadata(Some(topic), timeout)?;
            for partition in metadata.topics().iter().filter(|found| found.name() == topic).flat_map(|found| found.partitions()) {
                every.add_partition(topic, partition.id());
            }
        }
        Ok(every)
    })
    .await??;
    let deadline = timer.now() + ANCHOR_TIMEOUT;
    let committed = coordinator_retried(
        deadline,
        |remaining| {
            let reader = Arc::clone(&consumer);
            let every = every.clone();
            async move { blocking(move || reader.committed_offsets(every, Timeout::After(remaining)).map_err(BoxError::from)).await? }
        },
        |backoff| timer.try_sleep(backoff),
        || timer.now(),
    )
    .await?;
    let group = group.to_owned();
    blocking(move || -> Result<(), BoxError> {
        let mut start = TopicPartitionList::new();
        for unset in committed.elements().into_iter().filter(|element| element.offset() == Offset::Invalid) {
            let (_, end) = consumer.fetch_watermarks(unset.topic(), unset.partition(), timeout)?;
            start.add_partition_offset(unset.topic(), unset.partition(), Offset::Offset(end))?;
        }
        if start.count() > 0
            && let Err(error) = consumer.commit(&start, CommitMode::Sync)
        {
            tracing::debug!(%error, group, "the Kafka link left the starting offsets to the group's running instances");
        }
        Ok(())
    })
    .await?
}

/// How long each of `anchor`'s broker calls may take, the committed-offsets read with its
/// retries included.
const ANCHOR_TIMEOUT: Duration = Duration::from_secs(10);

/// The first wait before a retry of a coordinator not yet ready, doubled after each up to
/// [`RETRY_BACKOFF_MAX`].
const RETRY_BACKOFF: Duration = Duration::from_millis(100);
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(1);

/// `attempt`, given the time left before `deadline`, retried while it fails with one of the
/// three errors a group coordinator answers while it loads or moves, which librdkafka classes
/// retriable, and a retry still fits before `deadline`; the last error is returned once one does
/// not. A `sleep` that refuses the wait before a retry, its runtime shut down, ends the loop with a
/// `Permanent` [`RuntimeShutDown`] whose source is the last attempt's error. Any other error is
/// returned at once. `sleep` and `now` are the clock, the app's `Timer` in `anchor`.
async fn coordinator_retried<T, A, S>(
    deadline: Instant,
    mut attempt: impl FnMut(Duration) -> A,
    mut sleep: impl FnMut(Duration) -> S,
    now: impl Fn() -> Instant,
) -> Result<T, BoxError>
where
    A: Future<Output = Result<T, BoxError>>,
    S: Future<Output = Result<(), Refused>>,
{
    let mut backoff = RETRY_BACKOFF;
    loop {
        let outcome = attempt(deadline.saturating_duration_since(now())).await;
        match &outcome {
            Err(error) if coordinator_not_ready(error) && now() + backoff < deadline => {
                tracing::debug!(%error, ?backoff, "the Kafka group coordinator is not ready; retrying");
                if let Err(refused) = sleep(backoff).await {
                    tracing::debug!(%refused, "the runtime timing the Kafka coordinator's backoff refused it; the read is not retried");
                    let last = outcome.err().expect("the match arm holds an error");
                    return Err(Permanent::new(RuntimeShutDown::after(last)).into());
                }
                backoff = (backoff * 2).min(RETRY_BACKOFF_MAX);
            }
            _ => return outcome,
        }
    }
}

fn coordinator_not_ready(error: &BoxError) -> bool {
    matches!(
        error.downcast_ref::<KafkaError>(),
        Some(KafkaError::MetadataFetch(
            RDKafkaErrorCode::NotCoordinator | RDKafkaErrorCode::CoordinatorLoadInProgress | RDKafkaErrorCode::CoordinatorNotAvailable
        ))
    )
}

/// Runs `call` on a thread of its own and answers its result: a librdkafka call that blocks its
/// thread, kept off the runtime's workers as a consumer's drop is ([`Detached`]). Not a
/// `spawn_blocking` task, which needs tokio's runtime and which a runtime waits for as it shuts
/// down. A thread that cannot be spawned runs `call` here; a call that panics is an error.
async fn blocking<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> Result<T, BoxError> {
    let (done, answered) = oneshot::channel();
    let call = Arc::new(Mutex::new(Some(call)));
    let on_thread = Arc::clone(&call);
    let spawned = std::thread::Builder::new().name("ulo-kafka-blocking".to_owned()).spawn(move || {
        if let Some(call) = lock(&on_thread).take() {
            let _ = done.send(call());
        }
    });
    if let Err(error) = spawned {
        tracing::warn!(%error, "the Kafka link could not spawn a thread for a blocking call, and made it here");
        let call = lock(&call).take().ok_or("the Kafka link's blocking call was taken twice")?;
        return Ok(call());
    }
    answered.await.map_err(|_| BoxError::from("the Kafka link's blocking call panicked"))
}

fn producer(base: &ClientConfig) -> Result<FutureProducer, BoxError> {
    let mut config = base.clone();
    config
        .set("message.max.bytes", MAX_MESSAGE.to_string())
        .set("message.timeout.ms", DELIVERY_TIMEOUT)
        .set("topic.metadata.propagation.max.ms", PROPAGATION);
    Ok(config.create()?)
}

/// A consumer of `topics` to be assigned every partition of each at its end, outside any group's
/// rebalancing, so it reads from `listen` on rather than from a first assignment seconds later: the
/// control topic's, and the one reading the events every instance receives. Its `group.id` is
/// this instance's own and it commits nothing.
///
/// Each partition's end, its high watermark, is read here and assigned as an offset by
/// [`Unassigned::assign`]. librdkafka resolves a logical `Offset::End` only after `assign` has
/// returned, when its fetcher first asks the partition's leader, so a record produced between
/// `listen` returning and that answer would be skipped; an offset read first puts every record
/// produced after the read at or past it.
async fn own_consumer(base: &ClientConfig, group: String, topics: Vec<String>) -> Result<Unassigned, BoxError> {
    let mut config = base.clone();
    config.set("group.id", group).set("enable.auto.commit", "false").set("enable.auto.offset.store", "false").set("auto.offset.reset", "latest");
    let consumer: Arc<Detached<StreamConsumer>> = Arc::new(Detached::new(config.create()?));
    let reader = Arc::clone(&consumer);
    // Each topic with its partitions' ids and ends.
    type Ends = Vec<(String, Vec<(i32, i64)>)>;
    let ends = blocking(move || -> Result<Ends, BoxError> {
        let mut ends = Vec::new();
        for topic in topics {
            let partitions = partition_ids(&reader, &topic)?;
            let mut read = Vec::new();
            for partition in partitions {
                let (_, high) = reader.fetch_watermarks(&topic, partition, Timeout::After(METADATA_TIMEOUT))?;
                read.push((partition, high));
            }
            ends.push((topic, read));
        }
        Ok(ends)
    })
    .await??;
    let mut assignment = TopicPartitionList::new();
    for (topic, partitions) in &ends {
        for &(partition, end) in partitions {
            assignment.add_partition_offset(topic, partition, Offset::Offset(end))?;
        }
    }
    let topics = ends.into_iter().map(|(topic, partitions)| (topic, partitions.len())).collect();
    Ok(Unassigned { consumer, assignment, topics })
}

/// A consumer of the server's own whose partitions' ends have been read, not yet assigned.
struct Unassigned {
    consumer: Arc<Detached<StreamConsumer>>,
    /// Every partition of each topic at the end read.
    assignment: TopicPartitionList,
    /// Each topic and how many partitions it has in `assignment`.
    topics: Vec<(String, usize)>,
}

impl Unassigned {
    fn assign(self) -> Result<Assigned, BoxError> {
        self.consumer.assign(&self.assignment)?;
        Ok((self.consumer, self.topics))
    }
}

/// A consumer of the server's own, with each topic it was assigned every partition of and how
/// many partitions that was.
type Assigned = (Arc<Detached<StreamConsumer>>, Vec<(String, usize)>);

/// What [`Kafka::before_assign`] is unless a test replaces it: nothing to wait for.
fn no_hold(_topics: &[&str]) -> BoxFuture<'static, Result<(), BoxError>> {
    Box::pin(std::future::ready(Ok(())))
}

/// The ids of `topic`'s partitions as the broker's metadata lists them, failing when it lists
/// none, with the error the metadata reports for the topic if any. A topic whose metadata reports
/// an error beside its partitions, a leader not yet elected among them, answers the partitions.
/// Blocks its thread.
fn partition_ids(consumer: &StreamConsumer, topic: &str) -> Result<Vec<i32>, BoxError> {
    let metadata = consumer.fetch_metadata(Some(topic), Timeout::After(METADATA_TIMEOUT))?;
    let found = metadata.topics().iter().find(|found| found.name() == topic);
    let ids: Vec<i32> = found.map(|found| found.partitions().iter().map(|partition| partition.id()).collect()).unwrap_or_default();
    if ids.is_empty() {
        return Err(match found.and_then(|found| found.error()) {
            Some(error) => format!("the Kafka link found no partition of `{topic}`: {}", RDKafkaErrorCode::from(error)).into(),
            None => format!("the Kafka link found no partition of `{topic}`").into(),
        });
    }
    Ok(ids)
}

/// `topic`'s partition count as the cluster's metadata gives it: 0 for a topic the metadata
/// does not name or names as unknown, as it names a deleted one, and an error for a read that
/// failed or a topic the metadata answers with another error.
fn partition_count(consumer: &StreamConsumer, topic: &str) -> Result<usize, BoxError> {
    let metadata = consumer.fetch_metadata(Some(topic), Timeout::After(METADATA_TIMEOUT))?;
    let Some(found) = metadata.topics().iter().find(|found| found.name() == topic) else { return Ok(0) };
    match found.error().map(RDKafkaErrorCode::from) {
        None => Ok(found.partitions().len()),
        Some(RDKafkaErrorCode::UnknownTopicOrPartition | RDKafkaErrorCode::UnknownTopic) => Ok(0),
        Some(code) => Err(format!("the metadata answers `{topic}` with {code}").into()),
    }
}

/// What one refresh read of a watched topic.
#[derive(Debug)]
enum Seen {
    /// The count differs from the one known before, which it replaces.
    Changed { topic: String, before: usize, after: usize },
    /// The read failed; the count known stays.
    Unread { topic: String, error: BoxError },
}

/// Compares each of `topics`' known counts with its read in `counts`, in the same order, and
/// writes a changed count over the known one: a read that failed leaves its own topic's count and
/// no other.
fn compare_counts(topics: &mut [(String, usize)], counts: Vec<Result<usize, BoxError>>) -> Vec<Seen> {
    let mut seen = Vec::new();
    for ((topic, known), read) in topics.iter_mut().zip(counts) {
        match read {
            Ok(now) if now != *known => {
                seen.push(Seen::Changed { topic: topic.clone(), before: *known, after: now });
                *known = now;
            }
            Ok(_) => {}
            Err(error) => seen.push(Seen::Unread { topic: topic.clone(), error }),
        }
    }
    seen
}

/// Reads, every [`METADATA_REFRESH`] on the app's `timer`, the partition count of each topic in
/// `watched`, each a consumer of the server's own beside the topics it was assigned every
/// partition of and the count it was assigned, and logs a `warn` naming the topic and both counts
/// when the count read differs from the last one known, a topic deleted since counting as 0
/// partitions. Such a consumer reads the partitions it was assigned at `listen` and no other, so a
/// record produced to a partition added since reaches none of the instances already listening.
/// Each topic is read on its own: a read that fails is logged at `debug` naming its topic and read
/// again at the next refresh, and the other topics' counts are compared as read. Ends once the
/// server stops serving, or once the timer refuses a wait.
async fn watch_partitions(mut phase: watch::Receiver<Phase>, mut watched: Vec<Assigned>, timer: Arc<dyn Timer>) {
    loop {
        let refreshed = async {
            if timer.try_sleep(METADATA_REFRESH).await.is_err() {
                return false;
            }
            for (consumer, topics) in &mut watched {
                let reader = Arc::clone(consumer);
                let names: Vec<String> = topics.iter().map(|(topic, _)| topic.clone()).collect();
                let counts = match blocking(move || names.iter().map(|topic| partition_count(&reader, topic)).collect::<Vec<_>>()).await {
                    Ok(counts) => counts,
                    Err(error) => {
                        tracing::debug!(%error, "the Kafka link could not read the partition counts of the topics it reads every partition of");
                        continue;
                    }
                };
                for seen in compare_counts(topics, counts) {
                    match seen {
                        Seen::Changed { topic, before, after } => tracing::warn!(
                            topic = topic.as_str(),
                            before,
                            after,
                            "a topic the Kafka link reads every partition of has {after} partitions where it had {before}; this instance reads the \
                             partitions it was assigned at `listen` and no other, so a record produced to another reaches no instance already listening"
                        ),
                        Seen::Unread { topic, error } => {
                            tracing::debug!(topic = topic.as_str(), %error, "the Kafka link could not read the partition count of a topic it reads every partition of");
                        }
                    }
                }
            }
            true
        };
        tokio::select! {
            changed = phase.changed() => {
                if changed.is_err() || *phase.borrow() != Phase::Serving {
                    break;
                }
            }
            kept = refreshed => {
                if !kept {
                    break;
                }
            }
        }
    }
}

/// The server side of a bound link: the group's consumer, the reply producer, the calls it holds,
/// and where deliveries go.
struct ServerSide {
    consumer: Arc<Detached<StreamConsumer>>,
    /// The consumer of the topics whose events reach every instance, when the server has any.
    every: Option<Arc<Detached<StreamConsumer>>>,
    /// The server's writer, which every reply and `opened` is produced through.
    writes: ordered::Sender<Record>,
    codec: Codec,
    /// The link's runtime, which the drain's watcher is spawned on.
    runtime: Tokio,
    calls: Arc<Calls>,
    phase: watch::Sender<Phase>,
    /// Taken once draining holds no call, or at close, which ends the inbound stream.
    deliveries: Mutex<Option<mpsc::UnboundedSender<Delivery>>>,
    /// The records of the group's topics handed over and not yet settled: each is counted until
    /// its `Ack` settles or is dropped, which the server does only after freeing the call's place.
    inflight: Arc<watch::Sender<usize>>,
    /// `Link::max_inflight`'s bound, at which the request lane pauses the assignment.
    limit: Option<usize>,
}

/// A held call's reply path holds the table it is held in and the writer's queue, so a side
/// dropped with calls held, its link dropped without `close`, would keep them, the writer and its
/// producer.
impl Drop for ServerSide {
    fn drop(&mut self) {
        self.calls.clear();
    }
}

impl ServerSide {
    fn deliver(&self, delivery: Delivery) {
        if let Some(deliveries) = lock(&self.deliveries).as_ref() {
            let _ = deliveries.send(delivery);
        }
    }

    /// One record `consumer` read, whose offset its `Ack` stores there.
    async fn on_request(&self, consumer: &Arc<Detached<StreamConsumer>>, record: OwnedMessage) {
        let pattern = record.topic().to_owned();
        let headers = record.headers();
        let kind = header(headers, KIND);
        let reply = header(headers, REPLY_TO);
        let correlation = header(headers, CORRELATION);
        let call_headers = call_headers(headers);
        let data = Data::new(record.payload().map(Bytes::copy_from_slice).unwrap_or_default());
        let consumer = Arc::clone(consumer);
        let (partition, offset) = (record.partition(), record.offset());
        let topic = pattern.clone();
        // Stored once the handler completes and committed by the next auto-commit, for a
        // rejected event too, so it cannot loop on redelivery. Unsettled, a restarted group
        // reads the record again. Counted in flight until settled or dropped.
        let counted = InFlight::new(Arc::clone(&self.inflight));
        let ack = Ack::new(move |_accepted| {
            if let Err(error) = consumer.store_offset(&topic, partition, offset) {
                tracing::warn!(%error, topic, "the Kafka link could not store an offset");
            }
            drop(counted);
        });
        match (reply, kind.as_deref()) {
            (None, None) => self.deliver(Delivery { frame: Frame::evt(pattern, call_headers, data), reply: None, ack }),
            (Some(reply), None) => {
                let key = correlation.clone().unwrap_or_else(|| reply.clone());
                let (id, path) = self.hold(key, reply, correlation);
                self.deliver(Delivery { frame: Frame::req(id, pattern, call_headers, data), reply: Some(path), ack });
            }
            (Some(reply), Some(OPEN)) => {
                let key = correlation.clone().unwrap_or_else(|| reply.clone());
                let (id, path) = self.hold(key, reply.clone(), correlation.clone());
                // The caller holds the request's items until this arrives, so they reach the
                // control topic after the call is held here.
                if let Err(error) = write(&self.writes, reply.clone(), correlation.clone(), Some(OPENED), Bytes::new()).await {
                    tracing::warn!(%error, pattern, "the Kafka link could not acknowledge a streamed request");
                }
                self.deliver(Delivery { frame: Frame::open(id, pattern, call_headers), reply: Some(path), ack });
            }
            (_, Some(kind)) => {
                tracing::warn!(pattern, kind, "the Kafka link dropped a record of an unknown kind");
                ack.reject();
            }
        }
    }

    fn on_control(&self, record: OwnedMessage) {
        let headers = record.headers();
        let Some(key) = header(headers, CORRELATION) else { return };
        let frame = match header(headers, KIND).as_deref() {
            Some(IN) => self.calls.get(&key).map(|(id, path)| {
                let data = Data::new(record.payload().map(Bytes::copy_from_slice).unwrap_or_default());
                (Frame::input(id, data), path)
            }),
            Some(IN_END) => self.calls.get(&key).map(|(id, path)| (Frame::in_end(id), path)),
            Some(CANCEL) => self.calls.release(&key).map(|(id, path)| (Frame::cancel(id), path)),
            _ => None,
        };
        if let Some((frame, path)) = frame {
            self.deliver(Delivery { frame, reply: Some(path), ack: Ack::none() });
        }
    }

    /// Holds a call under `key`, its correlation id, the key its control records carry.
    fn hold(&self, key: String, reply: String, correlation: Option<String>) -> (u64, ReplyPath) {
        let writes = self.writes.clone();
        let codec = self.codec;
        let calls = Arc::clone(&self.calls);
        let released = key.clone();
        // Queued at the call, so replies go out in the order their sends were called.
        let path = ReplyPath::new(move |frame: Frame| -> BoxFuture<'static, Result<(), BoxError>> {
            if is_terminal(&frame) {
                calls.release(&released);
            }
            let written = codec.encode_frame(&frame).map(|bytes| write(&writes, reply.clone(), correlation.clone(), None, bytes));
            Box::pin(async move { written?.await })
        });
        let id = self.calls.hold(key, path.clone());
        (id, path)
    }
}

/// `consumer`'s records until the drain, which pauses the partitions and leaves the consumer to
/// the acknowledgments still owed: the group's consumer, or the one reading the events every
/// instance receives. At the server's in-flight bound the lane pauses the assignment until a
/// record settles ([`at_bound`]), so the requests over it wait in their topics.
async fn request_lane(side: Arc<ServerSide>, consumer: Arc<Detached<StreamConsumer>>) {
    let mut phase = side.phase.subscribe();
    loop {
        // The borrowed record is detached inside the arm: it borrows the consumer and is not
        // `Send`, so it must not live across an await.
        let record = tokio::select! {
            changed = phase.changed() => {
                if changed.is_err() || *phase.borrow() != Phase::Serving {
                    break;
                }
                continue;
            }
            record = consumer.recv() => record.map(|record| record.detach()),
        };
        match record {
            Ok(record) => {
                side.on_request(&consumer, record).await;
                if !at_bound(&side, &consumer, &mut phase).await {
                    break;
                }
            }
            Err(error) => {
                tracing::warn!(%error, "the Kafka link's consumer failed a read; retrying");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// Holds the request lane while the records in flight reach the server's bound: the assignment
/// paused, then resumed once one settles. `pause` is local to librdkafka and drops the records it
/// fetched ahead, so the paused partitions resume from the next record the lane has not read. The
/// consumer is still read meanwhile, which serves a rebalance; a record from a partition assigned
/// since the pause is kept here, the new assignment paused in turn, and handed over once there is
/// room. `false` once the server drains or closes, the partitions left paused for the drain.
async fn at_bound(side: &ServerSide, consumer: &Arc<Detached<StreamConsumer>>, phase: &mut watch::Receiver<Phase>) -> bool {
    let Some(limit) = side.limit else { return true };
    if *side.inflight.borrow() < limit {
        return true;
    }
    pause(consumer);
    let mut inflight = side.inflight.subscribe();
    let mut kept = VecDeque::new();
    loop {
        if *inflight.borrow_and_update() < limit {
            match kept.pop_front() {
                Some(record) => {
                    side.on_request(consumer, record).await;
                    continue;
                }
                None => break,
            }
        }
        let record = tokio::select! {
            changed = phase.changed() => {
                if changed.is_err() || *phase.borrow() != Phase::Serving {
                    return false;
                }
                continue;
            }
            _ = inflight.changed() => continue,
            record = consumer.recv() => record.map(|record| record.detach()),
        };
        match record {
            Ok(record) => {
                pause(consumer);
                kept.push_back(record);
            }
            Err(error) => {
                tracing::warn!(%error, "the Kafka link's consumer failed a read while paused; retrying");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
    if *phase.borrow() == Phase::Serving {
        match consumer.assignment() {
            Ok(assignment) => {
                if let Err(error) = consumer.resume(&assignment) {
                    tracing::warn!(%error, "the Kafka link could not resume its partitions");
                }
            }
            Err(error) => tracing::warn!(%error, "the Kafka link could not read its assignment"),
        }
    }
    true
}

/// Pauses every partition currently assigned to `consumer`.
fn pause(consumer: &StreamConsumer) {
    match consumer.assignment() {
        Ok(assignment) => {
            if let Err(error) = consumer.pause(&assignment) {
                tracing::warn!(%error, "the Kafka link could not pause its partitions");
            }
        }
        Err(error) => tracing::warn!(%error, "the Kafka link could not read its assignment"),
    }
}

/// One record counted in [`ServerSide::inflight`] until dropped.
struct InFlight(Arc<watch::Sender<usize>>);

impl InFlight {
    fn new(count: Arc<watch::Sender<usize>>) -> Self {
        count.send_modify(|count| *count += 1);
        InFlight(count)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count = count.saturating_sub(1));
    }
}

async fn control_lane(side: Arc<ServerSide>, control: Arc<Detached<StreamConsumer>>) {
    let mut phase = side.phase.subscribe();
    loop {
        let record = tokio::select! {
            changed = phase.changed() => {
                if changed.is_err() || *phase.borrow() == Phase::Closed {
                    break;
                }
                continue;
            }
            record = control.recv() => record.map(|record| record.detach()),
        };
        match record {
            Ok(record) => side.on_control(record),
            Err(error) => {
                tracing::warn!(%error, "the Kafka link's control consumer failed a read; retrying");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// The calls a server holds, by the key their control records carry, each with its local id and
/// its reply path. The local id is this link's own, unique across every caller.
struct Calls {
    next: AtomicU64,
    held: Mutex<HashMap<String, (u64, ReplyPath)>>,
    count: watch::Sender<usize>,
}

impl Calls {
    fn new() -> Self {
        Calls { next: AtomicU64::new(1), held: Mutex::new(HashMap::new()), count: watch::channel(0).0 }
    }

    fn hold(&self, key: String, path: ReplyPath) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut held = lock(&self.held);
        held.insert(key, (id, path));
        self.count.send_replace(held.len());
        id
    }

    fn get(&self, key: &str) -> Option<(u64, ReplyPath)> {
        lock(&self.held).get(key).cloned()
    }

    fn release(&self, key: &str) -> Option<(u64, ReplyPath)> {
        let mut held = lock(&self.held);
        let call = held.remove(key);
        self.count.send_replace(held.len());
        call
    }

    /// Drops every held path, each of which holds this table through its closure.
    fn clear(&self) {
        lock(&self.held).clear();
        self.count.send_replace(0);
    }
}

/// One reply-lane record for the server's writer, its delivery's outcome answered on `answer`.
struct Record {
    topic: String,
    correlation: Option<String>,
    kind: Option<&'static str>,
    body: Bytes,
    answer: oneshot::Sender<Result<(), BoxError>>,
}

/// The delivery reports a writer waits on while it queues the next records.
type Delivering = FuturesUnordered<BoxFuture<'static, ()>>;

/// Queues the server's replies with librdkafka one after another, in the order they were queued,
/// waiting for each delivery report beside the records that follow, until every sender is gone.
/// The producer drops as the writer ends, at `close` or once a dropped link's side has gone, on a
/// thread of its own.
async fn server_writer(producer: Detached<FutureProducer>, mut queued: ordered::Receiver<Record>) {
    let mut delivering = Delivering::new();
    loop {
        let Record { topic, correlation, kind, body, answer } = tokio::select! {
            record = queued.recv() => match record {
                Some(record) => record,
                None => break,
            },
            Some(()) = delivering.next(), if !delivering.is_empty() => continue,
        };
        match produce(&producer, &topic, correlation.as_deref(), kind, &CallHeaders::new(), &body).await {
            Ok(delivery) => delivering.push(Box::pin(async move {
                let _ = answer.send(delivery.await);
            })),
            Err(error) => {
                let _ = answer.send(Err(error));
            }
        }
    }
    while delivering.next().await.is_some() {}
}

/// Queues one message on the server's writer at the call and answers a wait for it to be
/// published.
fn write(
    writes: &ordered::Sender<Record>,
    topic: String,
    correlation: Option<String>,
    kind: Option<&'static str>,
    body: Bytes,
) -> impl Future<Output = Result<(), BoxError>> + Send + 'static {
    let (answer, answered) = oneshot::channel();
    let room = writes.send(Record { topic, correlation, kind, body, answer });
    async move {
        let gone = || BoxError::from("the Kafka link's server side is closed");
        room.await.map_err(|_| gone())?;
        answered.await.map_err(|_| gone())?
    }
}

/// The client side: the producer, the reply topic every reply lands on, each call's correlation
/// id `<id>.<call>`.
struct ClientSide {
    /// `None` once the link has closed.
    producer: Mutex<Option<FutureProducer>>,
    codec: Codec,
    id: String,
    reply_topic: String,
    calls: Mutex<HashMap<u64, ClientCall>>,
    /// Stops the reply router at close.
    closed: Mutex<Option<oneshot::Sender<()>>>,
    /// The reply router, which `close` awaits: it drops the reply consumer as it ends.
    routing: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The writer, aborted when the link drops; `close` lets it end with its queue.
    writing: Mutex<Option<AbortHandle>>,
    /// The link's runtime, on which a held `cancel`'s hold runs out.
    runtime: Tokio,
    #[cfg(feature = "conformance-probe")]
    probe: Arc<ClientProbe>,
}

enum ClientCall {
    Unary,
    /// A streamed request: until the server acknowledges the `open`, its `in` and `in_end` frames
    /// wait in `held`, and the writer produces them in order once it does.
    /// `until` is the deadline its `open` carried.
    Streaming { opened: bool, held: VecDeque<Frame>, until: HoldUntil },
    /// A streamed request cancelled before the server acknowledged its `open`: the `cancel` waits
    /// for the acknowledgment and is produced alone, the frames held before it dropped. The entry
    /// stays until then, or until the hold runs out, the call's deadline or `CANCEL_HOLD` after
    /// the `cancel` for an `open` carrying none, when it is dropped.
    Cancelled,
}

const CLOSED: &str = "the Kafka link's client is closed";

/// What the client's writer takes, in order: a frame to send, or the server's `opened` for a
/// streamed request, which releases the frames held for it.
enum Job {
    Send { pattern: Pattern, frame: Frame, answer: oneshot::Sender<Result<(), BoxError>> },
    Opened(u64),
}

/// Queues the client's records with librdkafka in the order they were queued, waiting for each
/// delivery report beside the records that follow, until every sender is gone.
async fn client_writer(side: Arc<ClientSide>, mut queued: ordered::Receiver<Job>) {
    let mut delivering = Delivering::new();
    loop {
        let job = tokio::select! {
            job = queued.recv() => match job {
                Some(job) => job,
                None => break,
            },
            Some(()) = delivering.next(), if !delivering.is_empty() => continue,
        };
        match job {
            Job::Send { pattern, frame, answer } => side.send(pattern, frame, answer, &mut delivering).await,
            Job::Opened(call) => {
                for frame in side.opened(call) {
                    side.produce_held(call, frame, &mut delivering).await;
                }
            }
        }
    }
    while delivering.next().await.is_some() {}
}

impl ClientSide {
    async fn send(self: &Arc<Self>, pattern: Pattern, frame: Frame, answer: oneshot::Sender<Result<(), BoxError>>, delivering: &mut Delivering) {
        let named = match &frame {
            Frame::Req { .. } => topic_of("request pattern", &pattern),
            Frame::Open { .. } => topic_of("stream pattern", &pattern),
            Frame::Evt { .. } => topic_of("event pattern", &pattern),
            _ => Ok(()),
        };
        if let Err(refused) = named {
            return drop(answer.send(Err(refused)));
        }
        match frame {
            Frame::Req { id, headers, data, .. } => {
                lock(&self.calls).insert(id, ClientCall::Unary);
                let queued = self.produce_request(&pattern, id, &headers, None, data.as_bytes()).await;
                self.settle(queued, Some(id), answer, delivering);
            }
            Frame::Evt { headers, data, .. } => {
                let record_headers = append(OwnedHeaders::new(), &headers);
                let record = FutureRecord::to(pattern.as_str()).key(self.id.as_str()).payload(data.as_bytes()).headers(record_headers);
                let queued = match self.live_producer() {
                    Ok(producer) => enqueue(&producer, record, pattern.as_str(), data.len()).await,
                    Err(error) => Err(error),
                };
                self.settle(queued, None, answer, delivering);
            }
            Frame::Open { id, headers, .. } => {
                lock(&self.calls).insert(id, ClientCall::Streaming { opened: false, held: VecDeque::new(), until: HoldUntil::at_open(&headers) });
                let queued = self.produce_request(&pattern, id, &headers, Some(OPEN), &[]).await;
                self.settle(queued, Some(id), answer, delivering);
            }
            Frame::In { id, data, .. } => {
                if data.len() as u64 > MAX_MESSAGE {
                    let _ = answer.send(Err(Box::new(FrameTooLarge::new(data.len() as u64, MAX_MESSAGE))));
                    return;
                }
                self.control(id, Frame::input(id, data), delivering).await;
                let _ = answer.send(Ok(()));
            }
            Frame::InEnd { id, .. } => {
                self.control(id, Frame::in_end(id), delivering).await;
                let _ = answer.send(Ok(()));
            }
            Frame::Cancel { id, .. } => {
                let call = lock(&self.calls).remove(&id);
                match call {
                    Some(ClientCall::Unary) => {
                        let queued = self.produce_control(id, CANCEL, &[]).await;
                        self.settle(queued, None, answer, delivering);
                    }
                    Some(ClientCall::Streaming { opened: true, .. }) => {
                        self.produce_held(id, Frame::cancel(id), delivering).await;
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

    /// Answers a produce once its delivery report arrives; a request that failed is forgotten.
    fn settle(self: &Arc<Self>, queued: Result<Report, BoxError>, call: Option<u64>, answer: oneshot::Sender<Result<(), BoxError>>, delivering: &mut Delivering) {
        let side = Arc::clone(self);
        let delivery = match queued {
            Ok(delivery) => delivery,
            Err(error) => {
                if let Some(call) = call {
                    lock(&side.calls).remove(&call);
                }
                let _ = answer.send(Err(error));
                return;
            }
        };
        delivering.push(Box::pin(async move {
            let outcome = delivery.await;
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

    /// A streamed request's `in` or `in_end`: produced once the server has acknowledged the
    /// `open`, held until then, and dropped for a call that has ended.
    async fn control(&self, id: u64, frame: Frame, delivering: &mut Delivering) {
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
        self.produce_held(id, held, delivering).await;
    }

    /// The frames held for a streamed request the server has now acknowledged, which the writer
    /// produces before anything queued after the acknowledgment.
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

    /// Produces one control frame of a streamed request; a failure is logged, as the call's caller
    /// has gone on.
    async fn produce_held(&self, call: u64, frame: Frame, delivering: &mut Delivering) {
        let (kind, body) = match frame {
            Frame::In { data, .. } => (IN, data.into_bytes()),
            Frame::InEnd { .. } => (IN_END, Bytes::new()),
            Frame::Cancel { .. } => (CANCEL, Bytes::new()),
            _ => return,
        };
        match self.produce_control(call, kind, &body).await {
            Ok(delivery) => delivering.push(Box::pin(async move {
                if let Err(error) = delivery.await {
                    tracing::debug!(%error, kind, "the Kafka link could not publish a control frame");
                }
            })),
            Err(error) => tracing::debug!(%error, kind, "the Kafka link could not publish a control frame"),
        }
    }

    fn correlation(&self, call: u64) -> String {
        format!("{}.{call}", self.id)
    }

    fn call_of(&self, correlation: &str) -> Option<u64> {
        correlation.strip_prefix(self.id.as_str())?.strip_prefix('.')?.parse().ok()
    }

    /// Keyed by this client's id, so one caller's requests share a partition and stay ordered.
    async fn produce_request(&self, pattern: &Pattern, call: u64, headers: &CallHeaders, kind: Option<&str>, body: &[u8]) -> Result<Report, BoxError> {
        let correlation = self.correlation(call);
        let mut record_headers = OwnedHeaders::new()
            .insert(Header { key: REPLY_TO, value: Some(self.reply_topic.as_str()) })
            .insert(Header { key: CORRELATION, value: Some(correlation.as_str()) });
        if let Some(kind) = kind {
            record_headers = record_headers.insert(Header { key: KIND, value: Some(kind) });
        }
        record_headers = append(record_headers, headers);
        let record = FutureRecord::to(pattern.as_str()).key(self.id.as_str()).payload(body).headers(record_headers);
        enqueue(&self.live_producer()?, record, pattern.as_str(), body.len()).await
    }

    async fn produce_control(&self, call: u64, kind: &str, body: &[u8]) -> Result<Report, BoxError> {
        let correlation = self.correlation(call);
        let record_headers = OwnedHeaders::new()
            .insert(Header { key: CORRELATION, value: Some(correlation.as_str()) })
            .insert(Header { key: KIND, value: Some(kind) });
        let record = FutureRecord::to(CONTROL).key(correlation.as_str()).payload(body).headers(record_headers);
        enqueue(&self.live_producer()?, record, CONTROL, body.len()).await
    }

    fn live_producer(&self) -> Result<FutureProducer, BoxError> {
        lock(&self.producer).clone().ok_or_else(|| CLOSED.into())
    }

    /// Stops the reply router and waits for it to end, the reply consumer closing while the broker is
    /// still there to answer, then drops the producer, closing its connections. The
    /// `RpcClient` keeps the connection's send half until its next call replaces it, so the
    /// producer is taken out of it here.
    async fn close(&self) {
        if let Some(closed) = lock(&self.closed).take() {
            let _ = closed.send(());
        }
        let routing = lock(&self.routing).take();
        if let Some(routing) = routing {
            let _ = routing.await;
        }
        let producer = lock(&self.producer).take();
        if let Some(producer) = producer {
            let _ = drop_detached(producer).await;
        }
    }
}

/// Reads the client's replies. `replies` is [`Detached`], so a router dropped before it ends, its
/// client never closed and the runtime shutting down, still drops the consumer on a thread of its
/// own.
async fn route_replies(
    side: Arc<ClientSide>,
    replies: Arc<Detached<StreamConsumer>>,
    frames: mpsc::UnboundedSender<Frame>,
    mut closing: oneshot::Receiver<()>,
    writes: ordered::Sender<Job>,
) {
    loop {
        let record = tokio::select! {
            _ = &mut closing => break,
            record = replies.recv() => record.map(|record| record.detach()),
        };
        let record = match record {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(%error, "the Kafka link's reply consumer failed a read; retrying");
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        let headers = record.headers();
        let Some(call) = header(headers, CORRELATION).and_then(|correlation| side.call_of(&correlation)) else { continue };
        if header(headers, KIND).as_deref() == Some(OPENED) {
            #[cfg(feature = "conformance-probe")]
            if side.probe.withholds(call) {
                continue;
            }
            // To the writer, behind the frames already queued.
            if writes.send(Job::Opened(call)).await.is_err() {
                break;
            }
            continue;
        }
        let frame = match side.codec.decode_frame(record.payload().unwrap_or_default()) {
            Ok(frame) => with_id(frame, call),
            Err(error) => {
                tracing::warn!(%error, "the Kafka link dropped a reply that does not decode");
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
    // The router holds the only reference; were another to exist, the last drop detaches it.
    if let Ok(replies) = Arc::try_unwrap(replies) {
        let _ = drop_detached(replies.into_inner()).await;
    }
}

/// A record's delivery report, once librdkafka has queued the record.
type Report = BoxFuture<'static, Result<(), BoxError>>;

/// One reply-lane record, keyed by the call's correlation id so one call's frames share a
/// partition and stay ordered.
async fn produce(
    producer: &FutureProducer,
    topic: &str,
    correlation: Option<&str>,
    kind: Option<&str>,
    headers: &CallHeaders,
    body: &[u8],
) -> Result<Report, BoxError> {
    let mut record_headers = OwnedHeaders::new();
    if let Some(correlation) = correlation {
        record_headers = record_headers.insert(Header { key: CORRELATION, value: Some(correlation) });
    }
    if let Some(kind) = kind {
        record_headers = record_headers.insert(Header { key: KIND, value: Some(kind) });
    }
    record_headers = append(record_headers, headers);
    let record = FutureRecord::to(topic).key(correlation.unwrap_or_default()).payload(body).headers(record_headers);
    enqueue(producer, record, topic, body.len()).await
}

/// Queues `record` with librdkafka, waiting up to five seconds for room in its queue, and answers
/// the record's delivery report. An unknown topic is the miss signal where the broker does not
/// auto-create topics; an oversized record is `FrameTooLarge`. The queueing is the writer's, in
/// order; the report is waited on beside the records queued after it.
async fn enqueue(producer: &FutureProducer, record: FutureRecord<'_, str, [u8]>, topic: &str, size: usize) -> Result<Report, BoxError> {
    if size as u64 > MAX_MESSAGE {
        return Err(Box::new(FrameTooLarge::new(size as u64, MAX_MESSAGE)));
    }
    let started = Instant::now();
    let mut record = record;
    loop {
        match producer.send_result(record) {
            Ok(report) => {
                let topic = topic.to_owned();
                return Ok(Box::pin(async move {
                    match report.await {
                        Ok(Ok(_)) => Ok(()),
                        Ok(Err((error, _))) => Err(refused(error, &topic, size)),
                        Err(_) => Err("the Kafka producer was dropped before the record's delivery report".into()),
                    }
                }));
            }
            Err((KafkaError::MessageProduction(RDKafkaErrorCode::QueueFull), back)) if started.elapsed() < QUEUE_TIMEOUT => {
                record = back;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err((error, _)) => return Err(refused(error, topic, size)),
        }
    }
}

/// A produce librdkafka refused, mapped as `RpcClient` reads a link's refusal.
fn refused(error: KafkaError, topic: &str, size: usize) -> BoxError {
    match error {
        KafkaError::MessageProduction(RDKafkaErrorCode::UnknownTopicOrPartition | RDKafkaErrorCode::UnknownTopic) => {
            Box::new(NoDestination::new(topic))
        }
        KafkaError::MessageProduction(RDKafkaErrorCode::MessageSizeTooLarge) => Box::new(FrameTooLarge::new(size as u64, MAX_MESSAGE)),
        error => Box::new(error),
    }
}

fn append(mut record_headers: OwnedHeaders, headers: &CallHeaders) -> OwnedHeaders {
    for (name, value) in headers.iter() {
        record_headers = record_headers.insert(Header { key: name, value: Some(value) });
    }
    record_headers
}

fn header<H: Headers>(headers: Option<&H>, name: &str) -> Option<String> {
    let headers = headers?;
    (0..headers.count())
        .map(|index| headers.get(index))
        .find(|header| header.key == name)
        .and_then(|header| header.value)
        .map(|value| String::from_utf8_lossy(value).into_owned())
}

/// The call's headers from the record's, the link's reserved names left out.
fn call_headers<H: Headers>(headers: Option<&H>) -> CallHeaders {
    let mut out = CallHeaders::new();
    if let Some(headers) = headers {
        for index in 0..headers.count() {
            let header = headers.get(index);
            if matches!(header.key, KIND | REPLY_TO | CORRELATION) {
                continue;
            }
            if let Some(value) = header.value {
                out.insert(header.key, String::from_utf8_lossy(value).into_owned());
            }
        }
    }
    out
}

/// The reply frame with the caller's own `id`, read from the correlation id: the server wrote its
/// local id.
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

/// A value whose drop runs on a thread of its own, for a librdkafka consumer, whose drop leaves the
/// group and polls until librdkafka confirms, about a tenth of a second with the broker up and
/// without bound once the broker is gone, for an admin client, whose drop joins its polling
/// thread, about a tenth of a second, and for the server's producer, whose drop joins its polling
/// thread and flushes for up to half a second. On a runtime worker each stalls every task
/// scheduled there.
struct Detached<T: Send + 'static>(Option<T>);

impl<T: Send + 'static> Detached<T> {
    fn new(value: T) -> Self {
        Detached(Some(value))
    }

    /// The value, for a caller that drops it with [`drop_detached`] and waits for the drop.
    fn into_inner(mut self) -> T {
        self.0.take().expect("the value is taken only once")
    }
}

impl<T: Send + 'static> Deref for Detached<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.as_ref().expect("the value is taken only by the drop")
    }
}

impl<T: Send + 'static> Drop for Detached<T> {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            drop(drop_detached(value));
        }
    }
}

/// Drops `value` on a thread of its own and answers once the drop has finished: a consumer, or a
/// producer, whose drop flushes for up to half a second before closing its connections.
/// Not a `spawn_blocking` task: a runtime waits for those as it shuts down, and a consumer whose
/// broker is gone would hold it there. A thread that cannot be spawned drops `value` here.
fn drop_detached<T: Send + 'static>(value: T) -> oneshot::Receiver<()> {
    let (done, finished) = oneshot::channel();
    let spawned = std::thread::Builder::new().name("ulo-kafka-drop".to_owned()).spawn(move || {
        drop(value);
        let _ = done.send(());
    });
    if let Err(error) = spawned {
        tracing::warn!(%error, "the Kafka link could not spawn a thread to drop a librdkafka handle on, and dropped it here");
    }
    finished
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::future::{Ready, ready};

    use futures_util::FutureExt;

    use super::*;

    /// The text of the error a `Permanent` refusal wraps, which the startup report prints; the
    /// marker's own `Display` is its label.
    fn wrapped_text(refused: &BoxError) -> String {
        refused.downcast_ref::<Permanent>().and_then(std::error::Error::source).map_or_else(|| refused.to_string(), ToString::to_string)
    }

    /// A pattern is its topic's name, and Kafka's `Topic.validate` refuses a name of more
    /// than 249 characters, a character outside `[a-zA-Z0-9._-]`, and `.` and `..`. Each is
    /// refused by `subscribable`, every one named in one `Permanent` refusal that `listen` repeats,
    /// and the names at the edges are accepted. Planted breaks: the limit read as 255; `/` let
    /// through.
    #[test]
    fn subscribable_refuses_a_pattern_kafka_names_no_topic() {
        let link = Kafka::brokers("127.0.0.1:9092");
        let served = [Subscription::from(Pattern::from("t".repeat(249))), Subscription::new("a.B_c-9", Instances::Every), Subscription::from(Pattern::from("..."))];
        link.subscribable(&served).expect("patterns Kafka names topics are accepted");
        let unusable = ["t".repeat(250), "orders/create".to_owned(), "orders:create".to_owned(), "caf\u{e9}".to_owned(), ".".to_owned(), "..".to_owned(), String::new()];
        for pattern in &unusable {
            let refused = link.subscribable(&[Subscription::from(Pattern::from(pattern.as_str()))]).expect_err(pattern);
            assert!(refused.is::<Permanent>(), "a pattern Kafka names no topic is refused as retryable: {refused}");
            assert!(wrapped_text(&refused).contains(&format!("pattern `{pattern}`")), "the refusal names the pattern: {refused:?}");
        }
        let all: Vec<Subscription> = unusable.iter().map(|pattern| Subscription::from(Pattern::from(pattern.as_str()))).collect();
        let refused = wrapped_text(&link.subscribable(&all).expect_err("seven unusable patterns were accepted"));
        assert_eq!(refused.matches("pattern `").count(), unusable.len(), "every unusable pattern is named once: {refused}");
        assert!(refused.contains("is 250 bytes, past Kafka's 249-character limit"), "the long pattern's reason: {refused}");
    }

    /// A character Kafka's names do not hold is named in the startup refusal, `/` and `:`
    /// among them. Planted break: the reason without the character.
    #[test]
    fn the_refusal_names_the_character_kafka_names_do_not_hold() {
        let link = Kafka::brokers("127.0.0.1:9092");
        for (pattern, held) in [("orders/create", "/"), ("orders:create", ":"), ("caf\u{e9}", "\u{e9}"), ("a b", " ")] {
            let refused = wrapped_text(&link.subscribable(&[Subscription::from(Pattern::from(pattern))]).expect_err(pattern));
            assert!(refused.contains(&format!("pattern `{pattern}` holds `{held}`, which a Kafka topic's name cannot")), "{refused}");
        }
    }

    /// Kafka reads `.` and `_` in a topic's name as one character and refuses the second
    /// of two topics alike under it `InvalidTopic`, so `subscribable` refuses two such patterns,
    /// and a pattern colliding so with the link's own control topic, naming both. Planted break: no
    /// collision check, which accepts `a.b` beside `a_b`.
    #[test]
    fn subscribable_refuses_patterns_whose_topics_collide() {
        let link = Kafka::brokers("127.0.0.1:9092");
        link.subscribable(&[Subscription::from(Pattern::from("a.b")), Subscription::from(Pattern::from("a-b"))]).expect("`a.b` and `a-b` do not collide");
        let refused = link
            .subscribable(&[Subscription::from(Pattern::from("a.b")), Subscription::from(Pattern::from("a_b"))])
            .expect_err("`a.b` beside `a_b` was accepted");
        assert!(refused.is::<Permanent>(), "a collision is refused as retryable: {refused}");
        assert!(wrapped_text(&refused).contains("patterns `a.b` and `a_b` collide as Kafka topics"), "{refused:?}");
        let control = link.subscribable(&[Subscription::from(Pattern::from("ulo_rpc.control"))]).expect_err("a pattern colliding with the control topic was accepted");
        assert!(wrapped_text(&control).contains("pattern `ulo_rpc.control` collides with the link's control topic `ulo.rpc.control`"), "{control:?}");
    }

    /// A `reply_topic` Kafka names no topic is refused where the client takes the link, by
    /// the rule a pattern follows, `RpcClient::new` answering `UnusableLink` with the name's refusal
    /// as its source, `NameInvalid` for a character and `NameTooLong` past 249 bytes, and so is one
    /// colliding with the control topic; a valid one is taken. Planted breaks: the check left at
    /// `connect`, which builds the client; no collision check, which takes `ulo_rpc_control`.
    #[test]
    fn a_reply_topic_kafka_names_no_topic_is_refused_where_the_client_takes_the_link() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(async {
            let handed: Arc<dyn Runtime> = Arc::new(Tokio::current());
            let long = "r".repeat(250);
            let refused = |topic: &str| match ulo_rpc::RpcClient::new(Kafka::brokers("127.0.0.1:9").reply_topic(topic), Arc::clone(&handed)) {
                Ok(_) => panic!("a client with the reply topic `{topic}` was built"),
                Err(refused) => refused,
            };
            let invalid = refused("orders/replies");
            let source = std::error::Error::source(&invalid).expect("the refusal carries the link's");
            let invalid_name = source.downcast_ref::<NameInvalid>().unwrap_or_else(|| panic!("refused other than as `NameInvalid`: {source}"));
            assert_eq!((invalid_name.what, invalid_name.name.as_str()), ("reply topic", "orders/replies"));
            let too_long = refused(&long);
            let source = std::error::Error::source(&too_long).expect("the refusal carries the link's");
            let long_name = source.downcast_ref::<NameTooLong>().unwrap_or_else(|| panic!("refused other than as `NameTooLong`: {source}"));
            assert_eq!((long_name.what, long_name.name.len(), long_name.limit), ("reply topic", 250, 249));
            for colliding in ["ulo.rpc.control", "ulo_rpc_control"] {
                let collision = refused(colliding);
                let source = std::error::Error::source(&collision).expect("the refusal carries the link's").to_string();
                assert!(source.contains("collides with the link's control topic `ulo.rpc.control`"), "{source}");
            }
            ulo_rpc::RpcClient::new(Kafka::brokers("127.0.0.1:9").reply_topic("orders.replies"), handed).expect("a valid reply topic is taken");
        });
    }

    /// Brokers a server's `prepare` would refuse are refused where the client takes the link,
    /// `RpcClient::new` answering `UnusableLink` with the link's refusal as its source, where each
    /// call failed `Unavailable`. Planted break: the brokers parsed in `prepare` and `connect`
    /// alone.
    #[test]
    fn brokers_that_can_never_connect_are_refused_where_the_client_takes_the_link() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(async {
            let handed: Arc<dyn Runtime> = Arc::new(Tokio::current());
            for (brokers, refusal) in [
                ("user:pw@127.0.0.1:9", "hold an `@`"),
                ("127.0.0.1", "entry 1 of the Kafka link's brokers is not `[scheme://]host:port`"),
                (" , ", "names no broker"),
            ] {
                let refused = match ulo_rpc::RpcClient::new(Kafka::brokers(brokers), Arc::clone(&handed)) {
                    Ok(_) => panic!("a client on the brokers `{brokers}` was built"),
                    Err(refused) => refused,
                };
                let source = std::error::Error::source(&refused).expect("the refusal carries the link's").to_string();
                assert!(source.contains(refusal), "`{brokers}`: {source}");
            }
        });
    }

    /// A `topic_partitions` or `replication_factor` below 1, with which the client could never
    /// create its reply topic, is refused where the client takes the link. Planted break: the
    /// check in `prepare` alone, which builds both clients.
    #[test]
    fn a_partition_or_replication_count_below_one_is_refused_where_the_client_takes_the_link() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(async {
            let handed: Arc<dyn Runtime> = Arc::new(Tokio::current());
            for link in [Kafka::brokers("127.0.0.1:9").topic_partitions(0), Kafka::brokers("127.0.0.1:9").replication_factor(-1)] {
                let refused = match ulo_rpc::RpcClient::new(link, Arc::clone(&handed)) {
                    Ok(_) => panic!("a client was built with a count below 1"),
                    Err(refused) => refused,
                };
                let source = std::error::Error::source(&refused).expect("the refusal carries the link's").to_string();
                assert!(source.contains("must each be at least 1"), "{source}");
            }
        });
    }

    /// The client refuses a frame on a pattern Kafka names no topic before it is produced, as
    /// `NameTooLong` past 249 bytes and `NameInvalid` for its characters, which `RpcClient`
    /// answers `BadRequest`, so no retry sends it; a frame on a control lane is not refused.
    /// Planted break: the refusal left as the broker's `InvalidTopic`, which the client answers
    /// `Unavailable`.
    #[test]
    fn a_client_frame_on_a_pattern_kafka_names_no_topic_is_refused() {
        let named = |what, pattern: &str| topic_of(what, &Pattern::from(pattern));
        named("request pattern", &"t".repeat(249)).expect("a 249-byte pattern is a topic's name");
        let long = named("request pattern", &"t".repeat(250)).expect_err("a 250-byte pattern was produced to");
        let long = long.downcast_ref::<NameTooLong>().unwrap_or_else(|| panic!("refused other than as `NameTooLong`: {long}"));
        assert_eq!((long.what, long.name.len(), long.limit), ("request pattern", 250, 249));
        for (what, pattern) in [("stream pattern", "orders/create"), ("event pattern", "orders:create"), ("request pattern", "..")] {
            let refused = named(what, pattern).expect_err(pattern);
            let invalid = refused.downcast_ref::<NameInvalid>().unwrap_or_else(|| panic!("refused other than as `NameInvalid`: {refused}"));
            assert_eq!((invalid.what, invalid.name.as_str()), (what, pattern));
        }
    }

    /// The server's shed log names the link by it as answered.
    #[test]
    fn the_endpoint_is_each_broker_without_its_credentials() {
        let brokers = "user:pass@broker1:9092, ssl://u:pass@broker2:9093?x=pass,broker3:9094";
        let endpoint = Link::endpoint(&Kafka::brokers(brokers)).expect("an endpoint");
        assert_eq!(endpoint, "broker1:9092,ssl://broker2:9093,[unreadable]", "`broker3:9094` could continue the query before it");
        assert!(!endpoint.contains("pass") && !endpoint.contains("user"), "a credential reached the endpoint: {endpoint}");
        let split = Link::endpoint(&Kafka::brokers("u:12,34@h:9092")).expect("an endpoint");
        assert_eq!(split, "[unreadable],h:9092", "a password holding a comma leaves its start unreported");
    }

    /// The connect timeout is shown whole and carries no credential. Planted break: the timeout
    /// naming the setting as written.
    #[test]
    fn the_connect_timeout_carries_no_credentials() {
        let link = Kafka::brokers("user:hunter2-sentinel@broker1:9092");
        let timed_out = link.connect_timed_out();
        let shown = format!("{timed_out} {timed_out:?} {}", timed_out.address());
        assert!(shown.contains("broker1:9092"), "{shown}");
        assert!(!shown.contains("hunter2-sentinel"), "{shown}");
    }

    /// An entry that is not `[scheme://]host:port` is refused by its place in the list. The whole
    /// message is compared, so none of the setting is in it. Planted breaks: the port checked
    /// alone, which takes a query, a path or `%40` before it; the port left to `u16::from_str`,
    /// which takes `+9092`; any bracketed text, or any zone, taken as an IPv6 host; an empty
    /// label taken; a `host:port` over 255 bytes taken; the refusal quoting the entry.
    #[test]
    fn an_entry_that_is_not_host_port_is_refused_quoting_none_of_the_setting() {
        let refused = |brokers: &str, position: u32| {
            let refusal = Brokers::parse(brokers).err().unwrap_or_else(|| panic!("`{brokers}` was accepted")).to_string();
            let expected = format!(
                "entry {position} of the Kafka link's brokers is not `[scheme://]host:port`: a scheme is `plaintext` or `ssl`, and a \
                 host a DNS name, an IPv4 address or a bracketed IPv6 address"
            );
            assert_eq!(refusal, expected, "`{brokers}`");
        };
        for entry in [
            "broker1",
            "broker1:",
            "broker1:port",
            "broker1:65536",
            "broker1:+9092",
            "broker1:-1",
            ":9092",
            ".:9092",
            "a..b:9092",
            ".broker1:9092",
            "broker 1:9092",
            "broker1 :9092",
            "broker1:9092?pw=x:9093",
            "broker1:9092#x:1",
            "broker1?pw=x:9092",
            "broker1#x:9092",
            "broker1/x:9092",
            "broker1:9092/",
            "user%40broker1:9092",
            "user:pw%40broker1:9092",
            "caf\u{e9}:9092",
            "::1:9092",
            "2001:db8::7",
            "[::1]",
            "[::1:9092",
            "::1]:9092",
            "[]:9092",
            "[broker1]:9092",
            "[127.0.0.1]:9092",
            "[::1]x:9092",
            "[fe80::1%]:9092",
            "[fe80::1%en0/x]:9092",
            "[fe80::1%25%40]:9092",
            "sasl_ssl://broker1:9092",
            "sasl_plaintext://broker1:9092",
            "kafka://broker1:9092",
            "plaintext://plaintext://broker1:9092",
            "plaintext://broker1:9092/",
            "plaintext://",
        ] {
            refused(entry, 1);
            refused(&format!("broker0:9092,{entry}"), 2);
        }
        refused("broker0:9092,,broker1", 3);
        refused("broker1?password=abc:9092,hunter2-sentinel", 1);
        refused(&format!("{}:65535", "a".repeat(250)), 1);
        refused(&format!("{}:000", "a".repeat(254)), 1);
        refused(&format!("[fe80::1%{}]:9092", "e".repeat(241)), 1);
    }

    /// Every `[scheme://]host:port` form is taken and handed to librdkafka without its scheme.
    /// Planted breaks: no `_` in a name; no trailing dot; no bracketed host; no zone; the scheme
    /// read in lower case alone; the entries untrimmed, or the empty one refused; a port's leading
    /// zeros counted toward `host:port`'s 255 bytes, or the bound off by one.
    #[test]
    fn each_host_port_entry_is_taken_without_its_scheme() {
        for (written, taken) in [
            ("broker1:9092", "broker1:9092"),
            ("localhost:0", "localhost:0"),
            ("kafka-1.default.svc.cluster.local:65535", "kafka-1.default.svc.cluster.local:65535"),
            ("broker1.example.com.:9092", "broker1.example.com.:9092"),
            ("my_project_kafka_1:9092", "my_project_kafka_1:9092"),
            ("xn--caf-dma:9092", "xn--caf-dma:9092"),
            ("10.0.0.7:9092", "10.0.0.7:9092"),
            ("[::1]:9092", "[::1]:9092"),
            ("[2001:DB8::7]:9092", "[2001:DB8::7]:9092"),
            ("[::ffff:10.0.0.7]:9092", "[::ffff:10.0.0.7]:9092"),
            ("[fe80::1%en0]:9092", "[fe80::1%en0]:9092"),
            ("[fe80::1%eth0.100]:9092", "[fe80::1%eth0.100]:9092"),
            ("[fe80::1%4]:9092", "[fe80::1%4]:9092"),
            ("plaintext://broker1:9092", "broker1:9092"),
            ("PlainText://[::1]:9092", "[::1]:9092"),
            (" broker1:9092 , plaintext://broker2:9093,, ", "broker1:9092,broker2:9093"),
        ] {
            let brokers = Brokers::parse(written).unwrap_or_else(|refusal| panic!("`{written}` was refused: {refusal}"));
            assert_eq!((brokers.list.as_str(), brokers.ssl), (taken, false), "`{written}`");
        }
        for written in [format!("{}:65535", "a".repeat(249)), format!("{}:0009", "a".repeat(252)), format!("{}:0", "a".repeat(253))] {
            let brokers = Brokers::parse(&written).unwrap_or_else(|refusal| panic!("a {}-byte entry was refused: {refusal}", written.len()));
            assert_eq!(brokers.list, written);
        }
        let secure = Brokers::parse("SSL://broker1:9093,ssl://[::1]:9093").map(|brokers| (brokers.list, brokers.ssl));
        match (cfg!(feature = "tls"), secure) {
            (true, Ok(taken)) => assert_eq!(taken, ("broker1:9093,[::1]:9093".to_owned(), true)),
            (false, Err(refusal)) => assert!(refusal.to_string().contains("which needs the crate's `tls` feature"), "{refusal}"),
            (tls, answer) => panic!("`ssl://` entries, the `tls` feature {tls}: {answer:?}"),
        }
    }

    /// An entry holding `@` is refused, `host:port` after it or not, and the refusal quotes none
    /// of the setting, a userinfo holding a comma, `//` or `://` included. Planted breaks: no
    /// refusal; the refusal quoting the setting as written, or as `setting_url_list` reports it,
    /// which keeps every list's `broker1` and the last list's `user`; the check made entry by
    /// entry, which quotes the part before the comma as a malformed broker.
    #[test]
    fn a_broker_entry_holding_an_at_is_refused_quoting_none_of_the_setting() {
        for brokers in [
            "sentinel@broker1:9092",
            "user:hunter2-sentinel@broker1:9092",
            "ssl://user:hunter2-sentinel@broker1:9092",
            "broker0:9092,user:hunter2-sentinel@broker1:9092",
            "hunter2,sentinel@broker1:9092",
            "ssl://user:1234,ssl://sentinel@broker1:9092",
            "user:1234,//sentinel@broker1:9092",
            "user://hunter2-sentinel@broker1:9092",
        ] {
            let refusal = Brokers::parse(brokers).err().unwrap_or_else(|| panic!("`{brokers}` was accepted")).to_string();
            assert!(refusal.contains("hold an `@`"), "`{brokers}`: {refusal}");
            for planted in ["user", "1234", "hunter2", "sentinel", "broker0", "broker1"] {
                assert!(!refusal.contains(planted), "`{brokers}` quoted `{planted}`: {refusal}");
            }
        }
    }

    /// The partition watcher compares each topic's count on its own: a failed read beside them
    /// keeps its own topic's count and hides no change on another, and a deleted topic, read as
    /// 0 partitions, is a change. Planted break: the reads collected into one `Result`.
    #[test]
    fn a_failed_partition_read_hides_no_change_on_the_other_topics() {
        let mut topics = vec![("failing".to_owned(), 1), ("grown".to_owned(), 1), ("deleted".to_owned(), 2), ("same".to_owned(), 4)];
        let seen = compare_counts(&mut topics, vec![Err("the broker did not answer".into()), Ok(3), Ok(0), Ok(4)]);
        let seen: Vec<String> = seen
            .iter()
            .map(|seen| match seen {
                Seen::Changed { topic, before, after } => format!("{topic}: {before} -> {after}"),
                Seen::Unread { topic, error } => format!("{topic}: unread, {error}"),
            })
            .collect();
        assert_eq!(seen, ["failing: unread, the broker did not answer", "grown: 1 -> 3", "deleted: 2 -> 0"]);
        assert_eq!(topics, [("failing".to_owned(), 1), ("grown".to_owned(), 3), ("deleted".to_owned(), 0), ("same".to_owned(), 4)]);
    }

    /// A clock that `sleep` advances, starting at `start`, or, `refusing`, one whose runtime has
    /// shut down: each sleep is refused and the clock stands still.
    struct Clock {
        now: Cell<Instant>,
        slept: RefCell<Vec<Duration>>,
        refusing: bool,
    }

    impl Clock {
        fn new(start: Instant) -> Self {
            Clock { now: Cell::new(start), slept: RefCell::new(Vec::new()), refusing: false }
        }

        fn sleep(&self, d: Duration) -> Ready<Result<(), Refused>> {
            self.slept.borrow_mut().push(d);
            if self.refusing {
                return ready(Err(Refused::new()));
            }
            self.now.set(self.now.get() + d);
            ready(Ok(()))
        }
    }

    fn failing(code: RDKafkaErrorCode) -> BoxError {
        BoxError::from(KafkaError::MetadataFetch(code))
    }

    /// `coordinator_retried` run to its end: every attempt and sleep here is ready at once.
    fn retried<T>(
        deadline: Instant,
        mut attempt: impl FnMut(Duration) -> Result<T, BoxError>,
        clock: &Clock,
    ) -> Result<T, BoxError> {
        coordinator_retried(deadline, |left| ready(attempt(left)), |d| clock.sleep(d), || clock.now.get())
            .now_or_never()
            .expect("every attempt and sleep is ready at once")
    }

    fn code_of(outcome: &Result<(), BoxError>) -> Option<RDKafkaErrorCode> {
        match outcome.as_ref().err().and_then(|error| error.downcast_ref::<KafkaError>()) {
            Some(KafkaError::MetadataFetch(code)) => Some(*code),
            _ => None,
        }
    }

    #[test]
    fn each_coordinator_error_is_retried_until_the_read_succeeds() {
        for code in [
            RDKafkaErrorCode::NotCoordinator,
            RDKafkaErrorCode::CoordinatorLoadInProgress,
            RDKafkaErrorCode::CoordinatorNotAvailable,
        ] {
            let start = Instant::now();
            let clock = Clock::new(start);
            let mut calls = 0;
            let outcome = retried(
                start + ANCHOR_TIMEOUT,
                |_| {
                    calls += 1;
                    if calls < 3 { Err(failing(code)) } else { Ok(calls) }
                },
                &clock,
            );
            assert_eq!(outcome.ok(), Some(3), "{code:?} was not retried until the read succeeded");
            assert_eq!(*clock.slept.borrow(), vec![RETRY_BACKOFF, RETRY_BACKOFF * 2], "{code:?}: the waits between attempts");
        }
    }

    #[test]
    fn any_other_error_fails_at_once() {
        let start = Instant::now();
        let clock = Clock::new(start);
        let mut calls = 0;
        let outcome: Result<(), BoxError> = retried(
            start + ANCHOR_TIMEOUT,
            |_| {
                calls += 1;
                Err(failing(RDKafkaErrorCode::BrokerTransportFailure))
            },
            &clock,
        );
        assert_eq!(code_of(&outcome), Some(RDKafkaErrorCode::BrokerTransportFailure), "{outcome:?}");
        assert_eq!(calls, 1, "an error other than the coordinator's three was retried");
        assert!(clock.slept.borrow().is_empty());
    }

    #[test]
    fn retries_stop_before_the_deadline_and_return_the_last_error() {
        let start = Instant::now();
        let clock = Clock::new(start);
        let mut remaining = Vec::new();
        let outcome: Result<(), BoxError> = retried(
            start + ANCHOR_TIMEOUT,
            |left| {
                remaining.push(left);
                Err(failing(RDKafkaErrorCode::CoordinatorLoadInProgress))
            },
            &clock,
        );
        assert_eq!(code_of(&outcome), Some(RDKafkaErrorCode::CoordinatorLoadInProgress), "{outcome:?}");
        let slept: Duration = clock.slept.borrow().iter().sum();
        assert!(slept < ANCHOR_TIMEOUT, "the retries slept {slept:?}, past the {ANCHOR_TIMEOUT:?} timeout");
        assert_eq!(remaining.first(), Some(&ANCHOR_TIMEOUT), "the first attempt was not given the whole timeout");
        assert!(remaining.windows(2).all(|pair| pair[1] < pair[0]), "each attempt was not given what was left: {remaining:?}");
    }

    /// The attempts after which a loop still retrying is taken to spin: its clock stands still, so
    /// nothing else would end it.
    const TURNS: usize = 3;

    /// A clock that refuses the backoff, its runtime shut down, ends the retries after the one
    /// refused wait, as a `Permanent` `RuntimeShutDown` whose source is the last attempt's error.
    #[test]
    fn a_refused_backoff_ends_the_retries() {
        let start = Instant::now();
        let clock = Clock { refusing: true, ..Clock::new(start) };
        let mut calls = 0;
        let outcome: Result<(), BoxError> = retried(
            start + ANCHOR_TIMEOUT,
            |_| {
                calls += 1;
                assert!(calls <= TURNS, "coordinator_retried retried {calls} times on a clock that refused every backoff");
                Err(failing(RDKafkaErrorCode::CoordinatorNotAvailable))
            },
            &clock,
        );
        let error = outcome.expect_err("the retries ended without an error");
        let permanent = error.downcast_ref::<Permanent>().unwrap_or_else(|| panic!("the refusal is not `Permanent`: {error:?}"));
        let shut_down = std::error::Error::source(permanent)
            .and_then(|inner| inner.downcast_ref::<RuntimeShutDown>())
            .unwrap_or_else(|| panic!("the `Permanent` does not hold a `RuntimeShutDown`: {error:?}"));
        let last = std::error::Error::source(shut_down).expect("the refusal carries the last attempt's error");
        assert!(
            matches!(last.downcast_ref::<KafkaError>(), Some(KafkaError::MetadataFetch(RDKafkaErrorCode::CoordinatorNotAvailable))),
            "the refusal's source is not the last attempt's error: {last:?}"
        );
        assert_eq!((calls, clock.slept.borrow().len()), (1, 1), "the attempts and backoffs on a clock refusing the backoff");
    }

    /// What the link hands every client it creates, as librdkafka's settings.
    mod sasl {
        use rdkafka::admin::AdminClient;
        use rdkafka::consumer::BaseConsumer;

        use super::*;

        const SENTINEL_USER: &str = "alice-sentinel";
        const SENTINEL_PASSWORD: &str = "hunter2-sentinel";

        fn link(brokers: &str, mechanism: SaslMechanism) -> Kafka {
            Kafka::brokers(brokers).sasl(mechanism, SENTINEL_USER, Secret::new(SENTINEL_PASSWORD.to_owned()))
        }

        fn settings(link: &Kafka) -> Vec<(&'static str, Option<String>)> {
            let config = link.config().expect("the link's settings");
            ["security.protocol", "sasl.mechanism", "sasl.username", "sasl.password"].map(|key| (key, config.get(key).map(str::to_owned))).into()
        }

        /// `Link::usable` on a link built inside a runtime, which it requires.
        fn usable(link: impl FnOnce() -> Kafka) -> Result<(), BoxError> {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
            runtime.block_on(async { Link::usable(&link()) })
        }

        /// Planted breaks: `sasl_plaintext` written as `plaintext`; the mechanism's name
        /// misspelled; the username or the password left out.
        #[test]
        fn sasl_over_plaintext_brokers_is_sasl_plaintext() {
            let taken = |mechanism, name: &str| {
                assert_eq!(
                    settings(&link("broker1:9092", mechanism)),
                    [
                        ("security.protocol", Some("sasl_plaintext".to_owned())),
                        ("sasl.mechanism", Some(name.to_owned())),
                        ("sasl.username", Some(SENTINEL_USER.to_owned())),
                        ("sasl.password", Some(SENTINEL_PASSWORD.to_owned())),
                    ]
                );
            };
            taken(SaslMechanism::Plain, "PLAIN");
            if cfg!(feature = "tls") {
                taken(SaslMechanism::ScramSha256, "SCRAM-SHA-256");
                taken(SaslMechanism::ScramSha512, "SCRAM-SHA-512");
            }
        }

        /// Planted break: `sasl_ssl` written as `ssl`, which drops the login.
        #[cfg(feature = "tls")]
        #[test]
        fn sasl_over_ssl_brokers_is_sasl_ssl() {
            let taken = settings(&link("ssl://broker1:9093", SaslMechanism::ScramSha512));
            assert_eq!(taken[0], ("security.protocol", Some("sasl_ssl".to_owned())));
            assert_eq!(taken[1], ("sasl.mechanism", Some("SCRAM-SHA-512".to_owned())));
        }

        /// Planted break: the login set whether or not `sasl` was called.
        #[test]
        fn a_link_without_sasl_sets_none_of_its_keys() {
            let plain = settings(&Kafka::brokers("broker1:9092"));
            assert_eq!(plain, [("security.protocol", None), ("sasl.mechanism", None), ("sasl.username", None), ("sasl.password", None)]);
            if cfg!(feature = "tls") {
                let secure = settings(&Kafka::brokers("ssl://broker1:9093"));
                assert_eq!(secure[0], ("security.protocol", Some("ssl".to_owned())));
                assert_eq!(secure[1..], [("sasl.mechanism", None), ("sasl.username", None), ("sasl.password", None)]);
            }
        }

        /// librdkafka takes the keys the link writes, for each kind of client it creates.
        #[test]
        fn librdkafka_takes_the_settings_for_each_kind_of_client() {
            let config = link("127.0.0.1:9", SaslMechanism::Plain).config().expect("the link's settings");
            let _producer = config.create::<FutureProducer>().expect("a producer");
            let _consumer = config.create::<BaseConsumer>().expect("a consumer");
            let _admin = config.create::<AdminClient<DefaultClientContext>>().expect("an admin client");
        }

        /// Without OpenSSL librdkafka has no SCRAM provider and refuses at client creation, which
        /// is why the link refuses it first.
        #[cfg(not(feature = "tls"))]
        #[test]
        fn librdkafka_without_openssl_refuses_scram_when_it_creates_a_client() {
            let mut config = ClientConfig::new();
            config.set("bootstrap.servers", "127.0.0.1:9").set("security.protocol", "sasl_plaintext").set("sasl.mechanism", "SCRAM-SHA-256");
            config.set("sasl.username", "u").set("sasl.password", "p");
            let refused = config.create::<BaseConsumer>().map(drop).expect_err("a SCRAM client was created without OpenSSL").to_string();
            assert!(refused.contains("No provider for SASL mechanism SCRAM-SHA-256"), "{refused}");
        }

        /// SCRAM is refused where a client takes the link and by a server's `prepare`, naming the
        /// feature, when the build lacks OpenSSL; `PLAIN` is not. Planted break: the check
        /// removed, leaving the refusal to client creation.
        #[test]
        fn scram_is_refused_naming_the_tls_feature_where_the_build_lacks_it() {
            for mechanism in [SaslMechanism::ScramSha256, SaslMechanism::ScramSha512] {
                match (cfg!(feature = "tls"), usable(|| link("127.0.0.1:9", mechanism))) {
                    (true, Ok(())) => {}
                    (false, Err(refusal)) => {
                        let refusal = refusal.to_string();
                        assert!(refusal.contains("needs the crate's `tls` feature"), "{refusal}");
                        assert!(refusal.contains("SCRAM-SHA-"), "{refusal}");
                        assert!(!refusal.contains("sentinel"), "{refusal}");
                    }
                    (tls, answer) => panic!("{mechanism:?}, the `tls` feature {tls}: {answer:?}"),
                }
            }
            usable(|| link("127.0.0.1:9", SaslMechanism::Plain)).expect("PLAIN needs no feature");
        }

        /// Without the check a NUL fails each client's creation as rdkafka's `FFI nul error`.
        /// Planted break: the check removed, so the refusal is rdkafka's.
        #[test]
        fn a_user_or_password_holding_a_nul_is_refused_quoting_neither() {
            let user = Kafka::brokers("127.0.0.1:9").sasl(SaslMechanism::Plain, format!("{SENTINEL_USER}\0"), Secret::new(SENTINEL_PASSWORD.to_owned()));
            let password = Kafka::brokers("127.0.0.1:9").sasl(SaslMechanism::Plain, SENTINEL_USER, Secret::new(format!("{SENTINEL_PASSWORD}\0")));
            for (link, wanted) in [(user, "SASL user holds a NUL byte"), (password, "SASL password holds a NUL byte")] {
                let refusal = link.config().map(drop).expect_err("a NUL was accepted").to_string();
                assert!(refusal.contains(wanted) && !refusal.contains("sentinel"), "{refusal}");
            }
        }

        /// librdkafka would send `user` and `password` without their leading white space. Planted
        /// break: the check removed.
        #[test]
        fn a_user_or_password_starting_with_white_space_is_refused_quoting_neither() {
            for (user, password, wanted) in [
                (format!(" {SENTINEL_USER}"), SENTINEL_PASSWORD.to_owned(), "SASL user starts with white space"),
                (SENTINEL_USER.to_owned(), format!("\t{SENTINEL_PASSWORD}"), "SASL password starts with white space"),
            ] {
                let link = Kafka::brokers("127.0.0.1:9").sasl(SaslMechanism::Plain, user, Secret::new(password));
                let refusal = link.config().map(drop).expect_err("a leading space was accepted").to_string();
                assert!(refusal.contains(wanted) && !refusal.contains("sentinel"), "{refusal}");
            }
            let trailing = Kafka::brokers("127.0.0.1:9").sasl(SaslMechanism::Plain, format!("{SENTINEL_USER} "), Secret::new(format!("{SENTINEL_PASSWORD} ")));
            trailing.config().expect("librdkafka keeps trailing white space");
        }

        /// Planted break: `Debug` over the plain strings.
        #[test]
        fn debug_prints_neither_the_user_nor_the_password() {
            let shown = format!("{:?}", link("127.0.0.1:9", SaslMechanism::Plain).sasl.expect("a login"));
            assert_eq!(shown, "Sasl { mechanism: Plain, user: Secret([redacted]), password: Secret([redacted]) }");
        }
    }

    /// A client's `connect` failing after its reply consumer exists, against a broker in a
    /// container of its own.
    #[cfg(feature = "integration")]
    mod failed_connect {
        use std::net::{Ipv4Addr, SocketAddr};
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::thread::{self, ThreadId};

        use testcontainers::core::{IntoContainerPort, WaitFor};
        use testcontainers::runners::AsyncRunner;
        use testcontainers::{ContainerAsync, ContainerRequest, GenericImage, ImageExt};
        use ulo_rpc_conformance::relay::{Relay, reachable, unshadowed};
        use ulo_rpc_conformance::{Budget, Harness, OnTokio, report, startup_failed};

        use super::*;

        const PORT: u16 = 9092;

        /// Container starts tried before the test fails. On a loaded host the container can exit
        /// before the broker prints its ready line.
        const START_ATTEMPTS: u32 = 3;
        const START_PAUSE: Duration = Duration::from_secs(2);

        /// How many connects the test fails, each with a reply consumer of its own to drop.
        const CONNECTS: usize = 3;

        /// The planted producer failures, one per connect.
        static FAILED: AtomicUsize = AtomicUsize::new(0);

        /// The step after the reply consumer, failing.
        fn failing_producer(_: &ClientConfig) -> Result<FutureProducer, BoxError> {
            FAILED.fetch_add(1, Ordering::SeqCst);
            Err("a producer the test refuses".into())
        }

        fn image(advertised: &str) -> ContainerRequest<GenericImage> {
            GenericImage::new("apache/kafka-native", "3.8.0")
                .with_exposed_port(PORT.tcp())
                .with_wait_for(WaitFor::message_on_stdout("Kafka Server started"))
                .with_env_var("CLUSTER_ID", "ulo-rpc-kafka-failed-connect")
                .with_env_var("KAFKA_NODE_ID", "1")
                .with_env_var("KAFKA_PROCESS_ROLES", "broker,controller")
                .with_env_var("KAFKA_CONTROLLER_QUORUM_VOTERS", "1@localhost:9093")
                .with_env_var("KAFKA_CONTROLLER_LISTENER_NAMES", "CONTROLLER")
                .with_env_var("KAFKA_LISTENERS", "CLIENT://:9092,CONTROLLER://:9093,BROKER://:9094")
                .with_env_var("KAFKA_ADVERTISED_LISTENERS", advertised)
                .with_env_var("KAFKA_LISTENER_SECURITY_PROTOCOL_MAP", "CLIENT:PLAINTEXT,CONTROLLER:PLAINTEXT,BROKER:PLAINTEXT")
                .with_env_var("KAFKA_INTER_BROKER_LISTENER_NAME", "BROKER")
                .with_env_var("KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR", "1")
                .with_env_var("KAFKA_OFFSETS_TOPIC_NUM_PARTITIONS", "1")
                .with_env_var("KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR", "1")
                .with_env_var("KAFKA_TRANSACTION_STATE_LOG_MIN_ISR", "1")
                .with_env_var("KAFKA_GROUP_INITIAL_REBALANCE_DELAY_MS", "0")
        }

        /// Starts the broker container, waiting for its ready line, and tries again after a short
        /// pause when a start fails.
        async fn started(advertised: &str) -> ContainerAsync<GenericImage> {
            let mut last = String::new();
            for attempt in 1..=START_ATTEMPTS {
                match image(advertised).start().await {
                    Ok(container) => return container,
                    Err(error) => {
                        last = report(&error);
                        eprintln!("the Kafka container did not start (attempt {attempt} of {START_ATTEMPTS}): {last}");
                    }
                }
                if attempt < START_ATTEMPTS {
                    tokio::time::sleep(START_PAUSE).await;
                }
            }
            startup_failed!("the Kafka container did not start in any of {START_ATTEMPTS} attempts; last error: {last}")
        }

        /// A single-node KRaft broker whose one client listener advertises a relay bound before the
        /// container starts, since a Kafka client connects wherever the metadata says.
        pub(super) async fn kraft() -> (Relay, ContainerAsync<GenericImage>) {
            let relay = Relay::bind().await;
            let advertised = format!(
                "CLIENT://{},BROKER://localhost:9094",
                relay.local_addr().unwrap_or_else(|error| startup_failed!("the relay has no address: {}", report(&error)))
            );
            let (container, addrs) = unshadowed("the Kafka container", || {
                let advertised = advertised.clone();
                async move {
                    let container = started(&advertised).await;
                    let port = container
                        .get_host_port_ipv4(PORT)
                        .await
                        .unwrap_or_else(|error| startup_failed!("the Kafka listener is not mapped: {}", report(&error)));
                    (container, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))])
                }
            })
            .await;
            reachable(addrs[0], Duration::from_secs(10)).await;
            (Relay::listen(relay, addrs[0]), container)
        }

        /// A client's `connect` that fails after its reply consumer exists drops the consumer
        /// on a thread of its own. Polled on one thread beside a task ticking every tenth of the
        /// suite's [`Budget::stall`], three connects whose producer the test refuses each create
        /// the reply topic, create and assign the consumer and fail; the longest gap between two
        /// ticks stays under the bound. A consumer dropped on the thread polling the connect closes
        /// there, which librdkafka confirms only after polling.
        #[test]
        fn a_connect_failing_after_its_reply_consumer_does_not_stall_the_thread() {
            OnTokio::block_on_one_thread(async {
                let (relay, _container) = kraft().await;
                let bound = Budget::default().stall;
                let mut link = Kafka::brokers(relay.addr().to_string());
                link.client_producer = failing_producer;
                let runtime: Arc<dyn Runtime> = Arc::new(Tokio::current());

                let stop = Arc::new(AtomicBool::new(false));
                let ticker = tokio::spawn({
                    let stop = Arc::clone(&stop);
                    async move {
                        let (mut longest, mut count, mut threads) = (Duration::ZERO, 0usize, Vec::<ThreadId>::new());
                        let mut last = Instant::now();
                        while !stop.load(Ordering::Acquire) {
                            tokio::time::sleep(bound / 10).await;
                            let now = Instant::now();
                            longest = longest.max(now - last);
                            last = now;
                            count += 1;
                            if !threads.contains(&thread::current().id()) {
                                threads.push(thread::current().id());
                            }
                        }
                        (longest, count, threads)
                    }
                });
                for _ in 0..CONNECTS {
                    match link.connect(&runtime).await {
                        Ok(_) => panic!("a connect whose producer was refused succeeded"),
                        Err(error) => assert!(error.to_string().contains("a producer the test refuses"), "the connect failed otherwise: {error}"),
                    }
                }
                stop.store(true, Ordering::Release);
                let (longest, count, threads) = ticker.await.expect("the ticker does not panic");

                assert_eq!(FAILED.load(Ordering::SeqCst), CONNECTS, "a connect failed before it reached its producer");
                assert_eq!(threads, vec![thread::current().id()], "the ticker was polled on a thread other than the test's");
                assert!(count >= 1, "the ticker never ticked while {CONNECTS} connects failed");
                assert!(
                    longest < bound,
                    "the test's thread went {:.1} ms without polling the ticker while {CONNECTS} connects failed after their reply consumer; the bound is {:.1} ms",
                    longest.as_secs_f64() * 1e3,
                    bound.as_secs_f64() * 1e3
                );
            });
        }
    }

    /// A server's consumers of its own, against a broker in a container of its own per test:
    /// `listen` returns once each is assigned, within `connect_within`, and the partition watcher
    /// logs a topic whose partition count changed after `listen`. The connect bound and the
    /// watcher's refresh run on a scripted clock, so neither elapses in real time.
    #[cfg(feature = "integration")]
    mod own_consumers {
        use std::sync::Mutex as StdMutex;

        use rdkafka::admin::NewPartitions;
        use tokio::sync::Semaphore;
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record as SpanRecord};
        use tracing::{Event, Level, Metadata};
        use ulo::testing::ScriptedTimer;
        use ulo_rpc_conformance::relay::Relay;

        use super::failed_connect::kraft;
        use super::*;

        /// How long a test waits, in real time, for the link to reach a state it then acts on.
        const PATIENCE: Duration = Duration::from_secs(30);

        /// The link's `connect_within` in these tests, a length the scripted clock times.
        const WITHIN: Duration = Duration::from_secs(3);

        /// The `every_instance` topics, one per test.
        const RELEASED: &str = "own.released.every";
        const HELD: &str = "own.held.every";
        const WATCHED: &str = "own.watched.every";
        const REFUSED: &str = "own.refused.every";

        /// What the refusing seam fails the assignment with.
        const REFUSAL: &str = "the test refuses the assignment";

        /// Events produced while the assignment is held, and after `listen` returns.
        const WHILE_HELD: u32 = 5;
        const AFTER_BIND: u32 = 20;

        /// The app's clock as the link reads it: a wait of [`WITHIN`] or of [`METADATA_REFRESH`]
        /// ends once the test advances the scripted clock past it, and every other, the anchor's
        /// backoff among them, in real time.
        #[derive(Clone, Default)]
        struct Clock(ScriptedTimer);

        impl Clock {
            fn scripted(length: Duration) -> bool {
                length == WITHIN || length == METADATA_REFRESH
            }
        }

        impl Timer for Clock {
            fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
                if Clock::scripted(d) { self.0.sleep(d) } else { Box::pin(tokio::time::sleep(d)) }
            }

            fn now(&self) -> Instant {
                Instant::now()
            }

            fn try_sleep(&self, d: Duration) -> BoxFuture<'static, Result<(), Refused>> {
                if Clock::scripted(d) {
                    self.0.try_sleep(d)
                } else {
                    Box::pin(async move {
                        tokio::time::sleep(d).await;
                        Ok(())
                    })
                }
            }
        }

        /// Holds the assignment of a consumer whose topics include the gate's, entering it, until
        /// the test releases it; a consumer of other topics passes.
        struct Gate {
            topic: &'static str,
            entered: Semaphore,
            released: Semaphore,
        }

        impl Gate {
            const fn new(topic: &'static str) -> Self {
                Gate { topic, entered: Semaphore::const_new(0), released: Semaphore::const_new(0) }
            }

            fn hold(&'static self, topics: &[&str]) -> BoxFuture<'static, Result<(), BoxError>> {
                let holds = topics.contains(&self.topic);
                Box::pin(async move {
                    if holds {
                        self.entered.add_permits(1);
                        if let Ok(permit) = self.released.acquire().await {
                            permit.forget();
                        }
                    }
                    Ok(())
                })
            }

            /// Waits until a consumer has entered the gate, failing naming `listening` if it
            /// returned first.
            async fn entered_before(&self, listening: &mut tokio::task::JoinHandle<Result<Inbound, BoxError>>) {
                let entered = tokio::time::timeout(PATIENCE, async {
                    tokio::select! {
                        biased;
                        entered = self.entered.acquire() => entered.expect("the gate is never closed").forget(),
                        listened = &mut *listening => {
                            panic!("`listen` returned before its own consumer was assigned: {:?}", listened.map(|outcome| outcome.map(drop)))
                        }
                    }
                })
                .await;
                assert!(entered.is_ok(), "no consumer reached its assignment within {PATIENCE:?}");
            }
        }

        static RELEASED_GATE: Gate = Gate::new(RELEASED);
        static HELD_GATE: Gate = Gate::new(HELD);

        fn released_gate(topics: &[&str]) -> BoxFuture<'static, Result<(), BoxError>> {
            RELEASED_GATE.hold(topics)
        }

        fn held_gate(topics: &[&str]) -> BoxFuture<'static, Result<(), BoxError>> {
            HELD_GATE.hold(topics)
        }

        fn refusing(_topics: &[&str]) -> BoxFuture<'static, Result<(), BoxError>> {
            Box::pin(std::future::ready(Err(REFUSAL.into())))
        }

        fn server(relay: &Relay, clock: &Clock, before_assign: fn(&[&str]) -> BoxFuture<'static, Result<(), BoxError>>) -> Arc<Kafka> {
            let mut link = Kafka::brokers(relay.addr().to_string()).connect_within(WITHIN);
            link.group = Some("ulo-own-consumers".to_owned());
            link.timer = Some(Arc::new(clock.clone()));
            link.before_assign = before_assign;
            Arc::new(link)
        }

        fn listening(link: &Arc<Kafka>, topic: &'static str) -> tokio::task::JoinHandle<Result<Inbound, BoxError>> {
            let link = Arc::clone(link);
            tokio::spawn(async move { link.listen(&[Subscription::new(topic, Instances::Every)]).await })
        }

        /// Produces each of `events` to `topic` as an event, its number the payload, and waits
        /// for the broker to acknowledge each.
        async fn produce(relay: &Relay, topic: &str, events: std::ops::Range<u32>) {
            let mut config = ClientConfig::new();
            config.set("bootstrap.servers", relay.addr().to_string());
            let producer: FutureProducer = config.create().expect("a producer");
            for event in events {
                let payload = event.to_be_bytes();
                let record = FutureRecord::<str, [u8]>::to(topic).payload(&payload[..]);
                producer.send(record, Timeout::After(PATIENCE)).await.map_err(|(error, _)| error).expect("the broker took the event");
            }
            drop_detached(producer);
        }

        /// The numbers of the first `count` events `inbound` delivers, or of those it delivered
        /// within [`PATIENCE`].
        async fn events(inbound: &mut Inbound, count: usize) -> Vec<u32> {
            let mut seen = Vec::new();
            let _ = tokio::time::timeout(PATIENCE, async {
                while seen.len() < count {
                    match inbound.next().await {
                        Some(Delivery { frame: Frame::Evt { data, .. }, .. }) => {
                            seen.push(u32::from_be_bytes(data.as_bytes().try_into().expect("an event's payload is its number")));
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
            })
            .await;
            seen
        }

        /// Waits, in real time, until `done` holds, failing naming `what` after [`PATIENCE`].
        async fn until(what: &str, done: impl Fn() -> bool) {
            let deadline = Instant::now() + PATIENCE;
            while !done() {
                assert!(Instant::now() < deadline, "{what} did not happen within {PATIENCE:?}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        /// `listen` returns only once the consumer reading an `every_instance` event's topic is
        /// assigned. Held before its `assign`, `listen` has not returned while events are
        /// produced, and once released it returns and every event reaches it: those produced
        /// while the assignment was held, after the partition's end was read, and the twenty
        /// produced after `listen`. Planted break: the partitions assigned at librdkafka's logical
        /// end rather than at the end read before `assign`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn bind_returns_once_its_own_consumer_is_assigned() {
            let (relay, _container) = kraft().await;
            let link = server(&relay, &Clock::default(), released_gate);
            let mut listening = listening(&link, RELEASED);
            RELEASED_GATE.entered_before(&mut listening).await;
            produce(&relay, RELEASED, 0..WHILE_HELD).await;
            assert!(!listening.is_finished(), "`listen` returned while its own consumer's assignment was held");

            RELEASED_GATE.released.add_permits(1);
            let listened = tokio::time::timeout(PATIENCE, listening).await.expect("`listen` returned once released").expect("the task completes");
            let mut inbound = listened.unwrap_or_else(|error| panic!("`listen` failed: {error}"));
            produce(&relay, RELEASED, WHILE_HELD..WHILE_HELD + AFTER_BIND).await;
            let seen = events(&mut inbound, (WHILE_HELD + AFTER_BIND) as usize).await;
            assert_eq!(
                seen,
                (0..WHILE_HELD + AFTER_BIND).collect::<Vec<_>>(),
                "the events read of {WHILE_HELD} produced while the assignment was held and {AFTER_BIND} produced after `bind`"
            );
            link.close().await.expect("the link closes");
        }

        /// An assignment still held when `connect_within` passes fails `listen` with
        /// `ConnectTimedOut` naming the link, the bound and the brokers. Planted break: `listen`
        /// not bounded.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn an_assignment_held_past_connect_within_fails_bind_naming_the_link() {
            let (relay, _container) = kraft().await;
            let clock = Clock::default();
            let link = server(&relay, &clock, held_gate);
            let mut listening = listening(&link, HELD);
            HELD_GATE.entered_before(&mut listening).await;
            assert_eq!(clock.0.live(WITHIN), 1, "the connect bound is not armed while `listen` waits on the assignment");

            clock.0.advance(WITHIN);
            let listened = tokio::time::timeout(PATIENCE, listening).await.expect("`listen` ended at the bound").expect("the task completes");
            let error = match listened {
                Ok(_) => panic!("`listen` returned with its own consumer's assignment held past the bound"),
                Err(error) => error,
            };
            let timed_out = error.downcast_ref::<ConnectTimedOut>().unwrap_or_else(|| panic!("`listen` failed otherwise: {error}"));
            assert_eq!(
                (timed_out.link(), timed_out.within(), timed_out.address()),
                ("Kafka", WITHIN, relay.addr().to_string().as_str()),
                "{error}"
            );
            assert!(lock(&link.state).server.is_none(), "a `listen` that failed left a server side");
        }

        /// The assignment of the consumers of the server's own failing fails `listen`, and no
        /// server side is left: `listen` waits on the assignment, so its outcome is the
        /// assignment's. The refusal decides the outcome rather than a timing, so a `listen` that
        /// leaves the assignment to a task fails this test however quickly or slowly it returns.
        /// Planted break: the assignment made on a task `listen` does not wait for.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_failed_assignment_fails_bind() {
            let (relay, _container) = kraft().await;
            let link = server(&relay, &Clock::default(), refusing);
            let error = match link.listen(&[Subscription::new(REFUSED, Instances::Every)]).await {
                Ok(_) => panic!("`listen` returned with its own consumers' assignment refused"),
                Err(error) => error,
            };
            assert_eq!(error.to_string(), REFUSAL, "`listen` failed otherwise");
            assert!(lock(&link.state).server.is_none(), "a `listen` that failed left a server side");
        }

        /// Advances the scripted clock past one refresh and waits for the watcher to have read
        /// the partition counts and armed its next wait.
        async fn refresh(clock: &Clock) {
            until("the partition watcher arming its wait", || clock.0.live(METADATA_REFRESH) == 1).await;
            clock.0.advance(METADATA_REFRESH);
            let now = clock.0.elapsed();
            until("the partition watcher reading the counts and arming its next wait", || clock.0.pending_at(METADATA_REFRESH) == Some(now)).await;
        }

        /// A topic read in full by a consumer of the server's own whose partition count changes
        /// after `listen` is logged at `warn` once, at the next refresh, naming the topic and both
        /// counts; a refresh finding no change logs nothing. Planted break: the watcher not
        /// spawned.
        #[test]
        fn a_partition_count_change_after_bind_is_logged_at_warn() {
            let capture = Capture::default();
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a current-thread runtime");
            tracing::subscriber::with_default(capture.clone(), || {
                runtime.block_on(async {
                    let (relay, _container) = kraft().await;
                    let clock = Clock::default();
                    let link = server(&relay, &clock, no_hold);
                    let _inbound = link.listen(&[Subscription::new(WATCHED, Instances::Every)]).await.unwrap_or_else(|error| panic!("`listen` failed: {error}"));

                    refresh(&clock).await;
                    assert_eq!(capture.warned(), Vec::<String>::new(), "a refresh finding no change logged");

                    let mut config = ClientConfig::new();
                    config.set("bootstrap.servers", relay.addr().to_string());
                    let admin: Detached<AdminClient<DefaultClientContext>> = Detached::new(config.create().expect("an admin client"));
                    for created in admin.create_partitions(&[NewPartitions::new(WATCHED, 3)], &AdminOptions::new()).await.expect("the partitions are created") {
                        created.unwrap_or_else(|(topic, code)| panic!("`{topic}` refused new partitions: {code}"));
                    }
                    let reader = Arc::clone(&lock(&link.state).server.as_ref().expect("a server side").0.every.clone().expect("an every-instance consumer"));
                    let mut counted = 0;
                    let deadline = Instant::now() + PATIENCE;
                    while counted != 3 {
                        assert!(Instant::now() < deadline, "the broker's metadata showed {counted} partitions of `{WATCHED}` after {PATIENCE:?}");
                        let reading = Arc::clone(&reader);
                        counted = blocking(move || partition_ids(&reading, WATCHED).map(|ids| ids.len())).await.expect("the read ran").expect("the metadata reads");
                    }
                    drop(reader);

                    refresh(&clock).await;
                    let warned = capture.warned();
                    let [line] = warned.as_slice() else { panic!("one `warn` for one change: {warned:?}") };
                    assert!(line.contains(&format!("topic={WATCHED}")) && line.contains("before=1") && line.contains("after=3"), "{line}");

                    refresh(&clock).await;
                    assert_eq!(capture.warned().len(), 1, "a refresh finding the changed count again logged again: {:?}", capture.warned());
                    link.close().await.expect("the link closes");
                })
            });
        }

        /// Every event on the thread it is the default subscriber of, as its level, its message
        /// and `name=value` for each other field.
        #[derive(Clone, Default)]
        struct Capture {
            events: Arc<StdMutex<Vec<(Level, String)>>>,
        }

        impl Capture {
            fn warned(&self) -> Vec<String> {
                let events = lock(&self.events);
                events.iter().filter(|(level, line)| *level == Level::WARN && line.contains("reads every partition of")).map(|(_, line)| line.clone()).collect()
            }
        }

        impl tracing::Subscriber for Capture {
            fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
                true
            }

            fn new_span(&self, _span: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }

            fn record(&self, _span: &Id, _values: &SpanRecord<'_>) {}

            fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

            fn event(&self, event: &Event<'_>) {
                let mut line = Line::default();
                event.record(&mut line);
                lock(&self.events).push((*event.metadata().level(), line.0));
            }

            fn enter(&self, _span: &Id) {}

            fn exit(&self, _span: &Id) {}
        }

        #[derive(Default)]
        struct Line(String);

        impl Visit for Line {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0.insert_str(0, &format!("{value:?}"));
                } else {
                    self.0.push_str(&format!(" {}={value:?}", field.name()));
                }
            }

            fn record_str(&mut self, field: &Field, value: &str) {
                self.0.push_str(&format!(" {}={value}", field.name()));
            }
        }
    }
}
