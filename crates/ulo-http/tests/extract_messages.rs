//! An extraction failure names what did not fit and never the value the caller sent (core DESIGN
//! decision 74): a value of the wrong type, an unknown enum variant, an unknown field, a tuple of
//! the wrong length, a missing field, a nested path and a syntax error, each holding a planted
//! value, reach the problem document's `detail`, `Display`, `Debug` and `{:#?}` of the
//! `ExtractError` and `Debug` of the `CallError` holding it with the path, the kind found and what
//! was expected, and without the planted value. `Json<T>`, `Form<T>`, `Query<T>` and `Path<T>`
//! each.

mod o1_support;

use std::sync::{Mutex, PoisonError};

use http::{Method, StatusCode};
use o1_support::{Call, Running, start};
use serde::Deserialize;
use ulo::{BoxError, ErrorHandler, ModuleDef, controller, handlers};
use ulo_http::{Form, Http, HttpCx, Json, Path, Query, Response};
use ulo_transport::{CallError, ExtractError};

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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct Strict {
    name: String,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct Choice {
    role: Role,
}

/// A type whose own `Deserialize` formats its input into `Error::custom`.
struct Pin;

impl<'de> Deserialize<'de> for Pin {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let input = String::deserialize(deserializer)?;
        Err(serde::de::Error::custom(format!("bad value {input}")))
    }
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct Login {
    pin: Pin,
}

/// What the error handler printed of each failure: `Display`, `Debug` and `{:#?}` of the
/// `ExtractError`, and `Debug` of the `CallError` holding it.
static PRINTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Witness;

impl ErrorHandler<Http> for Witness {
    async fn handle(&self, err: BoxError, _cx: &HttpCx) -> Result<Response, BoxError> {
        if let Some(call) = err.downcast_ref::<CallError>() {
            let mut printed = PRINTED.lock().unwrap_or_else(PoisonError::into_inner);
            printed.push(format!("{call:?}"));
            printed.push(format!("{call:#?}"));
            if let Some(extract) = call.source_as::<ExtractError>() {
                printed.extend([format!("{extract}"), format!("{extract:?}"), format!("{extract:#?}")]);
            }
        }
        Err(err)
    }
}

#[controller]
struct Inputs;

#[handlers]
#[error_handlers(value = Witness)]
impl Inputs {
    #[ulo_http::post("/json")]
    fn json(&self, _body: Json<Profile>) -> &'static str {
        "ok"
    }

    #[ulo_http::post("/json-strict")]
    fn json_strict(&self, _body: Json<Strict>) -> &'static str {
        "ok"
    }

    #[ulo_http::post("/json-login")]
    fn json_login(&self, _body: Json<Login>) -> &'static str {
        "ok"
    }

    #[ulo_http::post("/form")]
    fn form(&self, _body: Form<Choice>) -> &'static str {
        "ok"
    }

    #[ulo_http::post("/form-strict")]
    fn form_strict(&self, _body: Form<Strict>) -> &'static str {
        "ok"
    }

    #[ulo_http::get("/query")]
    fn query(&self, _query: Query<Choice>) -> &'static str {
        "ok"
    }

    #[ulo_http::get("/query-login")]
    fn query_login(&self, _query: Query<Login>) -> &'static str {
        "ok"
    }

    #[ulo_http::get("/role/{role}")]
    fn path(&self, _role: Path<Role>) -> &'static str {
        "ok"
    }
}

fn inputs(m: &mut ModuleDef<'_>) {
    m.controller::<Inputs>();
}

/// Sends `call` and answers its status and `detail`, having asserted that no rendering of the
/// failure, sent or printed, holds the planted text, and that each printed one holds what
/// `detail` says of the source.
async fn refused(app: &Running, call: Call) -> (StatusCode, String) {
    PRINTED.lock().unwrap_or_else(PoisonError::into_inner).clear();
    let reply = app.send(call).await;
    let body = reply.text();
    assert!(!body.contains(PLANTED), "the reply holds the planted value: {body}");
    let detail = reply.json()["detail"].as_str().unwrap_or_default().to_owned();
    let printed = std::mem::take(&mut *PRINTED.lock().unwrap_or_else(PoisonError::into_inner));
    assert_eq!(printed.len(), 5, "the error handler saw an `ExtractError` under a `CallError`: {printed:?}");
    // What the source prints, after the parameter and the category.
    let (_, source) = detail.split_once(": ").expect("a detail naming its parameter");
    for text in &printed {
        assert!(!text.contains(PLANTED), "a printed failure holds the planted value: {text}");
        assert!(text.contains(source), "a printed failure says what the reply says: {text} / {detail}");
    }
    (reply.status, detail)
}

fn post(path: &str, content_type: &str, body: &str) -> Call {
    Call::new(Method::POST, path).header("content-type", content_type).body(body.to_owned())
}

fn json(path: &str, body: &str) -> Call {
    post(path, "application/json", body)
}

const UNFIT: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;
const BAD: StatusCode = StatusCode::BAD_REQUEST;

/// Planted breaks: `Json<T>` decoding with serde_json's message as the source's text; the HTTP
/// parameter deserializer's `unknown_variant`, `unknown_field` and `custom` writing serde's text.
#[tokio::test]
async fn an_extraction_failure_names_the_path_the_kind_and_the_expected_type_and_never_the_value() {
    let app = start(inputs).await;
    let profile = |age: &str, role: &str, pair: &str, user: &str| format!(r#"{{"age": {age}, "role": {role}, "pair": {pair}, "user": {user}}}"#);
    let unfit = |tail: &str| (UNFIT, format!("`body` does not fit the expected type: {tail}"));

    let cases = [
        (json("/json", &profile(r#""hunter2-planted""#, r#""Admin""#, "[1, 2]", r#"{"age": 1}"#)), unfit("`age`: invalid type: string, expected u32")),
        (
            json("/json", &profile("1", r#""Wizard-planted""#, "[1, 2]", r#"{"age": 1}"#)),
            unfit("`role`: unknown variant, expected `Admin` or `Member`"),
        ),
        (
            json("/json", &profile("1", r#""Admin""#, r#"[1, 2, "x-planted"]"#, r#"{"age": 1}"#)),
            unfit("`pair`: invalid length 3, expected fewer elements in array"),
        ),
        (json("/json", r#"{"age": 1, "role": "Admin", "pair": [1, 2], "note": "x-planted"}"#), unfit("missing field `user`")),
        (
            json("/json", &profile("1", r#""Admin""#, "[1, 2]", r#"{"age": "x-planted"}"#)),
            unfit("`user.age`: invalid type: string, expected u32"),
        ),
        (json("/json-strict", r#"{"name": "a", "nickname-planted": 1}"#), unfit("unknown field, expected `name`")),
        (json("/json-login", r#"{"pin": "hunter2-planted"}"#), unfit("`pin`: invalid value")),
        (
            json("/json", r#"{"age": hunter2-planted}"#),
            (BAD, "`body` could not be decoded: expected value at line 1 column 9".to_owned()),
        ),
        (
            post("/form", "application/x-www-form-urlencoded", "role=Wizard-planted"),
            (UNFIT, "`role` does not fit the expected type: unknown variant, expected `Admin` or `Member`".to_owned()),
        ),
        (
            post("/form-strict", "application/x-www-form-urlencoded", "name=a&nickname-planted=1"),
            (UNFIT, "`body` does not fit the expected type: unknown field, expected `name`".to_owned()),
        ),
        (Call::get("/query?role=Wizard-planted"), (BAD, "`role` could not be decoded: unknown variant, expected `Admin` or `Member`".to_owned())),
        (Call::get("/query-login?pin=hunter2-planted"), (BAD, "`pin` could not be decoded: invalid value".to_owned())),
        (Call::get("/role/Wizard-planted"), (BAD, "`path` could not be decoded: unknown variant, expected `Admin` or `Member`".to_owned())),
    ];
    for (call, expected) in cases {
        assert_eq!(refused(&app, call).await, expected);
    }
    app.stop().await;
}
