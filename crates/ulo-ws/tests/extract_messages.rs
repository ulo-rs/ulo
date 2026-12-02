//! A WebSocket message's `data` that does not decode names what did not fit and never the value
//! the caller sent (core DESIGN decision 74), on the JSON and MessagePack codecs: the error
//! envelope's message, `Display`, `Debug` and `{:#?}` of the `ExtractError` and `Debug` of the
//! `CallError` holding it.

mod support;

use std::sync::{Mutex, PoisonError};

use futures_util::SinkExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use ulo::{BoxError, ErrorHandler, Module, ModuleDef, ModuleIdentity, controller, handlers};
use ulo_transport::{CallError, ExtractError};
use ulo_ws::{Payload, Reply, Ws, WsCx, WsModule};

use support::{Running, hang_up, next_json, next_message, send_json};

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

impl ErrorHandler<Ws> for Witness {
    async fn handle(&self, err: BoxError, _cx: &WsCx) -> Result<Reply, BoxError> {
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
struct Texts;

#[handlers]
#[ulo_ws::gateway(path = "/texts")]
#[error_handlers(value = Witness)]
impl Texts {
    #[ulo_ws::message("set")]
    fn set(&self, _profile: Payload<Profile>) -> u32 {
        1
    }
}

#[controller]
struct Packed;

#[handlers]
#[ulo_ws::gateway(path = "/packed", codec = msgpack)]
#[error_handlers(value = Witness)]
impl Packed {
    #[ulo_ws::message("set")]
    fn set(&self, _profile: Payload<Profile>) -> u32 {
        1
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(WsModule::for_root());
        m.controller::<Texts>();
        m.controller::<Packed>();
    }
}

fn profile(age: Value, role: Value, pair: Value, user: Value) -> Value {
    json!({ "age": age, "role": role, "pair": pair, "user": user })
}

/// The cases both codecs share, as `data` values and what the message says of each.
fn cases() -> Vec<(Value, &'static str)> {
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

/// The error envelope's message, having asserted that no rendering the error handler printed holds
/// the planted text and each holds what the message says of the source.
fn checked(answer: &Value) -> String {
    assert!(!answer.to_string().contains(PLANTED), "the answer holds the planted value: {answer}");
    let message = answer.pointer("/error/message").and_then(Value::as_str).unwrap_or_else(|| panic!("an error envelope: {answer}")).to_owned();
    let printed = std::mem::take(&mut *PRINTED.lock().unwrap_or_else(PoisonError::into_inner));
    assert_eq!(printed.len(), 5, "the error handler saw an `ExtractError` under a `CallError`: {printed:?}");
    let (_, source) = message.split_once(": ").expect("a message naming its parameter");
    for text in &printed {
        assert!(!text.contains(PLANTED), "a printed failure holds the planted value: {text}");
        assert!(text.contains(source), "a printed failure says what the envelope says: {text} / {message}");
    }
    message
}

/// One test, the error handler's record being shared. Planted breaks: the JSON `data` decoded with
/// serde_json's message as the source's text; the MessagePack decode's error text kept as the
/// source's.
#[tokio::test]
async fn a_message_s_data_that_does_not_fit_names_the_path_and_never_the_value() {
    let app = Running::start(Root, ulo_http_hyper::Server::new("127.0.0.1:0")).await;

    let mut socket = app.connect("/texts", &[]).await;
    for (n, (data, said)) in cases().into_iter().enumerate() {
        PRINTED.lock().unwrap_or_else(PoisonError::into_inner).clear();
        send_json(&mut socket, &json!({ "event": "set", "id": n, "data": data })).await;
        let answer = next_json(&mut socket).await;
        assert_eq!(checked(&answer), format!("`data` does not fit the expected type: {said}"));
        assert_eq!(answer.pointer("/error/kind"), Some(&json!("unprocessable")), "{answer}");
    }
    hang_up(socket).await;

    let mut socket = app.connect("/packed", &[]).await;
    for (n, (data, said)) in cases().into_iter().enumerate() {
        PRINTED.lock().unwrap_or_else(PoisonError::into_inner).clear();
        let message = rmp_serde::to_vec_named(&json!({ "event": "set", "id": n, "data": data })).expect("a MessagePack envelope");
        socket.send(Message::binary(message)).await.expect("the message is sent");
        let Message::Binary(bytes) = next_message(&mut socket).await else { panic!("a MessagePack gateway answers in binary frames") };
        let answer: Value = rmp_serde::from_slice(&bytes).expect("a MessagePack answer");
        assert_eq!(checked(&answer), format!("`data` could not be decoded: {said}"));
        assert_eq!(answer.pointer("/error/kind"), Some(&json!("bad_request")), "{answer}");
    }

    // Past the described bound the frame is not parsed again, and `rmp_serde` reports no position
    // to name in place of a path: the message names the category alone.
    PRINTED.lock().unwrap_or_else(PoisonError::into_inner).clear();
    let long = json!({ "age": "hunter2-planted", "pad": "x".repeat(ulo_transport::ParsedValue::DESCRIBED_UP_TO) });
    let message = rmp_serde::to_vec_named(&json!({ "event": "set", "id": 99, "data": long })).expect("a MessagePack envelope");
    assert!(message.len() > ulo_transport::ParsedValue::DESCRIBED_UP_TO);
    socket.send(Message::binary(message)).await.expect("the message is sent");
    let Message::Binary(bytes) = next_message(&mut socket).await else { panic!("a MessagePack gateway answers in binary frames") };
    let answer: Value = rmp_serde::from_slice(&bytes).expect("a MessagePack answer");
    assert_eq!(checked(&answer), "`data` could not be decoded: it does not decode as the expected type");
    hang_up(socket).await;
    app.stop().await;
}
