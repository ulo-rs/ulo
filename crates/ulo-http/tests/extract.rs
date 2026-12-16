//! The HTTP extractors: each one's success and the `ExtractError` variant and parameter it fails
//! with, and the status that variant renders. Every case runs against two apps: one that renders
//! the failure as the framework does, and one whose global error handler reports the variant and
//! the parameter it saw, so a failure naming the wrong parameter shows. A parameter is read by its
//! type, so every spelling of a type reads what the type reads, and a parameter its `#[cfg]`
//! compiles out is neither read nor passed.

mod o1_support;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::StreamExt;
use http::{Method, StatusCode};
use o1_support::{Call, Running, start};
use serde::Deserialize;
use ulo::{AnyErrorHandler, BoxError, ErrorHandler, ModuleDef, controller, handlers};
use ulo_http::{BodyStream, Bytes, Form, Header, Host, Http, HttpBody, HttpCx, Json, Json as Document, MaxBody, Multipart, Path, Query, Response};
use ulo_transport::{CallError, ErrorKind, ExtractError, FieldViolation, FromCall, Valid, Validate};

#[derive(Deserialize)]
struct Search {
    page: u32,
    q: Option<String>,
}

#[derive(Deserialize)]
struct Tagged {
    tag: Vec<String>,
    page: Option<u32>,
}

#[derive(Deserialize)]
struct Ids {
    id: u32,
}

#[derive(Deserialize)]
struct Fit {
    #[allow(dead_code)]
    n: f64,
    #[allow(dead_code)]
    s: String,
}

#[derive(Deserialize)]
struct Login {
    user: String,
    pw: String,
}

#[derive(Deserialize, Validate)]
struct Item {
    #[validate(length(min = 1, max = 8))]
    name: String,
    #[validate(range(min = 1))]
    qty: u32,
}

/// What a host put in the request's extensions.
#[derive(Clone)]
struct Who(&'static str);

/// `Json` under a name of its own.
type Body<T> = Json<T>;

/// An upload of 1 to 4 bytes: the body as `Bytes` reads it, absent where `Bytes` is, under a rule
/// of its own for `Valid` that refuses the empty body `Bytes` reads for absent input.
struct Upload(Bytes);

impl FromCall<Http> for Upload {
    const CONSUMES_BODY: bool = true;

    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        <Bytes as FromCall<Http>>::from_call(cx).await.map(Upload)
    }

    async fn from_call_optional(cx: &HttpCx) -> Result<Option<Self>, ExtractError> {
        Ok(<Bytes as FromCall<Http>>::from_call_optional(cx).await?.map(Upload))
    }
}

impl Validate for Upload {
    fn validate(&self) -> Result<(), Vec<FieldViolation>> {
        if (1..=4).contains(&self.0.len()) { Ok(()) } else { Err(vec![FieldViolation::new("body", "1 to 4 bytes")]) }
    }
}

/// The calls that reached `/upload-counted`'s handler, on either app.
static UPLOADS_RUN: AtomicUsize = AtomicUsize::new(0);
static OPTIONALS_RUN: AtomicUsize = AtomicUsize::new(0);

/// A type no module binds, read only by a parameter compiled out.
#[expect(dead_code, reason = "named only by a parameter its `cfg` compiles out")]
struct Unbound;

#[controller]
struct Inputs;

#[handlers]
impl Inputs {
    #[ulo_http::get("/scalar/{id}")]
    fn scalar(&self, Path(id): Path<u32>) -> String {
        id.to_string()
    }

    #[ulo_http::get("/echo/{name}/{*rest}")]
    fn echo(&self, Path((name, rest)): Path<(String, String)>) -> String {
        format!("{name}|{rest}")
    }

    /// Reads no path parameter.
    #[ulo_http::get("/ignores/{name}")]
    fn ignores(&self) -> &'static str {
        "ran"
    }

    #[ulo_http::get("/record/{id}")]
    fn record(&self, Path(ids): Path<Ids>) -> String {
        ids.id.to_string()
    }

    #[ulo_http::get("/query")]
    fn query(&self, Query(search): Query<Search>) -> String {
        format!("{}|{}", search.page, search.q.as_deref().unwrap_or("-"))
    }

    #[ulo_http::get("/tags")]
    fn tags(&self, Query(tagged): Query<Tagged>) -> String {
        format!("{}|{}", tagged.tag.join(","), tagged.page.map_or("-".to_owned(), |page| page.to_string()))
    }

    #[ulo_http::post("/form-tags")]
    fn form_tags(&self, Form(tagged): Form<Tagged>) -> String {
        tagged.tag.join(",")
    }

    #[ulo_http::post("/json")]
    fn json(&self, Json(value): Json<serde_json::Value>) -> String {
        value["n"].to_string()
    }

    #[ulo_http::post("/json-typed")]
    fn json_typed(&self, Json(ids): Json<Ids>) -> String {
        ids.id.to_string()
    }

    #[ulo_http::post("/json-fit")]
    fn json_fit(&self, Json(_): Json<Fit>) -> String {
        String::new()
    }

    #[ulo_http::post("/json-map")]
    fn json_map(&self, Json(map): Json<HashMap<u32, String>>) -> String {
        map.len().to_string()
    }

    #[ulo_http::post("/form")]
    fn form(&self, Form(login): Form<Login>) -> String {
        format!("{}|{}", login.user, login.pw)
    }

    #[ulo_http::post("/upload")]
    #[meta(MaxBody(512))]
    async fn upload(&self, mut parts: Multipart) -> Result<String, CallError> {
        let refuse = |error: multer::Error| CallError::new(ErrorKind::BadRequest, error.to_string());
        let mut seen = Vec::new();
        while let Some(field) = parts.next_field().await.map_err(refuse)? {
            let name = field.name().unwrap_or("-").to_owned();
            let file = field.file_name().map(str::to_owned);
            let text = field.text().await.map_err(refuse)?;
            seen.push(match file {
                Some(file) => format!("{name}[{file}]={text}"),
                None => format!("{name}={text}"),
            });
        }
        Ok(seen.join(";"))
    }

    /// Reads the parts and answers what a read failure was, as its source reported it.
    #[ulo_http::post("/upload-small")]
    #[meta(MaxBody(16))]
    async fn upload_small(&self, mut parts: Multipart) -> String {
        loop {
            match parts.next_field().await {
                Ok(Some(field)) => drop(field.bytes().await),
                Ok(None) => return "ok".to_owned(),
                Err(multer::Error::StreamReadFailed(source)) => return describe_boxed(&source),
                Err(_) => return "other multipart error".to_owned(),
            }
        }
    }

    #[ulo_http::post("/stream")]
    #[meta(MaxBody(8))]
    async fn stream(&self, mut body: BodyStream) -> String {
        let mut read = 0;
        while let Some(chunk) = body.next().await {
            match chunk {
                Ok(bytes) => read += bytes.len(),
                Err(error) => return format!("{read}|{}", describe_boxed(&error)),
            }
        }
        format!("{read}|ok")
    }

    /// Propagates the stream's error, as a handler written with `?` does.
    #[ulo_http::post("/stream-through")]
    #[meta(MaxBody(8))]
    async fn stream_through(&self, mut body: BodyStream) -> Result<String, BoxError> {
        let mut read = 0;
        while let Some(chunk) = body.next().await {
            read += chunk?.len();
        }
        Ok(read.to_string())
    }

    /// Propagates the multipart error, from `next_field` and from reading a part alike.
    #[ulo_http::post("/upload-through")]
    #[meta(MaxBody(16))]
    async fn upload_through(&self, mut parts: Multipart) -> Result<String, multer::Error> {
        let mut read = 0;
        while let Some(field) = parts.next_field().await? {
            read += field.bytes().await?.len();
        }
        Ok(read.to_string())
    }

    #[ulo_http::post("/bytes")]
    #[meta(MaxBody(8))]
    fn bytes(&self, bytes: Bytes) -> String {
        bytes.len().to_string()
    }

    #[ulo_http::post("/json-small")]
    #[meta(MaxBody(8))]
    fn json_small(&self, Json(value): Json<serde_json::Value>) -> String {
        value.to_string()
    }

    #[ulo_http::post("/optional/bytes")]
    fn optional_bytes(&self, bytes: Option<Bytes>) -> String {
        bytes.map_or_else(|| "none".to_owned(), |bytes| format!("{:?}", bytes))
    }

    #[ulo_http::post("/optional/valid-upload")]
    fn optional_valid_upload(&self, upload: Option<Valid<Upload>>) -> String {
        upload.map_or_else(|| "none".to_owned(), |Valid(Upload(bytes))| format!("{:?}", bytes))
    }

    #[ulo_http::post("/valid-upload")]
    fn valid_upload(&self, Valid(Upload(bytes)): Valid<Upload>) -> String {
        format!("{:?}", bytes)
    }

    #[ulo_http::post("/optional/form")]
    fn optional_form(&self, login: Option<Form<Login>>) -> String {
        login.map_or_else(|| "none".to_owned(), |Form(login)| login.user)
    }

    #[ulo_http::post("/optional/stream")]
    async fn optional_stream(&self, body: Option<BodyStream>) -> String {
        let Some(mut body) = body else { return "none".to_owned() };
        let mut read = Vec::new();
        while let Some(chunk) = body.next().await {
            match chunk {
                Ok(bytes) => read.extend_from_slice(&bytes),
                Err(error) => return describe_boxed(&error),
            }
        }
        String::from_utf8_lossy(&read).into_owned()
    }

    #[ulo_http::post("/optional/upload")]
    fn optional_upload(&self, parts: Option<Multipart>) -> &'static str {
        if parts.is_some() { "some" } else { "none" }
    }

    /// Answers `none`, or `some|` and the parts' text joined by `;`, or the read error that ended
    /// the parts.
    #[ulo_http::post("/optional/upload-read")]
    async fn optional_upload_read(&self, parts: Option<Multipart>) -> String {
        let Some(mut parts) = parts else { return "none".to_owned() };
        let mut seen = Vec::new();
        loop {
            match parts.next_field().await {
                Ok(Some(field)) => match field.text().await {
                    Ok(text) => seen.push(text),
                    Err(error) => return format!("some|{error}"),
                },
                Ok(None) => return format!("some|{}", seen.join(";")),
                Err(error) => return format!("some|{error}"),
            }
        }
    }

    /// Counts the calls that reach it and reads none of the body.
    #[ulo_http::post("/upload-counted")]
    fn upload_counted(&self, _parts: Multipart) -> &'static str {
        UPLOADS_RUN.fetch_add(1, Ordering::SeqCst);
        "ran"
    }

    #[ulo_http::get("/host")]
    fn host(&self, who: Host<Who>) -> String {
        who.0.0.to_owned()
    }

    #[ulo_http::get("/host-optional")]
    fn host_optional(&self, who: Option<Host<Who>>) -> String {
        who.map_or("none", |who| who.0.0).to_owned()
    }

    #[ulo_http::get("/agent")]
    fn agent(&self, agent: Header<headers::UserAgent>) -> String {
        agent.as_str().to_owned()
    }

    #[ulo_http::get("/agent-optional")]
    fn agent_optional(&self, agent: Option<Header<headers::UserAgent>>) -> String {
        agent.map_or("none".to_owned(), |agent| agent.as_str().to_owned())
    }

    #[ulo_http::post("/valid")]
    fn valid(&self, item: Valid<Json<Item>>) -> String {
        format!("{}|{}", item.0.0.name, item.0.0.qty)
    }

    /// `raw` would be a second body consumer beside `ids` and `unbound` a dependency no module
    /// binds, so either one compiled in fails the build or the wiring.
    #[ulo_http::post("/gated")]
    fn gated(
        &self,
        #[cfg(any())] raw: Bytes,
        Json(ids): Json<Ids>,
        #[cfg(any())] unbound: ulo::Dep<Unbound>,
        #[cfg(test)] Query(search): Query<Search>,
    ) -> String {
        format!("{}|{}", ids.id, search.page)
    }

    /// Count the calls that reach them: the `Option` of a body extractor decides absence first, so
    /// an empty body runs the handler whatever its `Content-Type`, and a body with bytes and the
    /// wrong one does not.
    #[ulo_http::post("/optional-counted/json")]
    fn optional_counted_json(&self, _note: Option<Json<Ids>>) -> &'static str {
        OPTIONALS_RUN.fetch_add(1, Ordering::SeqCst);
        "ran"
    }

    #[ulo_http::post("/optional-counted/form")]
    fn optional_counted_form(&self, _login: Option<Form<Login>>) -> &'static str {
        OPTIONALS_RUN.fetch_add(1, Ordering::SeqCst);
        "ran"
    }

    #[ulo_http::post("/optional-counted/upload")]
    fn optional_counted_upload(&self, _parts: Option<Multipart>) -> &'static str {
        OPTIONALS_RUN.fetch_add(1, Ordering::SeqCst);
        "ran"
    }

    #[ulo_http::post("/spelled/alias")]
    fn alias(&self, note: Body<Ids>) -> String {
        note.0.id.to_string()
    }

    #[ulo_http::post("/spelled/renamed")]
    fn renamed(&self, note: Document<Ids>) -> String {
        note.0.id.to_string()
    }

    #[ulo_http::post("/spelled/qualified")]
    fn qualified(&self, note: ::ulo_http::Json<Ids>) -> String {
        note.0.id.to_string()
    }

    #[ulo_http::post("/spelled/optional")]
    fn optional(&self, note: std::option::Option<Json<Ids>>) -> String {
        note.map_or("none".to_owned(), |note| note.0.id.to_string())
    }

    #[ulo_http::post("/spelled/ignored")]
    fn ignored(&self, _: Json<Ids>) -> &'static str {
        "read"
    }

    #[ulo_http::get("/spelled/destructured/{id}")]
    fn destructured(&self, Path(Ids { id }): Path<Ids>) -> String {
        id.to_string()
    }

    #[ulo_http::post("/spelled/valid-query")]
    fn valid_query(&self, item: Valid<Query<Item>>, note: Json<Ids>) -> String {
        format!("{}|{}|{}", item.0.0.name, item.0.0.qty, note.0.id)
    }
}

fn describe(error: &ExtractError) -> String {
    match error {
        ExtractError::Missing { param, .. } => format!("Missing|{param}"),
        ExtractError::Malformed { param, .. } => format!("Malformed|{param}"),
        ExtractError::Mismatched { param, .. } => format!("Mismatched|{param}"),
        ExtractError::UnsupportedMediaType { param, expected, .. } => format!("UnsupportedMediaType|{param}|{expected}"),
        ExtractError::TooLarge { param, limit, .. } => format!("TooLarge|{param}|{limit}"),
        ExtractError::Invalid { param, violations, .. } => format!("Invalid|{param}|{}", violations.len()),
        ExtractError::HostMissing { param, type_name, .. } => format!("HostMissing|{param}|{type_name}"),
        _ => "other extract error".to_owned(),
    }
}

fn describe_boxed(error: &BoxError) -> String {
    error.downcast_ref::<ExtractError>().map_or_else(|| "not an extract error".to_owned(), describe)
}

/// Answers every error with 200 and what the extractor reported.
struct Report;

impl ErrorHandler<Http> for Report {
    async fn handle(&self, err: BoxError, _cx: &HttpCx) -> Result<Response, BoxError> {
        let call = CallError::from_boxed(err);
        let text = call.source_as::<ExtractError>().map_or_else(|| format!("other|{}", call.kind()), describe);
        Ok(Response::new(HttpBody::from(text)))
    }
}

fn plain(m: &mut ModuleDef<'_>) {
    m.controller::<Inputs>();
}

fn reporting(m: &mut ModuleDef<'_>) {
    plain(m);
    let report: Arc<AnyErrorHandler<Http>> = Arc::new(Report);
    m.enhancer::<AnyErrorHandler<Http>>().value(report);
}

/// The framework's plain app and the reporting one.
struct Apps {
    plain: Running,
    reporting: Running,
}

impl Apps {
    async fn start() -> Apps {
        Apps { plain: start(plain).await, reporting: start(reporting).await }
    }

    /// `call` answers `status` on the plain app and the reporting app sees `report`.
    async fn fails(&self, call: impl Fn() -> Call, status: StatusCode, report: &str) -> o1_support::Reply {
        let reply = self.plain.send(call()).await;
        assert_eq!(reply.status, status, "{report}: the status the plain app renders");
        let seen = self.reporting.send(call()).await;
        assert_eq!(seen.text(), report, "what the extractor reported");
        reply
    }

    /// `call` succeeds on both apps with body `expected`.
    async fn succeeds(&self, call: impl Fn() -> Call, expected: &str) {
        for app in [&self.plain, &self.reporting] {
            let reply = app.send(call()).await;
            assert_eq!((reply.status, reply.text()), (StatusCode::OK, expected.to_owned()));
        }
    }

    async fn stop(self) {
        self.plain.stop().await;
        self.reporting.stop().await;
    }
}

const BAD: StatusCode = StatusCode::BAD_REQUEST;

#[tokio::test]
async fn path_parses_a_scalar_and_a_record_and_a_failure_names_the_field_when_serde_does() {
    let apps = Apps::start().await;

    apps.succeeds(|| Call::get("/scalar/7"), "7").await;
    apps.succeeds(|| Call::get("/record/8"), "8").await;
    apps.fails(|| Call::get("/scalar/abc"), BAD, "Malformed|path").await;
    apps.fails(|| Call::get("/record/abc"), BAD, "Malformed|id").await;
    apps.stop().await;
}

#[tokio::test]
async fn query_decodes_values_and_a_failure_names_the_field() {
    let apps = Apps::start().await;

    apps.succeeds(|| Call::get("/query?page=2"), "2|-").await;
    apps.succeeds(|| Call::get("/query?page=2&q=a%20b+c"), "2|a b c").await;
    apps.fails(|| Call::get("/query?q=x"), BAD, "Missing|page").await;
    apps.fails(|| Call::get("/query?page=many"), BAD, "Malformed|page").await;
    apps.stop().await;
}

/// A query and a form read through one parser: a repeated key fills a `Vec` field in the order
/// written, and a repeated key into a scalar field is the field's failure, 400 in a query and 422
/// in a form, naming the field.
#[tokio::test]
async fn a_repeated_key_fills_a_vec_and_into_a_scalar_fails_naming_the_field() {
    let apps = Apps::start().await;
    let form = |body: &'static str| move || Call::new(Method::POST, "/form-tags").header("content-type", "application/x-www-form-urlencoded").body(body);

    apps.succeeds(|| Call::get("/tags?tag=b&page=3&tag=a"), "b,a|3").await;
    apps.succeeds(|| Call::get("/tags?tag=one"), "one|-").await;
    apps.fails(|| Call::get("/tags?tag=a&page=1&page=2"), BAD, "Malformed|page").await;
    apps.succeeds(form("tag=x&tag=y+z"), "x,y z").await;
    apps.fails(form("tag=x&page=1&page=2"), StatusCode::UNPROCESSABLE_ENTITY, "Mismatched|page").await;
    apps.stop().await;
}

#[tokio::test]
async fn json_needs_a_json_media_type_and_a_body_and_names_what_failed() {
    let apps = Apps::start().await;
    let json = |content_type: &'static str, body: &'static str| move || Call::new(Method::POST, "/json").header("content-type", content_type).body(body);

    apps.succeeds(json("application/json", r#"{"n":5}"#), "5").await;
    apps.succeeds(json("application/json; charset=utf-8", r#"{"n":6}"#), "6").await;
    apps.succeeds(json("application/vnd.api+json", r#"{"n":7}"#), "7").await;
    apps.succeeds(json("application/problem+json", r#"{"n":8}"#), "8").await;

    let wrong = apps.fails(json("text/plain", r#"{"n":1}"#), StatusCode::UNSUPPORTED_MEDIA_TYPE, "UnsupportedMediaType|body|application/json").await;
    assert_eq!(wrong.header("accept"), Some("application/json"), "a 415 names what is accepted");
    // RFC 9110 §8.3 lets a recipient without a `Content-Type` either assume a type or refuse; a
    // JSON body without one is refused as of no JSON type.
    let unlabelled = || Call::new(Method::POST, "/json").body(r#"{"n":1}"#);
    apps.fails(unlabelled, StatusCode::UNSUPPORTED_MEDIA_TYPE, "UnsupportedMediaType|body|application/json").await;
    apps.fails(json("application/json", "{not json"), BAD, "Malformed|body").await;
    apps.fails(|| Call::new(Method::POST, "/json").header("content-type", "application/json"), BAD, "Missing|body").await;
    apps.stop().await;
}

/// RFC 9110 §15.5.21: content whose syntax is correct and which the server cannot process is 422,
/// syntax that is not JSON 400. A body cut off mid-value is a syntax failure.
#[tokio::test]
async fn json_that_parses_and_does_not_fit_the_type_is_mismatched_422_and_json_that_does_not_parse_is_malformed_400() {
    let apps = Apps::start().await;
    let typed = |body: &'static str| move || Call::new(Method::POST, "/json-typed").header("content-type", "application/json").body(body);

    apps.succeeds(typed(r#"{"id":4}"#), "4").await;
    for body in [r#"{"wrong":1}"#, r#"{"id":"four"}"#, r#"{"id":-1}"#, r#""four""#] {
        let reply = apps.fails(typed(body), StatusCode::UNPROCESSABLE_ENTITY, "Mismatched|body").await;
        assert_eq!(reply.header("content-type"), Some("application/problem+json"), "{body}");
        assert_eq!((reply.json()["status"].as_u64(), reply.json()["title"].as_str()), (Some(422), Some("Unprocessable Content")), "{body}");
        let detail = reply.json()["detail"].as_str().unwrap_or_default().to_owned();
        assert!(detail.starts_with("`body` does not fit the expected type: "), "{body}: {detail}");
    }
    for body in ["nope", r#"{"id":"#, r#"{"id":4"#] {
        apps.fails(typed(body), BAD, "Malformed|body").await;
    }
    // serde_json reports a map key that is not the number the type asks for as a syntax error,
    // though the body is JSON.
    let map = |body: &'static str| move || Call::new(Method::POST, "/json-map").header("content-type", "application/json").body(body);
    apps.succeeds(map(r#"{"1":"a"}"#), "1").await;
    apps.fails(map(r#"{"one":"a"}"#), StatusCode::UNPROCESSABLE_ENTITY, "Mismatched|body").await;
    apps.fails(map(r#"{"one":"a""#), BAD, "Malformed|body").await;
    apps.stop().await;
}

/// serde_json files three more refusals of valid JSON under `Syntax`: a number past `f64`, a lone
/// surrogate escape in a string, and nesting past its limit of 128. All are content the server
/// cannot accept, so 422 with serde_json's detail, whichever category it names.
#[tokio::test]
async fn valid_json_serde_files_as_syntax_is_still_mismatched_422_with_the_detail() {
    let apps = Apps::start().await;
    let post = |route: &'static str, body: String| move || Call::new(Method::POST, route).header("content-type", "application/json").body(body.clone());
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let cases = [
        ("/json-fit", r#"{"n":1e400,"s":"a"}"#.to_owned(), "number out of range"),
        ("/json-fit", r#"{"n":1,"s":"\ud800"}"#.to_owned(), "hex escape"),
        ("/json", deep, "recursion limit exceeded"),
    ];
    for (route, body, detail) in cases {
        let shown = body.chars().take(24).collect::<String>();
        let reply = apps.fails(post(route, body), StatusCode::UNPROCESSABLE_ENTITY, "Mismatched|body").await;
        let text = reply.json()["detail"].as_str().unwrap_or_default().to_owned();
        assert!(text.contains(detail), "{shown}: {text}");
    }
    apps.stop().await;
}

#[tokio::test]
async fn form_needs_the_urlencoded_media_type_and_names_the_field_that_failed() {
    let apps = Apps::start().await;
    let form = |content_type: &'static str, body: &'static str| move || Call::new(Method::POST, "/form").header("content-type", content_type).body(body);
    let urlencoded = "application/x-www-form-urlencoded";

    apps.succeeds(form(urlencoded, "user=ann&pw=x%21"), "ann|x!").await;
    let wrong = apps.fails(form("application/json", "user=ann&pw=x"), StatusCode::UNSUPPORTED_MEDIA_TYPE, &format!("UnsupportedMediaType|body|{urlencoded}")).await;
    assert_eq!(wrong.header("accept"), Some(urlencoded));
    let unlabelled = || Call::new(Method::POST, "/form").body("user=ann&pw=x");
    apps.fails(unlabelled, StatusCode::UNSUPPORTED_MEDIA_TYPE, &format!("UnsupportedMediaType|body|{urlencoded}")).await;
    // Every byte sequence parses as a form, so a field it lacks is content that does not fit.
    apps.fails(form(urlencoded, "user=ann"), StatusCode::UNPROCESSABLE_ENTITY, "Mismatched|pw").await;
    apps.stop().await;
}

const UPLOAD: &str = "--XB\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nHello\r\n\
--XB\r\nContent-Disposition: form-data; name=\"doc\"; filename=\"a.txt\"\r\nContent-Type: text/plain\r\n\r\ncontents\r\n--XB--\r\n";

#[tokio::test]
async fn multipart_yields_text_and_file_fields_in_order() {
    let apps = Apps::start().await;
    let upload = || Call::new(Method::POST, "/upload").header("content-type", "multipart/form-data; boundary=XB").body(UPLOAD);

    apps.succeeds(upload, "title=Hello;doc[a.txt]=contents").await;
    apps.stop().await;
}

#[tokio::test]
async fn a_multipart_body_that_outgrows_the_limit_mid_stream_fails_the_read_with_too_large() {
    let apps = Apps::start().await;
    let upload = || Call::new(Method::POST, "/upload-small").header("content-type", "multipart/form-data; boundary=XB").body(UPLOAD);

    apps.succeeds(upload, "TooLarge|body|16").await;
    apps.stop().await;
}

/// A bare `Multipart` reads none of the body during extraction, so an empty body, however it is
/// framed, reaches the handler and fails its first `next_field`: returned with `?`, 400 `Malformed`
/// naming `body`, its detail saying the body ended before the first boundary.
///
/// Planted breaks: `Multipart::from_call` deciding an empty body first, as `Option<Multipart>`
/// does, which answers `Missing`; and the parts read without the item for an empty body, which
/// leaves multer's `incomplete multipart stream` as the detail.
#[tokio::test]
async fn an_empty_body_reaches_a_bare_multipart_handler_and_fails_its_first_next_field_malformed() {
    let apps = Apps::start().await;
    let multipart = |call: Call| call.header("content-type", "multipart/form-data; boundary=XB");
    let path = "/upload-through";
    type Framed = (&'static str, Box<dyn Fn() -> Call>);
    let empties: [Framed; 4] = [
        ("no body", Box::new(move || multipart(Call::new(Method::POST, path)))),
        ("`Content-Length: 0`", Box::new(move || multipart(Call::new(Method::POST, path).header("content-length", "0")))),
        ("no frames", Box::new(move || multipart(no_frames(path)()))),
        ("one empty frame", Box::new(move || multipart(one_empty_frame(path)()))),
    ];
    let reason = apps.plain.app().redact(BoxError::from("the body ended before the first boundary, with no bytes"));
    let expected = ExtractError::malformed("body", reason).to_string();

    for (framing, call) in empties {
        let reply = apps.fails(&call, BAD, "Malformed|body").await;
        assert_eq!(reply.json()["detail"].as_str(), Some(expected.as_str()), "{framing}");
    }
    apps.stop().await;
}

/// A refusal the request head decides is made at extraction and the handler never runs, an empty
/// body included: a `Content-Type` that is not `multipart/form-data`, none, one without a
/// `boundary`, and a declared length over the limit.
///
/// Planted break: `Multipart::from_call` reading no boundary from the head and leaving the parts
/// to fail on the body, which runs the handler.
#[tokio::test]
async fn a_multipart_refusal_the_head_decides_is_made_before_the_handler_runs() {
    let apps = Apps::start().await;
    let counted = || Call::new(Method::POST, "/upload-counted");
    let unsupported = "UnsupportedMediaType|body|multipart/form-data";

    apps.fails(|| counted().header("content-type", "text/plain").body(UPLOAD), StatusCode::UNSUPPORTED_MEDIA_TYPE, unsupported).await;
    apps.fails(|| counted().body(UPLOAD), StatusCode::UNSUPPORTED_MEDIA_TYPE, unsupported).await;
    apps.fails(|| counted().header("content-type", "multipart/form-data").body(UPLOAD), StatusCode::UNSUPPORTED_MEDIA_TYPE, unsupported).await;
    apps.fails(|| counted().header("content-type", "text/plain"), StatusCode::UNSUPPORTED_MEDIA_TYPE, unsupported).await;
    apps.fails(|| counted().chunks(Vec::<&str>::new()), StatusCode::UNSUPPORTED_MEDIA_TYPE, unsupported).await;
    apps.fails(
        || counted().header("content-type", "multipart/form-data; boundary=XB").header("content-length", "4194304").body(UPLOAD),
        StatusCode::PAYLOAD_TOO_LARGE,
        "TooLarge|body|2097152",
    )
    .await;
    assert_eq!(UPLOADS_RUN.load(Ordering::SeqCst), 0, "no refused call reached the handler");

    apps.succeeds(|| counted().header("content-type", "multipart/form-data; boundary=XB").body(UPLOAD), "ran").await;
    assert_eq!(UPLOADS_RUN.load(Ordering::SeqCst), 2, "a call that reaches the handler is counted, once on each app");
    apps.stop().await;
}

#[tokio::test]
async fn multipart_without_a_boundary_is_unsupported_and_a_declared_length_over_the_limit_is_too_large() {
    let apps = Apps::start().await;

    apps.fails(
        || Call::new(Method::POST, "/upload").header("content-type", "multipart/form-data").body(UPLOAD),
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "UnsupportedMediaType|body|multipart/form-data",
    )
    .await;
    apps.fails(
        || Call::new(Method::POST, "/upload").header("content-type", "multipart/form-data; boundary=XB").header("content-length", "999").body(UPLOAD),
        StatusCode::PAYLOAD_TOO_LARGE,
        "TooLarge|body|512",
    )
    .await;
    apps.stop().await;
}

#[tokio::test]
async fn a_body_stream_and_bytes_stop_at_the_routes_max_body_and_report_the_limit() {
    let apps = Apps::start().await;

    apps.succeeds(|| Call::new(Method::POST, "/stream").body("12345"), "5|ok").await;
    apps.succeeds(|| Call::new(Method::POST, "/stream").body("123456789012345678"), "0|TooLarge|body|8").await;
    apps.succeeds(|| Call::new(Method::POST, "/bytes").body("12345678"), "8").await;
    apps.fails(|| Call::new(Method::POST, "/bytes").body("123456789"), StatusCode::PAYLOAD_TOO_LARGE, "TooLarge|body|8").await;
    apps.stop().await;
}

#[tokio::test]
async fn a_body_of_no_known_length_is_held_to_the_limit_as_its_frames_arrive() {
    let apps = Apps::start().await;
    let bytes = |frames: &'static [&'static str]| move || Call::new(Method::POST, "/bytes").chunks(frames.iter().copied());
    let stream = |frames: &'static [&'static str]| move || Call::new(Method::POST, "/stream-through").chunks(frames.iter().copied());

    apps.succeeds(bytes(&["1234", "5678"]), "8").await;
    apps.fails(bytes(&["1234", "5678", "9"]), StatusCode::PAYLOAD_TOO_LARGE, "TooLarge|body|8").await;
    apps.fails(bytes(&["123456789"]), StatusCode::PAYLOAD_TOO_LARGE, "TooLarge|body|8").await;
    apps.succeeds(stream(&["1234", "5678"]), "8").await;
    apps.fails(stream(&["12345", "6789"]), StatusCode::PAYLOAD_TOO_LARGE, "TooLarge|body|8").await;
    // The reader sees the bytes within the limit and then the error that names the limit.
    apps.succeeds(|| Call::new(Method::POST, "/stream").chunks(["12345", "6789"]), "5|TooLarge|body|8").await;
    apps.stop().await;
}

#[tokio::test]
async fn a_multipart_body_of_no_known_length_over_the_limit_answers_413_when_the_handler_propagates_the_read_error() {
    let apps = Apps::start().await;
    let frames = |frames: Vec<String>| move || Call::new(Method::POST, "/upload-through").header("content-type", "multipart/form-data; boundary=XB").chunks(frames.clone());
    let (first, rest) = UPLOAD.split_at(40);
    let (second, third) = rest.split_at(60);
    let parts = vec![first.to_owned(), second.to_owned(), third.to_owned()];

    // The first frame already passes the limit, so the error comes out of `next_field`.
    let reply = apps.fails(frames(parts.clone()), StatusCode::PAYLOAD_TOO_LARGE, "TooLarge|body|16").await;
    assert_eq!(reply.json()["status"], 413);
    assert_eq!(reply.json()["detail"], ExtractError::too_large("body", 16).to_string(), "the problem names the limit");

    // The same frames under a limit they fit are read whole.
    let fits = parts.clone();
    apps.succeeds(
        move || Call::new(Method::POST, "/upload").header("content-type", "multipart/form-data; boundary=XB").chunks(fits.clone()),
        "title=Hello;doc[a.txt]=contents",
    )
    .await;
    apps.stop().await;
}

#[tokio::test]
async fn a_host_value_is_read_from_the_request_and_its_absence_is_a_withheld_500_unless_optional() {
    let apps = Apps::start().await;

    apps.succeeds(|| Call::get("/host").ext(Who("ann")), "ann").await;
    apps.succeeds(|| Call::get("/host-optional").ext(Who("bob")), "bob").await;
    apps.succeeds(|| Call::get("/host-optional"), "none").await;

    let report = format!("HostMissing|host|{}", std::any::type_name::<Who>());
    let missing = apps.fails(|| Call::get("/host"), StatusCode::INTERNAL_SERVER_ERROR, &report).await;
    assert!(!missing.text().contains("Who"), "the deployment fault names no type to the client: {}", missing.text());
    apps.stop().await;
}

#[tokio::test]
async fn a_typed_header_is_read_and_its_absence_names_the_header_unless_optional() {
    let apps = Apps::start().await;

    apps.succeeds(|| Call::get("/agent").header("user-agent", "o1/1"), "o1/1").await;
    apps.succeeds(|| Call::get("/agent-optional"), "none").await;
    apps.succeeds(|| Call::get("/agent-optional").header("user-agent", "o1/2"), "o1/2").await;
    apps.fails(|| Call::get("/agent"), BAD, "Missing|user-agent").await;
    apps.stop().await;
}

#[tokio::test]
async fn valid_runs_after_extraction_and_answers_422_with_every_violated_field() {
    let apps = Apps::start().await;
    let item = |body: &'static str| move || Call::new(Method::POST, "/valid").header("content-type", "application/json").body(body);

    apps.succeeds(item(r#"{"name":"ok","qty":2}"#), "ok|2").await;
    let reply = apps.fails(item(r#"{"name":"","qty":0}"#), StatusCode::UNPROCESSABLE_ENTITY, "Invalid|Json|2").await;

    let problem = reply.json();
    let details = problem["details"].as_array().expect("details");
    assert_eq!(details[0]["type"], "field_violations");
    let mut fields: Vec<&str> = details[0]["violations"].as_array().expect("violations").iter().filter_map(|violation| violation["field"].as_str()).collect();
    fields.sort_unstable();
    assert_eq!(fields, ["name", "qty"]);

    // A body that does not extract fails as extraction, before validation runs: `{}` is JSON that
    // lacks both fields, the same 422 a violated rule answers, and text that is not JSON is 400.
    apps.fails(item("{}"), StatusCode::UNPROCESSABLE_ENTITY, "Mismatched|body").await;
    apps.fails(item("{"), BAD, "Malformed|body").await;
    apps.stop().await;
}

#[tokio::test]
async fn a_multipart_read_error_that_is_not_the_limit_is_malformed_and_answers_400() {
    let apps = Apps::start().await;
    // Within the limit of 16 and cut off in the middle of a part's headers.
    let cut = || Call::new(Method::POST, "/upload-through").header("content-type", "multipart/form-data; boundary=XB").chunks(["--XB\r\n", "bad"]);
    // A first line that is not the declared boundary.
    let broken = || Call::new(Method::POST, "/upload-through").header("content-type", "multipart/form-data; boundary=XB").body("--ZZ\r\nx\r\n");
    for (name, call) in [("cut", &cut as &dyn Fn() -> Call), ("broken boundary", &broken)] {
        let reply = apps.plain.send(call()).await;
        assert_eq!(reply.status, BAD, "{name}: {}", reply.text());
        assert_eq!(reply.json()["status"], 400, "{name}");
        let seen = apps.reporting.send(call()).await;
        assert_eq!(seen.text(), "Malformed|body", "{name}: the error handlers see `Malformed` naming `body`");
    }
    apps.stop().await;
}

/// The `#[cfg(any())]` parameters exist in the source alone: the body reaches `ids`, the wiring
/// asks for no `Unbound`, and the `#[cfg(test)]` parameter is read and passed.
#[tokio::test]
async fn a_parameter_compiled_out_is_neither_read_nor_passed_and_one_compiled_in_is_both() {
    let apps = Apps::start().await;
    let gated = |path: &'static str| move || Call::new(Method::POST, path).header("content-type", "application/json").body(r#"{"id":3}"#);

    apps.succeeds(gated("/gated?page=8"), "3|8").await;
    apps.fails(gated("/gated"), BAD, "Missing|page").await;
    apps.stop().await;
}

/// An alias, a renamed import, a qualified path and a qualified `Option` read what `Json` reads
/// and fail as it fails; a wildcard pattern and a destructuring one are read as a named binding is.
#[tokio::test]
async fn every_spelling_of_an_extractor_reads_what_its_type_reads() {
    let apps = Apps::start().await;
    let json = |route: &'static str, body: &'static str| move || Call::new(Method::POST, route).header("content-type", "application/json").body(body);

    for route in ["/spelled/alias", "/spelled/renamed", "/spelled/qualified", "/spelled/optional"] {
        apps.succeeds(json(route, r#"{"id":5}"#), "5").await;
        apps.fails(json(route, r#"{"id":"five"}"#), StatusCode::UNPROCESSABLE_ENTITY, "Mismatched|body").await;
    }
    apps.succeeds(|| Call::new(Method::POST, "/spelled/optional"), "none").await;
    apps.succeeds(json("/spelled/ignored", r#"{"id":5}"#), "read").await;
    apps.fails(json("/spelled/ignored", "{not json"), BAD, "Malformed|body").await;
    apps.succeeds(|| Call::get("/spelled/destructured/6"), "6").await;
    apps.fails(|| Call::get("/spelled/destructured/six"), BAD, "Malformed|id").await;
    apps.stop().await;
}

/// `Valid` reads only what it wraps, so a validated query beside a JSON body leaves the body to
/// the body extractor.
#[tokio::test]
async fn a_validated_query_beside_a_json_body_reads_each_from_its_own_part() {
    let apps = Apps::start().await;
    let call = |path: &'static str| move || Call::new(Method::POST, path).header("content-type", "application/json").body(r#"{"id":2}"#);

    apps.succeeds(call("/spelled/valid-query?name=pen&qty=3"), "pen|3|2").await;
    apps.fails(call("/spelled/valid-query?name=pen&qty=0"), StatusCode::UNPROCESSABLE_ENTITY, "Invalid|Query|1").await;
    apps.stop().await;
}

/// A path parameter whose percent-decoded bytes are not UTF-8 fails the request with
/// `Malformed` naming `path`, 400, whether or not the handler reads it, and the detail names the
/// parameter without its bytes.
#[tokio::test]
async fn a_path_parameter_that_decodes_to_no_utf_8_fails_400_and_is_never_read_lossily() {
    let apps = Apps::start().await;

    apps.succeeds(|| Call::get("/echo/caf%C3%A9/a%20b/c"), "café|a b/c").await;
    for path in ["/echo/%FF/x", "/echo/ok/x/%C3", "/ignores/a%E9b"] {
        let reply = apps.fails(move || Call::get(path), BAD, "Malformed|path").await;
        let detail = reply.json()["detail"].as_str().unwrap_or_default().to_owned();
        assert!(detail.contains("is not UTF-8"), "{path}: {detail}");
        assert!(!detail.contains('\u{FFFD}') && !detail.contains("%E9") && !detail.contains("%FF"), "{path}: {detail}");
    }
    let named = apps.plain.send(Call::get("/echo/ok/%FF")).await;
    assert!(named.text().contains("`rest`"), "the detail names the parameter: {}", named.text());
    apps.stop().await;
}

/// A body of unknown length with no frame, or with an empty one, is a request with no body, as
/// `Content-Length: 0` is: the length is learned by reading the first frame.
fn no_frames(path: &'static str) -> impl Fn() -> Call {
    move || Call::new(Method::POST, path).chunks(Vec::<&str>::new())
}

fn one_empty_frame(path: &'static str) -> impl Fn() -> Call {
    move || Call::new(Method::POST, path).chunks([""])
}

/// For a body extractor, absent is an empty body, decided before the media type: `Option<E>` is
/// `None` for one whatever its `Content-Type`, a body of unknown length included. `Bytes`,
/// `BodyStream` and `Multipart` answer it through `from_call_optional`, and `Valid` calls
/// `Upload`'s, which calls `Bytes`'s, so `Option<Valid<Upload>>` is `None` where `Option<Bytes>` is
/// although `Upload`'s rule refuses an empty body.
///
/// Planted breaks: `Bytes`, `BodyStream`, `Multipart` or `Valid` keeping the default
/// `from_call_optional`, which reads an empty body as `Some` (`Bytes`, `BodyStream`), refuses its
/// media type (`Multipart`, 415) or validates it (`Valid`, 422).
#[tokio::test]
async fn an_option_of_a_body_extractor_is_none_for_an_empty_body_before_any_media_type_check() {
    let apps = Apps::start().await;

    for path in ["/spelled/optional", "/optional/bytes", "/optional/valid-upload", "/optional/form", "/optional/stream", "/optional/upload"] {
        apps.succeeds(move || Call::new(Method::POST, path), "none").await;
        apps.succeeds(move || Call::new(Method::POST, path).header("content-length", "0"), "none").await;
        apps.succeeds(no_frames(path), "none").await;
        apps.succeeds(one_empty_frame(path), "none").await;
        apps.succeeds(move || Call::new(Method::POST, path).header("content-type", "text/plain").chunks(Vec::<&str>::new()), "none").await;
        apps.succeeds(move || Call::new(Method::POST, path).header("content-type", "application/json").chunks([""]), "none").await;
    }
    apps.stop().await;
}

/// Under `Option`, absence is decided before any other check, and a body that is present then gets
/// the bare form's checks and answers. An empty body, whatever its `Content-Type`, is `None` and the
/// handler runs; a body with bytes and a `Content-Type` the extractor does not read, or none, is
/// refused 415 and the handler never runs. `Json`, `Form` and `Multipart` follow one rule.
///
/// Planted break: the media-type check removed from one extractor, which reads the body with bytes
/// as present and runs the handler (`Multipart`) or fails it as malformed (`Json`, `Form`); and the
/// check moved ahead of the absence test, which refuses the empty bodies below.
#[tokio::test]
async fn an_option_of_json_form_or_multipart_decides_absence_before_the_media_type() {
    let apps = Apps::start().await;
    let routes = [
        ("/optional-counted/json", "application/json", "UnsupportedMediaType|body|application/json", "{\"id\":1}"),
        ("/optional-counted/form", "application/x-www-form-urlencoded", "UnsupportedMediaType|body|application/x-www-form-urlencoded", "user=a&pw=b"),
        ("/optional-counted/upload", "multipart/form-data; boundary=XB", "UnsupportedMediaType|body|multipart/form-data", UPLOAD),
    ];
    let before = OPTIONALS_RUN.load(Ordering::SeqCst);
    let mut ran = 0;

    for (path, _, report, body) in routes {
        for wrong in [None, Some("text/plain")] {
            apps.succeeds(move || typed(wrong, Call::new(Method::POST, path)), "ran").await;
            apps.succeeds(move || typed(wrong, Call::new(Method::POST, path).header("content-length", "0")), "ran").await;
            apps.succeeds(move || typed(wrong, Call::new(Method::POST, path).chunks(Vec::<&str>::new())), "ran").await;
            ran += 6;
            apps.fails(move || typed(wrong, Call::new(Method::POST, path).body(body)), StatusCode::UNSUPPORTED_MEDIA_TYPE, report).await;
            apps.fails(move || typed(wrong, Call::new(Method::POST, path).chunks([body])), StatusCode::UNSUPPORTED_MEDIA_TYPE, report).await;
        }
    }
    assert_eq!(OPTIONALS_RUN.load(Ordering::SeqCst) - before, ran, "only the empty bodies reached a handler, once on each app");

    for (path, right, _, body) in routes {
        apps.succeeds(move || Call::new(Method::POST, path).header("content-type", right).body(body), "ran").await;
    }
    apps.stop().await;
}

fn typed(content_type: Option<&'static str>, call: Call) -> Call {
    match content_type {
        Some(value) => call.header("content-type", value),
        None => call,
    }
}

/// An empty body is a value of a bare `Bytes` and `BodyStream`, whatever its `Content-Type` and
/// however its emptiness is framed: zero bytes, and a stream that ends at once.
#[tokio::test]
async fn bytes_and_a_body_stream_read_an_empty_body_as_empty() {
    let apps = Apps::start().await;
    let empties = |path: &'static str| -> [Box<dyn Fn() -> Call>; 5] {
        [
            Box::new(move || Call::new(Method::POST, path)),
            Box::new(move || Call::new(Method::POST, path).header("content-length", "0")),
            Box::new(no_frames(path)),
            Box::new(one_empty_frame(path)),
            Box::new(move || Call::new(Method::POST, path).header("content-type", "application/json").chunks(Vec::<&str>::new())),
        ]
    };

    for (path, expected) in [("/bytes", "0"), ("/stream", "0|ok"), ("/stream-through", "0")] {
        for call in empties(path) {
            apps.succeeds(call, expected).await;
        }
    }
    apps.stop().await;
}

/// `Option<Bytes>` and `Option<BodyStream>` are `Some` for a body with bytes, its length declared
/// or learned by reading, and `Option<Valid<Upload>>` over `Bytes` answers as `Option<Bytes>`.
#[tokio::test]
async fn an_option_of_bytes_or_a_body_stream_is_some_for_a_body_with_bytes() {
    let apps = Apps::start().await;

    for (path, expected) in [("/optional/bytes", "b\"abcd\""), ("/optional/valid-upload", "b\"abcd\""), ("/optional/stream", "abcd")] {
        apps.succeeds(move || Call::new(Method::POST, path).body("abcd"), expected).await;
        apps.succeeds(move || Call::new(Method::POST, path).chunks(["ab", "cd"]), expected).await;
        apps.succeeds(move || Call::new(Method::POST, path).chunks(["", "ab", "", "cd"]), expected).await;
    }
    apps.stop().await;
}

/// `Option<Multipart>` is `Some` for a body with bytes, and its parts are read from the first byte
/// on, the frame read to find that byte included. A body with bytes that is not multipart is
/// `Some` as well, and fails at `next_field`.
///
/// Planted breaks: the frame read to find the first byte dropped rather than handed on, which
/// loses the first part's boundary; and `Option<Multipart>` answering `None` for a body whose first
/// bytes are not its boundary.
#[tokio::test]
async fn an_option_of_multipart_is_some_for_a_body_with_bytes_its_first_part_intact() {
    let apps = Apps::start().await;
    let read = || Call::new(Method::POST, "/optional/upload-read").header("content-type", "multipart/form-data; boundary=XB");
    let (first, rest) = UPLOAD.split_at(40);

    apps.succeeds(|| read().body(UPLOAD), "some|Hello;contents").await;
    apps.succeeds(move || read().chunks(["", first, "", rest]), "some|Hello;contents").await;
    apps.succeeds(|| read().body("not multipart"), "some|incomplete multipart stream").await;
    apps.succeeds(|| read().chunks(["", "--ZZ\r\nx\r\n"]), "some|incomplete multipart stream").await;
    apps.stop().await;
}

/// `Valid` validates what `Option` reads as `Some` and only that: under `Option`, a body with
/// bytes that fails `Upload`'s rule answers 422; bare, the empty body `Bytes` reads is a value and
/// fails the rule, 422, where `Option<Valid<Upload>>` is `None` for it.
///
/// Planted breaks: `Valid::from_call_optional` answering `Some` without validating, which reads
/// the long body; and `Valid` validating nothing, which reads the bare empty body.
#[tokio::test]
async fn valid_validates_a_present_value_under_option_and_the_value_bytes_reads_bare() {
    let apps = Apps::start().await;
    let long = |path: &'static str| move || Call::new(Method::POST, path).body("abcdef");
    let long_chunked = |path: &'static str| move || Call::new(Method::POST, path).chunks(["", "abc", "def"]);

    for path in ["/optional/valid-upload", "/valid-upload"] {
        apps.fails(long(path), StatusCode::UNPROCESSABLE_ENTITY, "Invalid|Upload|1").await;
        apps.fails(long_chunked(path), StatusCode::UNPROCESSABLE_ENTITY, "Invalid|Upload|1").await;
    }
    apps.fails(|| Call::new(Method::POST, "/valid-upload"), StatusCode::UNPROCESSABLE_ENTITY, "Invalid|Upload|1").await;
    apps.fails(no_frames("/valid-upload"), StatusCode::UNPROCESSABLE_ENTITY, "Invalid|Upload|1").await;
    apps.succeeds(|| Call::new(Method::POST, "/valid-upload").body("abcd"), "b\"abcd\"").await;
    apps.stop().await;
}

/// A bare `Json` or `Form` reads the whole body before its handler runs and fails an empty body
/// `Missing` before it reads the media type, so a body of unknown length that turns out empty
/// answers as one of `Content-Length: 0` does.
#[tokio::test]
async fn a_bare_json_or_form_fails_an_empty_body_missing_before_the_media_type() {
    let apps = Apps::start().await;

    for path in ["/json", "/form"] {
        apps.fails(move || Call::new(Method::POST, path).header("content-type", "text/plain"), BAD, "Missing|body").await;
        apps.fails(move || Call::new(Method::POST, path).header("content-type", "text/plain").chunks(Vec::<&str>::new()), BAD, "Missing|body").await;
        apps.fails(move || Call::new(Method::POST, path).chunks([""]), BAD, "Missing|body").await;
    }
    apps.stop().await;
}

/// A body with bytes gets the media-type check before any check of its content, its size
/// included, whether its length is declared or learned by reading.
#[tokio::test]
async fn a_body_with_bytes_is_checked_for_its_media_type_before_its_size() {
    let apps = Apps::start().await;
    let known = |content_type: &'static str| move || Call::new(Method::POST, "/json-small").header("content-type", content_type).body("[1,2,3,4,5,6]");
    let unknown = |content_type: &'static str| move || Call::new(Method::POST, "/json-small").header("content-type", content_type).chunks(["[1,2,3,4,5,6]"]);

    apps.fails(known("text/plain"), StatusCode::UNSUPPORTED_MEDIA_TYPE, "UnsupportedMediaType|body|application/json").await;
    apps.fails(unknown("text/plain"), StatusCode::UNSUPPORTED_MEDIA_TYPE, "UnsupportedMediaType|body|application/json").await;
    apps.fails(known("application/json"), StatusCode::PAYLOAD_TOO_LARGE, "TooLarge|body|8").await;
    apps.fails(unknown("application/json"), StatusCode::PAYLOAD_TOO_LARGE, "TooLarge|body|8").await;
    apps.succeeds(|| Call::new(Method::POST, "/json-small").header("content-type", "application/json").chunks(["", "[1,", "2]"]), "[1,2]").await;
    apps.stop().await;
}

/// The first frame read to learn whether the body is empty reaches the handler: an empty frame
/// before it is skipped, and the frames after it follow in order.
#[tokio::test]
async fn the_frame_read_to_find_the_body_s_first_byte_is_handed_on_with_the_rest() {
    let apps = Apps::start().await;

    apps.succeeds(|| Call::new(Method::POST, "/optional/form").header("content-type", "application/x-www-form-urlencoded").chunks(["", "user=a", "", "nn&pw=x"]), "ann").await;
    apps.succeeds(|| Call::new(Method::POST, "/json-small").header("content-type", "application/json").chunks(["", "[1,", "", "2]"]), "[1,2]").await;
    apps.stop().await;
}
