//! A message without an `id` to a handler answering with a stream: a stream is told apart only by
//! its message's `id`, so the message is refused `bad_request`, written without an `id`. A handler
//! whose return type is a stream, bare or behind a `Result`, declares it, and the refusal comes
//! before the handler runs; a handler building its stream as a `Reply` declares none, and its
//! stream is dropped unwritten.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, Stream, StreamExt, stream};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use ulo::app::Bound as Serving;
use ulo::{App, Dep, Module, ModuleDef, ModuleIdentity, Signal, controller, handlers};
use ulo_transport::CallError;
use ulo_ws::{Payload, Reply, WsCx};

use support::pipe::{self, Client, Gate, TableServer};
use support::within;

/// How many times each handler ran.
#[derive(Clone, Default)]
struct Runs {
    counted: Arc<AtomicUsize>,
    fallible: Arc<AtomicUsize>,
    built: Arc<AtomicUsize>,
}

#[controller]
struct Streams {
    runs: Dep<Runs>,
}

#[handlers]
#[ulo_ws::gateway(path = "/streams", port = own)]
impl Streams {
    /// `1` to `n`, its return type a stream.
    #[ulo_ws::message("count")]
    fn count(&self, n: Payload<u32>) -> impl Stream<Item = Result<u32, CallError>> + use<> {
        self.runs.counted.fetch_add(1, Ordering::SeqCst);
        stream::iter((1..=n.0).map(Ok))
    }

    /// `1` to `n` behind a `Result`, which declares the stream as the bare one does.
    #[ulo_ws::message("fallible")]
    fn fallible(&self, n: Payload<u32>) -> Result<impl Stream<Item = Result<u32, CallError>> + use<>, CallError> {
        self.runs.fallible.fetch_add(1, Ordering::SeqCst);
        Ok(stream::iter((1..=n.0).map(Ok)))
    }

    /// `1` and `2`, as a `Reply` its return type does not show to be a stream.
    #[ulo_ws::message("built")]
    fn built(&self, cx: WsCx) -> Reply {
        self.runs.built.fetch_add(1, Ordering::SeqCst);
        cx.reply_stream(stream::iter([Ok::<_, CallError>(1), Ok(2)]))
    }
}

struct Root(Runs);

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.value(self.0.clone());
        m.controller::<Streams>();
    }
}

async fn start(runs: &Runs) -> (TableServer, ulo::AppHandle, tokio::task::JoinHandle<()>) {
    let server = TableServer::default();
    let app: App<Serving> = App::builder(Root(runs.clone()))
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
    (server, handle, serving)
}

async fn send(client: &mut Client, message: Value) {
    client.send(Message::text(message.to_string())).await.unwrap_or_else(|error| panic!("sending {message} failed: {error}"));
}

async fn next_json(client: &mut Client) -> Value {
    match within("the next message", client.next()).await {
        Some(Ok(Message::Text(text))) => serde_json::from_str(text.as_str()).expect("a JSON frame"),
        other => panic!("expected a text message, got {other:?}"),
    }
}

fn refused(event: &str) -> Value {
    json!({
        "kind": "bad_request",
        "message": format!("`{event}` answers with a stream, and a streamed answer needs a message `id`"),
    })
}

/// The refusal's `error`, the frame carrying no `id`.
fn refusal(frame: &Value) -> Value {
    assert_eq!(frame.get("id"), None, "the refusal carries an `id`: {frame}");
    let error = &frame["error"];
    json!({ "kind": error["kind"], "message": error["message"] })
}

#[tokio::test]
async fn a_message_without_an_id_to_a_handler_returning_a_stream_is_refused_before_it_runs() {
    let runs = Runs::default();
    let (server, handle, serving) = start(&runs).await;
    let mut client = pipe::connect(&server.table(), "/streams", 64 * 1024, Gate::open()).await;

    send(&mut client, json!({ "event": "count", "data": 2 })).await;
    assert_eq!(refusal(&next_json(&mut client).await), refused("count"));
    send(&mut client, json!({ "event": "fallible", "data": 2 })).await;
    assert_eq!(refusal(&next_json(&mut client).await), refused("fallible"));

    send(&mut client, json!({ "event": "count", "id": 1, "data": 2 })).await;
    assert_eq!(next_json(&mut client).await, json!({ "id": 1, "data": 1 }));
    assert_eq!(next_json(&mut client).await, json!({ "id": 1, "data": 2 }));
    assert_eq!(next_json(&mut client).await, json!({ "id": 1, "complete": true }));
    assert_eq!(runs.counted.load(Ordering::SeqCst), 1, "the handler ran for the message without an `id`");
    assert_eq!(runs.fallible.load(Ordering::SeqCst), 0, "the handler returning a `Result` around a stream ran");

    let _ = client.close(None).await;
    within("the app's close", async {
        let _ = handle.close(Signal::new("test")).await;
        let _ = serving.await;
    })
    .await;
}

#[tokio::test]
async fn a_stream_its_handler_did_not_declare_is_dropped_unwritten_for_a_message_without_an_id() {
    let runs = Runs::default();
    let (server, handle, serving) = start(&runs).await;
    let mut client = pipe::connect(&server.table(), "/streams", 64 * 1024, Gate::open()).await;

    send(&mut client, json!({ "event": "built" })).await;
    assert_eq!(refusal(&next_json(&mut client).await), refused("built"));
    assert_eq!(runs.built.load(Ordering::SeqCst), 1, "the handler ran, its shape declaring no stream");

    send(&mut client, json!({ "event": "count", "id": 2, "data": 1 })).await;
    assert_eq!(next_json(&mut client).await, json!({ "id": 2, "data": 1 }), "an item of the refused stream was written");

    let _ = client.close(None).await;
    within("the app's close", async {
        let _ = handle.close(Signal::new("test")).await;
        let _ = serving.await;
    })
    .await;
}
