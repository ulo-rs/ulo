//! A handler answering a message without an `id` with a frame of the kind its gateway's codec does
//! not write: nothing is written, as for any answer to such a message, and the mismatch is logged
//! at `error` naming the event, as it is for a message with an `id`.
//!
//! One test in this binary: a `tracing` callsite first reached on a thread with no subscriber,
//! while another thread installs one, can keep the interest it computed without it.

mod support;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata};
use ulo::app::Bound as Serving;
use ulo::{App, Module, ModuleDef, ModuleIdentity, Signal, controller, handlers};
use ulo_ws::Frame;

use support::pipe::{self, Gate, TableServer};
use support::within;

#[controller]
struct Wrong;

#[handlers]
#[ulo_ws::gateway(path = "/wrong", port = own)]
impl Wrong {
    /// A binary frame, on a gateway whose JSON codec writes text frames.
    #[ulo_ws::message("binary")]
    fn binary(&self) -> Frame {
        Frame::binary(vec![1, 2, 3])
    }

    #[ulo_ws::message("echo")]
    fn echo(&self, text: ulo_ws::Payload<String>) -> String {
        text.0
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Wrong>();
    }
}

/// The `event` field of every `error` event whose message names the codec.
#[derive(Clone, Default)]
struct Mismatches {
    events: Arc<Mutex<Vec<String>>>,
    logged: Arc<Notify>,
}

#[derive(Default)]
struct Line {
    message: String,
    event: String,
}

impl Visit for Line {
    /// `message` arrives as `fmt::Arguments` and `event`, written `%name`, as its `Display`, both
    /// through `Debug`.
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            "event" => self.event = format!("{value:?}"),
            _ => {}
        }
    }
}

impl tracing::Subscriber for Mismatches {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        !metadata.is_event() || *metadata.level() == Level::ERROR
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut line = Line::default();
        event.record(&mut line);
        if line.message.contains("does not match its gateway's codec") {
            self.events.lock().unwrap_or_else(PoisonError::into_inner).push(line.event);
            self.logged.notify_one();
        }
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[tokio::test(flavor = "current_thread")]
async fn a_wrong_kind_frame_answering_a_message_without_an_id_is_logged_and_not_written() {
    let mismatches = Mismatches::default();
    let _logged = tracing::subscriber::set_default(mismatches.clone());
    let server = TableServer::default();
    let app: App<Serving> = App::builder(Root)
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
    let mut client = pipe::connect(&server.table(), "/wrong", 64 * 1024, Gate::open()).await;

    client.send(Message::text(json!({ "event": "binary" }).to_string())).await.expect("the message was sent");
    within("the mismatch's log line", mismatches.logged.notified()).await;
    assert_eq!(*mismatches.events.lock().unwrap_or_else(PoisonError::into_inner), ["binary"]);

    client.send(Message::text(json!({ "event": "echo", "id": 1, "data": "next" }).to_string())).await.expect("the message was sent");
    let next = within("the next message", client.next()).await;
    assert!(
        matches!(&next, Some(Ok(Message::Text(text))) if text.as_str() == r#"{"id":1,"data":"next"}"#),
        "the frame answering the message without an `id` was written: {next:?}"
    );

    let _ = client.close(None).await;
    within("the app's close", async {
        let _ = handle.close(Signal::new("test")).await;
        let _ = serving.await;
    })
    .await;
}
