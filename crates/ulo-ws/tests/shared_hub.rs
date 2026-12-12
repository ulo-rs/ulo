//! Two servers of one app share `WsModule`'s broadcast delivery: one server's table closing leaves
//! delivery running for the other's connections, and the last table's close ends it, dropping the
//! adapter's subscription. A table holds delivery once however often it starts, and a subscription
//! that goes live after the last close is dropped.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, stream};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use ulo::app::Bound as Serving;
use ulo::{App, BoxError, BoxFuture, Module, ModuleDef, ModuleIdentity, Signal, Timer, controller, handlers};
use ulo_ws::{BroadcastAdapter, InMemory, NodeId, Rooms, Target, WsModule};

use support::pipe::{self, Client, Gate, TableServer};
use support::within;

#[controller]
struct Room;

#[handlers]
#[ulo_ws::gateway(path = "/room", port = own)]
impl Room {
    #[ulo_ws::message("noop")]
    fn noop(&self) {}
}

/// The in-memory adapter, raising `dropped` when a subscription it handed out is dropped.
struct Watched {
    inner: InMemory,
    dropped: Arc<Notify>,
}

/// Raises its notify when dropped.
struct OnDrop(Arc<Notify>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

impl BroadcastAdapter for Watched {
    fn publish(&self, target: Target, frame: Bytes) -> BoxFuture<'static, Result<(), BoxError>> {
        self.inner.publish(target, frame)
    }

    fn subscribe(&self, node: NodeId, timer: Arc<dyn Timer>) -> BoxFuture<'static, Result<futures_core::stream::BoxStream<'static, (Target, Bytes)>, BoxError>> {
        let subscribed = self.inner.subscribe(node, timer);
        let dropped = Arc::clone(&self.dropped);
        Box::pin(async move {
            let carried = subscribed.await?;
            let guard = OnDrop(dropped);
            let watched = carried.chain(stream::poll_fn(move |_| {
                let _ = &guard;
                std::task::Poll::Pending
            }));
            Ok(watched.boxed())
        })
    }
}

struct Root(Arc<Notify>);

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(WsModule::for_root().broadcast(Watched { inner: InMemory::new(), dropped: Arc::clone(&self.0) }));
        m.controller::<Room>();
    }
}

async fn said(client: &mut Client) -> Value {
    match within("the broadcast", client.next()).await {
        Some(Ok(Message::Text(text))) => serde_json::from_str(text.as_str()).expect("a JSON frame"),
        other => panic!("expected a text message, got {other:?}"),
    }
}

#[tokio::test]
async fn one_server_closing_leaves_broadcast_delivery_to_the_other_and_the_last_ends_it() {
    let dropped = Arc::new(Notify::new());
    let (first, second) = (TableServer::default(), TableServer::default());
    let app: App<Serving> = App::builder(Root(Arc::clone(&dropped)))
        .runtime(ulo_runtime_tokio::Tokio::current())
        .drain_timeout(Duration::from_secs(2))
        .wire()
        .unwrap_or_else(|error| panic!("the app did not wire: {error}"))
        .connect()
        .await
        .unwrap_or_else(|error| panic!("the app did not connect: {error}"))
        .bind(first.clone())
        .bind(second.clone())
        .listen()
        .await
        .unwrap_or_else(|error| panic!("the app did not listen: {error}"));
    let handle = app.handle();
    let rooms = handle.get::<Rooms>().await.expect("`WsModule` binds `Rooms`");
    let serving = tokio::spawn(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    });
    let mut client = pipe::connect(&second.table(), "/room", 64 * 1024, Gate::open()).await;
    // Answered once the connection is admitted, and with it a member of the broadcast's audience.
    client.send(Message::text(json!({ "event": "noop", "id": 0 }).to_string())).await.expect("the message was sent");
    assert_eq!(said(&mut client).await, json!({ "id": 0, "complete": true }));

    rooms.to_all().emit("said", &1).await.expect("the in-memory adapter publishes");
    assert_eq!(said(&mut client).await, json!({ "event": "said", "data": 1 }));

    within("the first server's close", first.table().close()).await;
    rooms.to_all().emit("said", &2).await.expect("the in-memory adapter publishes");
    assert_eq!(said(&mut client).await, json!({ "event": "said", "data": 2 }), "delivery stopped with the first server's close");

    within("the second server's close", second.table().close()).await;
    within("the subscription dropping with the last close", dropped.notified()).await;

    within("the app's close", async {
        let _ = handle.close(Signal::new("test")).await;
        let _ = serving.await;
    })
    .await;
}

/// The in-memory adapter whose second and later subscriptions wait for `open`, raising `entered`
/// as they start to wait and `dropped` when a subscription it handed out is dropped.
#[derive(Clone)]
struct Held {
    inner: Arc<InMemory>,
    subscribed: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    open: Arc<Notify>,
    dropped: Arc<Notify>,
}

impl Held {
    fn new() -> Held {
        Held {
            inner: Arc::new(InMemory::new()),
            subscribed: Arc::default(),
            entered: Arc::default(),
            open: Arc::default(),
            dropped: Arc::default(),
        }
    }
}

impl BroadcastAdapter for Held {
    fn publish(&self, target: Target, frame: Bytes) -> BoxFuture<'static, Result<(), BoxError>> {
        self.inner.publish(target, frame)
    }

    fn subscribe(&self, node: NodeId, timer: Arc<dyn Timer>) -> BoxFuture<'static, Result<futures_core::stream::BoxStream<'static, (Target, Bytes)>, BoxError>> {
        let held = self.subscribed.fetch_add(1, Ordering::SeqCst) > 0;
        let subscribed = self.inner.subscribe(node, timer);
        let (entered, open, dropped) = (Arc::clone(&self.entered), Arc::clone(&self.open), Arc::clone(&self.dropped));
        Box::pin(async move {
            if held {
                entered.notify_one();
                open.notified().await;
            }
            let carried = subscribed.await?;
            let guard = OnDrop(dropped);
            let watched = carried.chain(stream::poll_fn(move |_| {
                let _ = &guard;
                std::task::Poll::Pending
            }));
            Ok(watched.boxed())
        })
    }
}

struct HeldRoot(Held);

impl Module for HeldRoot {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(WsModule::for_root().broadcast(self.0.clone()));
        m.controller::<Room>();
    }
}

async fn listening(adapter: &Held, server: &TableServer) -> (ulo::AppHandle, tokio::task::JoinHandle<()>) {
    let app: App<Serving> = App::builder(HeldRoot(adapter.clone()))
        .runtime(ulo_runtime_tokio::Tokio::current())
        .drain_timeout(Duration::from_secs(2))
        .wire()
        .unwrap_or_else(|error| panic!("the app did not wire: {error}"))
        .connect()
        .await
        .unwrap_or_else(|error| panic!("the app did not connect: {error}"))
        .bind(server.clone())
        .listen()
        .await
        .unwrap_or_else(|error| panic!("the app did not listen: {error}"));
    let handle = app.handle();
    let serving = tokio::spawn(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    });
    (handle, serving)
}

/// A table started twice holds delivery once, so its one close ends it.
#[tokio::test]
async fn a_second_start_takes_no_second_hold() {
    let adapter = Held::new();
    let server = TableServer::default();
    let (handle, serving) = listening(&adapter, &server).await;

    within("the second start", server.table().start()).await.expect("the subscription is live");
    within("the table's close", server.table().close()).await;
    within("the subscription dropping with the close", adapter.dropped.notified()).await;

    within("the app's close", async {
        let _ = handle.close(Signal::new("test")).await;
        let _ = serving.await;
    })
    .await;
}

/// A start whose subscription goes live after every table has closed drops it, rather than
/// leaving delivery running with no table to hold it.
#[tokio::test]
async fn a_subscription_live_after_the_last_close_is_dropped() {
    let adapter = Held::new();
    let server = TableServer::default();
    let (handle, serving) = listening(&adapter, &server).await;
    within("the table's close", server.table().close()).await;
    within("the first subscription dropping", adapter.dropped.notified()).await;

    let table = server.table();
    let restart = tokio::spawn(async move { table.start().await });
    within("the restart subscribing", adapter.entered.notified()).await;
    within("the table's second close", server.table().close()).await;
    adapter.open.notify_one();
    within("the restart", restart).await.expect("the restart's task").expect("the subscription is live");
    within("the late subscription dropping", adapter.dropped.notified()).await;

    within("the app's close", async {
        let _ = handle.close(Signal::new("test")).await;
        let _ = serving.await;
    })
    .await;
}
