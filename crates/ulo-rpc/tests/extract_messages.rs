//! An RPC payload that does not decode names what did not fit and never the value the caller sent
//! (core DESIGN decision 74), on the JSON and CBOR codecs: the error frame's message, `Display`,
//! `Debug` and `{:#?}` of the `ExtractError`, `Debug` of the `CallError` holding it, and the `warn`
//! line an event's failure writes. The link is scripted, so a payload reaches the server as
//! written.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::stream;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata};
use ulo::{AnyErrorHandler, App, BoxError, ErrorHandler, Module, ModuleDef, ModuleIdentity, Runtime, Signal, controller, handlers};
use ulo_rpc::link::Inbound;
use ulo_rpc::{
    Ack, CallError, CallHeaders, Capabilities, Codec, Data, Delivery, DeliveryMode, ExtractError, Frame, Link, Outbound, Payload, Reply,
    ReplyPath, Rpc, RpcCx, Subscription,
};

const PATIENCE: Duration = Duration::from_secs(10);
const PLANTED: &str = "planted";

#[derive(Deserialize)]
#[allow(dead_code)]
enum Role {
    Admin,
    Member,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct Inner {
    age: u32,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct Profile {
    age: u32,
    role: Role,
    pair: (u32, u32),
    user: Inner,
}

/// What the error handler printed of each failure.
static PRINTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Witness;

impl ErrorHandler<Rpc> for Witness {
    async fn handle(&self, err: BoxError, _cx: &RpcCx) -> Result<Reply, BoxError> {
        if let Some(call) = err.downcast_ref::<CallError>() {
            let mut printed = PRINTED.lock().unwrap_or_else(PoisonError::into_inner);
            printed.extend([format!("{call:?}"), format!("{call:#?}")]);
            if let Some(extract) = call.source_as::<ExtractError>() {
                printed.extend([format!("{extract}"), format!("{extract:?}"), format!("{extract:#?}")]);
            }
        }
        Err(err)
    }
}

#[controller]
struct Profiles;

#[handlers]
impl Profiles {
    #[ulo_rpc::message("profile.set")]
    fn set(&self, _profile: Payload<Profile>) -> u32 {
        1
    }

    #[ulo_rpc::event("profile.seen")]
    fn seen(&self, _profile: Payload<Profile>) {}
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Profiles>();
        let witness: Arc<AnyErrorHandler<Rpc>> = Arc::new(Witness);
        m.enhancer::<AnyErrorHandler<Rpc>>().value(witness);
    }
}

/// A link of `codec` whose inbound stream the test feeds.
struct Scripted(Mutex<Option<Inbound>>, Codec);

impl Link for Scripted {
    const NAME: &'static str = "scripted";

    fn capabilities(&self) -> Capabilities {
        Capabilities::new(DeliveryMode::Addressed).codec(self.1)
    }

    async fn listen(&self, _patterns: &[Subscription]) -> Result<Inbound, BoxError> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take().ok_or_else(|| "the scripted link listened twice".into())
    }

    async fn connect(&self, _runtime: &Arc<dyn Runtime>) -> Result<Outbound, BoxError> {
        Err("the scripted link has no client side".into())
    }

    async fn drain(&self) {}

    async fn close(&self) -> Result<(), BoxError> {
        Ok(())
    }
}

/// Every field of every `warn` line, each line one string.
#[derive(Clone, Default)]
struct WarnLines(Arc<Mutex<Vec<String>>>);

impl WarnLines {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

struct Line(String);

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{}={value:?} ", field.name()));
    }
}

impl tracing::Subscriber for WarnLines {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_event() && *metadata.level() <= Level::WARN
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut line = Line(String::new());
        event.record(&mut line);
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(line.0);
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

struct Server {
    deliveries: mpsc::UnboundedSender<Delivery>,
    handle: ulo::AppHandle,
    serving: tokio::task::JoinHandle<()>,
}

async fn serve(codec: Codec) -> Server {
    let (deliveries, mut receiver) = mpsc::unbounded_channel::<Delivery>();
    let inbound: Inbound = Box::pin(stream::poll_fn(move |cx| receiver.poll_recv(cx)));
    let app = App::builder(Root)
        .runtime(ulo_runtime_tokio::Tokio::current())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects")
        .bind(ulo_rpc::Server::new(Scripted(Mutex::new(Some(inbound)), codec)))
        .listen()
        .await
        .expect("the server binds");
    let handle = app.handle();
    let serving = tokio::spawn(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    });
    Server { deliveries, handle, serving }
}

impl Server {
    /// The message of the error frame a request carrying `data` is answered with, having asserted
    /// that no rendering the error handler printed holds the planted text and each holds `source`,
    /// what the message says after the parameter and the category.
    async fn refused(&self, data: Vec<u8>) -> String {
        PRINTED.lock().unwrap_or_else(PoisonError::into_inner).clear();
        let (frames, mut written) = mpsc::unbounded_channel();
        let reply = ReplyPath::new(move |frame: Frame| {
            let sent = frames.send(frame).map_err(BoxError::from);
            Box::pin(async move { sent })
        });
        let frame = Frame::req(1, "profile.set", CallHeaders::new(), Data::new(data));
        self.deliveries.send(Delivery { frame, reply: Some(reply), ack: Ack::new(|_| {}) }).expect("the server reads its link");
        let answer = tokio::time::timeout(PATIENCE, written.recv()).await.expect("the answer in time");
        let Some(Frame::Err { error, .. }) = answer else { panic!("the call was answered {answer:?}") };
        let printed = std::mem::take(&mut *PRINTED.lock().unwrap_or_else(PoisonError::into_inner));
        assert_eq!(printed.len(), 5, "the error handler saw an `ExtractError` under a `CallError`: {printed:?}");
        let (_, source) = error.message.split_once(": ").expect("a message naming its parameter");
        for text in &printed {
            assert!(!text.contains(PLANTED), "a printed failure holds the planted value: {text}");
            assert!(text.contains(source), "a printed failure says what the frame says: {text} / {}", error.message);
        }
        assert!(!error.message.contains(PLANTED), "{}", error.message);
        error.message
    }

    async fn stop(self) {
        drop(self.deliveries);
        let _ = tokio::time::timeout(PATIENCE, self.handle.close(Signal::new("test"))).await.expect("close finished in time");
        let _ = tokio::time::timeout(PATIENCE, self.serving).await.expect("serve ended in time");
    }
}

fn profile(age: serde_json::Value, role: serde_json::Value, pair: serde_json::Value, user: serde_json::Value) -> serde_json::Value {
    json!({ "age": age, "role": role, "pair": pair, "user": user })
}

/// The cases both codecs share, as payload values and what the message says of each.
fn cases() -> Vec<(serde_json::Value, &'static str)> {
    vec![
        (profile(json!("hunter2-planted"), json!("Admin"), json!([1, 2]), json!({ "age": 1 })), "`age`: invalid type: string, expected u32"),
        (profile(json!(1), json!("Wizard-planted"), json!([1, 2]), json!({ "age": 1 })), "`role`: unknown variant, expected `Admin` or `Member`"),
        (
            profile(json!(1), json!("Admin"), json!([1, 2, "x-planted"]), json!({ "age": 1 })),
            "`pair`: invalid length 3, expected fewer elements in array",
        ),
        (json!({ "age": 1, "role": "Admin", "pair": [1, 2], "note": "x-planted" }), "missing field `user`"),
        (profile(json!(1), json!("Admin"), json!([1, 2]), json!({ "age": "x-planted" })), "`user.age`: invalid type: string, expected u32"),
    ]
}

/// One test, the error handler's record being shared. Planted breaks: the JSON payload decoded with
/// serde_json's message as the source's text; the CBOR decode's error text kept as the source's.
#[tokio::test(flavor = "current_thread")]
async fn a_payload_that_does_not_fit_names_the_path_and_never_the_value_in_the_frame_and_the_log() {
    let lines = WarnLines::default();
    let _logged = tracing::subscriber::set_default(lines.clone());
    let server = serve(Codec::Json).await;
    let event = Frame::evt("profile.seen", CallHeaders::new(), Data::new(br#"{"age": "hunter2-planted"}"#.to_vec()));
    server.deliveries.send(Delivery { frame: event, reply: None, ack: Ack::new(|_| {}) }).expect("the server reads its link");
    let line = tokio::time::timeout(PATIENCE, async {
        loop {
            if let Some(line) = lines.take().into_iter().find(|line| line.contains("profile.seen")) {
                return line;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the event's failure logged in time");
    assert!(!line.contains(PLANTED), "the warn line holds the planted value: {line}");
    assert!(line.contains("`age`: invalid type: string, expected u32"), "{line}");

    for (value, said) in cases() {
        let message = server.refused(serde_json::to_vec(&value).expect("JSON encodes")).await;
        assert_eq!(message, format!("`payload` does not fit the expected type: {said}"));
    }
    let message = server.refused(br#"{"age": hunter2-planted}"#.to_vec()).await;
    assert_eq!(message, "`payload` could not be decoded: expected value at line 1 column 9");
    server.stop().await;

    // CBOR's decode and parse are one step: `Malformed`, with the message built as JSON's is.
    let server = serve(Codec::Cbor).await;
    for (value, said) in cases() {
        let mut cbor = Vec::new();
        ciborium::into_writer(&value, &mut cbor).expect("CBOR encodes");
        assert_eq!(server.refused(cbor).await, format!("`payload` could not be decoded: {said}"));
    }
    // A text string announcing more bytes than follow: no `ParsedValue` either, so the message
    // names the category alone.
    let mut cut = vec![0x78, 0x40];
    cut.extend_from_slice(b"hunter2-planted");
    assert_eq!(server.refused(cut).await, "`payload` could not be decoded: it does not decode as the expected type");

    // A payload past the described bound is not parsed again: its message names the category and
    // the byte offset `ciborium` reports for the header it refused.
    let mut long = vec![0xa2, 0x63];
    long.extend_from_slice(b"pad");
    long.push(0x7a);
    long.extend_from_slice(&u32::try_from(ulo_transport::ParsedValue::DESCRIBED_UP_TO).expect("a pad that fits").to_be_bytes());
    long.extend(std::iter::repeat_n(b'x', ulo_transport::ParsedValue::DESCRIBED_UP_TO));
    long.extend_from_slice(&[0x63]);
    long.extend_from_slice(b"age");
    long.push(0x1c);
    let at = long.len() - 1;
    assert_eq!(server.refused(long).await, format!("`payload` could not be decoded: it does not decode as the expected type at byte {at}"));
    server.stop().await;
}
