//! Rooms: addressing a gateway's connections from any code that holds `Dep<Rooms>`, and the
//! process-local membership that delivers each broadcast.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use futures_util::StreamExt;
use serde::Serialize;
use ulo::{BoxError, Runtime, TaskHandle, Timer, TypeName};
use ulo_transport::{Classify, ErrorKind};

use crate::broadcast::{Audience, BroadcastAdapter, NodeId, Target};
use crate::connection::{ConnId, Outbound, Sent};
use crate::envelope;
use crate::gateway::{GatewayConfig, GatewayRuntime};

/// One application's connections in this process: who is connected on which gateway, the rooms
/// each has joined, and the delivery of every broadcast the adapter carries to the members here.
/// `WsModule` builds one per application and hands it to the hand-off, to the standalone server
/// through its metadata, and to `Rooms`.
pub(crate) struct Hub {
    pub(crate) node: NodeId,
    seq: AtomicU64,
    pub(crate) adapter: Arc<dyn BroadcastAdapter>,
    members: Mutex<HashMap<ConnId, Member>>,
    /// Each prepared gateway's path under its controller's type, for `Rooms::gateway::<G>()`: one
    /// path per registration, two modules registering one gateway type serving it at two paths.
    paths: Mutex<HashMap<TypeName, Vec<Arc<str>>>>,
    delivery: Mutex<Delivery>,
}

/// The delivery task and the gateway tables it runs for. One lock holds both, so a table's
/// [`hold`](Hub::hold) and another's last [`release`](Hub::release) cannot interleave to leave a
/// held hub with no task.
#[derive(Default)]
struct Delivery {
    /// Reaches the hub through a `Weak` and is aborted at the last release or when the hub drops:
    /// the hub owns it, and the task does not own the hub.
    task: Option<TaskHandle>,
    /// The tables that started and have not closed: every server's, a standalone server's and the
    /// hand-off's on the HTTP server's port, share one hub.
    holders: usize,
}

struct Member {
    gateway: Arc<GatewayRuntime>,
    rooms: HashSet<String>,
    outbound: Arc<Outbound>,
}

impl Hub {
    pub(crate) fn new(adapter: Arc<dyn BroadcastAdapter>) -> Self {
        Hub {
            node: NodeId::current(),
            seq: AtomicU64::new(0),
            adapter,
            members: Mutex::new(HashMap::new()),
            paths: Mutex::new(HashMap::new()),
            delivery: Mutex::new(Delivery::default()),
        }
    }

    /// The adapter's own refusal, which a server's `prepare` reports beside its own failures.
    pub(crate) fn prepare(&self) -> Result<(), BoxError> {
        self.adapter.prepare()
    }

    pub(crate) fn next_id(&self) -> ConnId {
        ConnId { node: self.node, seq: self.seq.fetch_add(1, Ordering::Relaxed) }
    }

    pub(crate) fn record_gateways(&self, gateways: &[Arc<GatewayRuntime>]) {
        let mut paths = self.paths.lock().unwrap_or_else(PoisonError::into_inner);
        for gateway in gateways {
            let recorded = paths.entry(gateway.controller).or_default();
            if !recorded.contains(&gateway.path) {
                recorded.push(Arc::clone(&gateway.path));
            }
        }
    }

    fn paths_of(&self, controller: TypeName) -> Vec<Arc<str>> {
        self.paths.lock().unwrap_or_else(PoisonError::into_inner).get(&controller).cloned().unwrap_or_default()
    }

    pub(crate) fn register(&self, id: ConnId, gateway: Arc<GatewayRuntime>, outbound: Arc<Outbound>) {
        let member = Member { gateway, rooms: HashSet::new(), outbound };
        self.members.lock().unwrap_or_else(PoisonError::into_inner).insert(id, member);
    }

    pub(crate) fn unregister(&self, id: ConnId) {
        self.members.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
    }

    pub(crate) fn join(&self, id: ConnId, room: String) {
        if let Some(member) = self.members.lock().unwrap_or_else(PoisonError::into_inner).get_mut(&id) {
            member.rooms.insert(room);
        }
    }

    pub(crate) fn leave(&self, id: ConnId, room: &str) {
        if let Some(member) = self.members.lock().unwrap_or_else(PoisonError::into_inner).get_mut(&id) {
            member.rooms.remove(room);
        }
    }

    pub(crate) fn rooms(&self, id: ConnId) -> Vec<String> {
        let members = self.members.lock().unwrap_or_else(PoisonError::into_inner);
        members.get(&id).map(|member| member.rooms.iter().cloned().collect()).unwrap_or_default()
    }

    fn delivery(&self) -> std::sync::MutexGuard<'_, Delivery> {
        self.delivery.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one gateway table among those delivery runs for, before its [`start`](Self::start):
    /// a table that holds the hub keeps delivery running through another table's close.
    pub(crate) fn hold(&self) {
        self.delivery().holders += 1;
    }

    /// Takes back one [`hold`](Self::hold); the last stops delivery and drops the adapter's
    /// subscription. A table releases as it closes, or as it drops unclosed.
    pub(crate) fn release(&self) {
        let task = {
            let mut delivery = self.delivery();
            delivery.holders = delivery.holders.saturating_sub(1);
            if delivery.holders == 0 { delivery.task.take() } else { None }
        };
        if let Some(task) = task {
            task.abort();
        }
    }

    /// Starts delivering what the adapter carries to this process's members, once, as a task on
    /// `runtime`, the app's, whose clock times the adapter's wait, and returns once the adapter's
    /// subscription is live; the task lives until the last [`release`](Self::release) or the
    /// hub's drop, the application's last holder of it gone. An adapter that cannot subscribe
    /// fails this, and the server's `bind` with it. Called from a server's `bind` or the
    /// hand-off's `bound`, after the table's [`hold`](Self::hold).
    pub(crate) async fn start(self: &Arc<Self>, runtime: &Arc<dyn Runtime>) -> Result<(), BoxError> {
        if self.delivery().task.is_some() {
            return Ok(());
        }
        let timer: Arc<dyn Timer> = runtime.clone();
        let mut carried = self.adapter.subscribe(self.node, timer).await?;
        let mut delivery = self.delivery();
        // Another server's bind subscribed while this one waited; its task stays and this
        // subscription drops. Every table having closed while it waited, nothing holds the hub and
        // the subscription drops too.
        if delivery.task.is_some() || delivery.holders == 0 {
            return Ok(());
        }
        let hub: Weak<Hub> = Arc::downgrade(self);
        let task = runtime.spawn(Box::pin(async move {
            while let Some((target, frame)) = carried.next().await {
                let Some(hub) = hub.upgrade() else { return };
                hub.deliver(&target, &frame);
            }
        }));
        delivery.task = Some(task);
        Ok(())
    }

    /// One carried broadcast, re-encoded for each addressed member's gateway and queued on its
    /// connection under that connection's overflow policy.
    fn deliver(&self, target: &Target, frame: &[u8]) {
        let carried = match envelope::read_broadcast(frame) {
            Ok(carried) => carried,
            Err(error) => {
                tracing::warn!(%error, "a carried WebSocket broadcast did not decode; it is dropped");
                return;
            }
        };
        let members = self.members.lock().unwrap_or_else(PoisonError::into_inner);
        for (id, member) in members.iter() {
            if !addressed(target, *id, member) {
                continue;
            }
            let gateway = &member.gateway;
            match envelope::event(gateway.settings().codec, &gateway.event_field, &carried) {
                Ok(message) => {
                    let _ = member.outbound.push(message, Sent::Droppable);
                }
                Err(error) => tracing::warn!(%error, gateway = %gateway.path, "a WebSocket broadcast could not be encoded"),
            }
        }
    }
}

/// A hub dropped with delivery running, the app's singletons and graph gone, ends its delivery
/// task, and with it the adapter's subscription.
impl Drop for Hub {
    fn drop(&mut self) {
        if let Some(task) = self.delivery.get_mut().unwrap_or_else(PoisonError::into_inner).task.take() {
            task.abort();
        }
    }
}

fn addressed(target: &Target, id: ConnId, member: &Member) -> bool {
    if target.except.contains(&id) {
        return false;
    }
    if let Some(gateway) = &target.gateway {
        let named = *gateway == *member.gateway.path || member.gateway.namespace.as_deref() == Some(gateway.as_str());
        if !named {
            return false;
        }
    }
    match &target.audience {
        Audience::All => true,
        Audience::Room(room) => member.rooms.contains(room),
        Audience::Client(client) => *client == id,
    }
}

/// Every gateway's connections, addressed from any code that holds `Dep<Rooms>`: one binding from
/// [`WsModule`](crate::WsModule), in every module.
///
/// The methods on `Rooms` itself address every gateway; [`gateway`](Self::gateway) and
/// [`namespace`](Self::namespace) narrow to one. Each answers a [`Broadcast`], sent by
/// [`Broadcast::emit`] through the broadcast adapter, so it reaches the addressed connections in
/// every process sharing the adapter. A connection joins a room through
/// [`Connection::join`](crate::Connection::join).
///
/// A connection is addressed from before its connect guards run until its `on_disconnect` has
/// returned. What a broadcast queues for it during the connection phase is written once it is
/// admitted, ahead of any answer, and is discarded when it is refused.
///
/// ```
/// use serde::Serialize;
/// use ulo_ws::{BroadcastError, ConnId, Rooms};
///
/// #[derive(Serialize)]
/// struct Said<'a> {
///     text: &'a str,
/// }
///
/// async fn relay(rooms: &Rooms, me: ConnId, text: &str) -> Result<(), BroadcastError> {
///     rooms.to_room("lobby").except([me]).emit("said", &Said { text }).await?;
///     rooms.to_client(me).emit("sent", &()).await
/// }
/// ```
#[derive(Clone)]
pub struct Rooms {
    pub(crate) adapter: Arc<dyn BroadcastAdapter>,
    pub(crate) hub: Arc<Hub>,
}

impl Rooms {
    /// The connections of gateway `G`, at its path with its controller's prefix once a server
    /// has prepared it, at `G::settings().path` before that. Every registration of `G` is
    /// addressed: two modules registering one gateway type serve it at two paths, and a broadcast
    /// reaches the connections of both.
    pub fn gateway<G: GatewayConfig>(&self) -> RoomsIn {
        let paths = self.hub.paths_of(TypeName::of::<G>());
        let gateways = if paths.is_empty() {
            vec![G::settings().path.into_owned()]
        } else {
            paths.iter().map(|path| path.to_string()).collect()
        };
        RoomsIn { adapter: Arc::clone(&self.adapter), gateways }
    }

    /// The connections of the gateways whose `namespace`, or whose path, is `namespace`.
    pub fn namespace(&self, namespace: impl Into<String>) -> RoomsIn {
        RoomsIn { adapter: Arc::clone(&self.adapter), gateways: vec![namespace.into()] }
    }

    /// Every connection of every gateway.
    pub fn to_all(&self) -> Broadcast {
        broadcast(&self.adapter, &[], Audience::All)
    }

    /// The connections in `room`, on any gateway.
    pub fn to_room(&self, room: impl Into<String>) -> Broadcast {
        broadcast(&self.adapter, &[], Audience::Room(room.into()))
    }

    /// The connection `id`, on whichever process holds it. A connection that has ended receives
    /// nothing, and [`Broadcast::emit`] still answers `Ok`: whether anyone was reached is not
    /// reported.
    pub fn to_client(&self, id: ConnId) -> Broadcast {
        broadcast(&self.adapter, &[], Audience::Client(id))
    }
}

/// One target per gateway in `gateways`, or one addressing every gateway when it is empty.
fn broadcast(adapter: &Arc<dyn BroadcastAdapter>, gateways: &[String], audience: Audience) -> Broadcast {
    let targets = if gateways.is_empty() {
        vec![Target::new(None, audience, Vec::new())]
    } else {
        gateways.iter().map(|gateway| Target::new(Some(gateway.clone()), audience.clone(), Vec::new())).collect()
    };
    Broadcast { adapter: Arc::clone(adapter), targets }
}

/// One gateway's or namespace's connections, from [`Rooms::gateway`] or [`Rooms::namespace`].
#[derive(Clone)]
pub struct RoomsIn {
    pub(crate) adapter: Arc<dyn BroadcastAdapter>,
    pub(crate) gateways: Vec<String>,
}

impl RoomsIn {
    /// Every connection of these gateways.
    pub fn to_all(&self) -> Broadcast {
        broadcast(&self.adapter, &self.gateways, Audience::All)
    }

    /// The connections of these gateways in `room`.
    pub fn to_room(&self, room: impl Into<String>) -> Broadcast {
        broadcast(&self.adapter, &self.gateways, Audience::Room(room.into()))
    }

    /// The connection `id`, when it is on one of these gateways. One on another gateway, or one
    /// that has ended, receives nothing, and [`Broadcast::emit`] still answers `Ok`.
    pub fn to_client(&self, id: ConnId) -> Broadcast {
        broadcast(&self.adapter, &self.gateways, Audience::Client(id))
    }
}

/// A broadcast being addressed: who receives it, less [`except`](Self::except), sent by
/// [`emit`](Self::emit).
#[must_use = "a broadcast is sent by `emit`"]
pub struct Broadcast {
    pub(crate) adapter: Arc<dyn BroadcastAdapter>,
    /// One per gateway addressed: a gateway type registered by two modules is two paths.
    pub(crate) targets: Vec<crate::broadcast::Target>,
}

impl Broadcast {
    /// Leaves `ids` out.
    pub fn except(mut self, ids: impl IntoIterator<Item = ConnId>) -> Self {
        let ids: Vec<ConnId> = ids.into_iter().collect();
        for target in &mut self.targets {
            target.except.extend(ids.iter().copied());
        }
        self
    }

    /// Sends `{"event": event, "data": data}` without an `id` to every addressed connection,
    /// encoded by each gateway's codec, under each gateway's event field, through the broadcast
    /// adapter. Returns once the adapter has published it, `Ok` for a broadcast that addresses no
    /// connection too; delivery is best effort, and a connection whose outbound queue is full meets
    /// its gateway's `overflow`: under [`Overflow::DropOldest`](crate::Overflow::DropOldest) the
    /// broadcast is lossy, dropped from a slow connection's queue to make room for a later frame,
    /// an answer or another push.
    ///
    /// The adapter carries it as JSON, so a MessagePack gateway receives the data as the
    /// MessagePack form of its JSON value: a byte string arrives as an array of numbers.
    ///
    /// # Errors
    ///
    /// [`BroadcastError`] when `data` does not serialize as JSON, or the adapter refuses to
    /// publish. A broadcast addressing two paths of one gateway type is published once per path,
    /// and stops at the first refusal.
    pub async fn emit<T: Serialize + ?Sized>(self, event: &str, data: &T) -> Result<(), BroadcastError> {
        let frame = envelope::broadcast(event, data).map_err(BroadcastError::new)?;
        for target in self.targets {
            self.adapter.publish(target, frame.clone()).await.map_err(BroadcastError::new)?;
        }
        Ok(())
    }
}

/// A broadcast or a send that could not go out: the adapter refused it, the payload did not
/// encode, or the connection has closed. Classified `Unavailable`, so `?` in a handler returning
/// `Result<_, CallError>` renders it as one.
#[derive(Debug)]
pub struct BroadcastError {
    pub(crate) source: BoxError,
}

const _: () = assert!(size_of::<BroadcastError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl BroadcastError {
    /// A broadcast error caused by `source`, for an adapter or a hand-written gateway.
    pub fn new(source: impl Into<BoxError>) -> Self {
        BroadcastError { source: source.into() }
    }
}

impl fmt::Display for BroadcastError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "broadcast failed: {}", self.source)
    }
}

impl Error for BroadcastError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&*self.source)
    }
}

impl Classify for BroadcastError {
    fn classify(&self) -> ErrorKind {
        ErrorKind::Unavailable
    }
}
