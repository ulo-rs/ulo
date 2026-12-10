//! The body limit holds every read of the request body, not only the body extractors': a guard
//! taking it through `HttpCx::take_body`, an unscoped or a scoped pre-dispatch entry reading
//! `Request::body`, an upgrade handler and an error handler answering a miss. Before routing the
//! body is read under the largest limit any route declares, the server's when that is larger, and
//! from routing on under the route's own, the server's on a miss. A read past the limit ends with
//! `ExtractError::TooLarge`, which answers 413 when it is returned.
//!
//! The server's `max_body` is 16 bytes, `/small` takes it and `/large` declares 64.

mod o1_support;

use std::borrow::Cow;
use std::sync::Arc;

use http::{HeaderValue, Method, StatusCode};
use http_body_util::BodyExt;
use o1_support::{Call, Running, start_with_max_body};
use ulo::{AnyErrorHandler, BoxError, BoxFuture, ErrorHandler, Guard, ModuleDef, controller, handlers};
use ulo_http::middleware::{Middleware, Next};
use ulo_http::{HeaderMap, Http, HttpBody, HttpCx, MaxBody, PreDispatch, Request, Response, UpgradeHandler, Upgrades};
use ulo_transport::ExtractError;

const SERVER_LIMIT: u64 = 16;

/// Reads the whole body through `take_body` and records its length for the handler; a failed read
/// is returned.
struct Collects;

impl Guard<Http> for Collects {
    async fn can_activate(&self, cx: &HttpCx) -> Result<bool, BoxError> {
        let body = cx.take_body().ok_or("no body to take")?;
        let read = body.collect().await?.to_bytes().len();
        cx.response_headers().insert("x-read", HeaderValue::from(read));
        Ok(true)
    }
}

/// Reads `req.body` whole when the request carries `x-read-in-middleware`, and hands on a body
/// rebuilt from what it read, its length in `x-read`; a failed read is returned.
struct ReadsBody;

impl Middleware for ReadsBody {
    async fn handle(&self, mut req: Request, next: Next<'_>) -> Result<Response, BoxError> {
        if req.headers().contains_key("x-read-in-middleware") {
            let bytes = std::mem::take(&mut req.body).collect().await?.to_bytes();
            req.head.headers.insert("x-read", HeaderValue::from(bytes.len()));
            req.body = HttpBody::from(bytes);
        }
        next.run(req).await
    }
}

/// Reads the first frame of `req.body` when the request carries `x-peek`, recording its length
/// in `x-read`, and hands on the same body with the rest unread.
struct Peeks;

impl Middleware for Peeks {
    async fn handle(&self, mut req: Request, next: Next<'_>) -> Result<Response, BoxError> {
        if req.headers().contains_key("x-peek") {
            let first = req.body.frame().await.transpose()?;
            let read = first.and_then(|frame| frame.into_data().ok()).map_or(0, |data| data.len());
            req.head.headers.insert("x-read", HeaderValue::from(read));
        }
        next.run(req).await
    }
}

/// Reads the body frame by frame through `take_body`, recording in `x-read` the bytes it was
/// handed before the read failed, and admits.
struct Counts;

impl Guard<Http> for Counts {
    async fn can_activate(&self, cx: &HttpCx) -> Result<bool, BoxError> {
        let mut body = cx.take_body().ok_or("no body to take")?;
        let mut read = 0;
        while let Some(Ok(frame)) = body.frame().await {
            read += frame.into_data().map_or(0, |data| data.len());
        }
        cx.response_headers().insert("x-read", HeaderValue::from(read));
        Ok(true)
    }
}

#[controller]
struct Uploads;

#[handlers]
impl Uploads {
    /// Reads no body itself.
    #[ulo_http::post("/large")]
    #[meta(MaxBody(64))]
    fn large(&self, headers: HeaderMap) -> String {
        read_header(&headers)
    }

    #[ulo_http::post("/small")]
    fn small(&self, headers: HeaderMap) -> String {
        read_header(&headers)
    }

    #[ulo_http::post("/small/guarded")]
    #[guards(value = Collects)]
    fn guarded(&self) -> &'static str {
        "admitted"
    }

    #[ulo_http::post("/small/counted")]
    #[guards(value = Counts)]
    fn counted(&self) -> &'static str {
        "admitted"
    }
}

fn read_header(headers: &HeaderMap) -> String {
    headers.get("x-read").and_then(|value| value.to_str().ok()).unwrap_or("unread").to_owned()
}

/// On a miss, reads the body through `take_body` and answers its length, or the read's error. Any
/// other error, a pre-dispatch entry's among them, whose context holds no body, passes on.
struct MissReads;

impl ErrorHandler<Http> for MissReads {
    async fn handle(&self, err: BoxError, cx: &HttpCx) -> Result<Response, BoxError> {
        if cx.route().is_some() {
            return Err(err);
        }
        let Some(body) = cx.take_body() else { return Err(err) };
        let read = body.collect().await?.to_bytes().len();
        Ok(Response::new(HttpBody::from(read.to_string())))
    }
}

/// Reads the body of the upgrade request it is handed and answers its length, or 413 naming the
/// limit when the read ends with `TooLarge`.
struct ReadsUpgrade;

impl UpgradeHandler for ReadsUpgrade {
    fn paths(&self, _app: &ulo::AppHandle) -> Vec<Cow<'static, str>> {
        vec!["/socket".into()]
    }

    fn upgrade(&self, req: Request) -> BoxFuture<'static, Response> {
        Box::pin(async move {
            match req.body.collect().await {
                Ok(read) => Response::new(HttpBody::from(read.to_bytes().len().to_string())),
                Err(error) => {
                    let mut refused = Response::new(HttpBody::from(describe(&error)));
                    *refused.status_mut() = StatusCode::PAYLOAD_TOO_LARGE;
                    refused
                }
            }
        })
    }
}

fn describe(error: &BoxError) -> String {
    match error.downcast_ref::<ExtractError>() {
        Some(ExtractError::TooLarge { param, limit, .. }) => format!("TooLarge|{param}|{limit}"),
        _ => format!("other: {error}"),
    }
}

fn register(m: &mut ModuleDef<'_>) {
    m.controller::<Uploads>();
    m.meta::<Upgrades>().register(ReadsUpgrade);
    let reads: Arc<AnyErrorHandler<Http>> = Arc::new(MissReads);
    m.enhancer::<AnyErrorHandler<Http>>().value(reads);
    m.meta::<PreDispatch>().apply_value(ReadsBody).apply_value(Peeks).apply_for::<ScopedReads>(["/small/scoped"]);
}

/// Scoped to `/small/scoped`: reads the body there, after routing.
#[ulo::injectable]
struct ScopedReads;

impl Middleware for ScopedReads {
    async fn handle(&self, mut req: Request, next: Next<'_>) -> Result<Response, BoxError> {
        let bytes = std::mem::take(&mut req.body).collect().await?.to_bytes();
        req.head.headers.insert("x-read", HeaderValue::from(bytes.len()));
        next.run(req).await
    }
}

/// Scoped to `/small/expanded`: hands on a body of 40 bytes in place of the one received, as a
/// decompressing entry does.
#[ulo::injectable]
struct Expands;

impl Middleware for Expands {
    async fn handle(&self, mut req: Request, next: Next<'_>) -> Result<Response, BoxError> {
        req.body = HttpBody::from(bytes(40));
        next.run(req).await
    }
}

#[handlers]
impl ScopedRoute {
    #[ulo_http::post("/small/scoped")]
    fn scoped(&self, headers: HeaderMap) -> String {
        read_header(&headers)
    }

    #[ulo_http::post("/small/expanded")]
    #[guards(value = Collects)]
    fn expanded(&self) -> &'static str {
        "admitted"
    }
}

#[controller]
struct ScopedRoute;

fn registered(m: &mut ModuleDef<'_>) {
    register(m);
    m.controller::<ScopedRoute>();
    m.provide::<ScopedReads>();
    m.provide::<Expands>();
    m.meta::<PreDispatch>().apply_for::<Expands>(["/small/expanded"]);
}

async fn app() -> Running {
    start_with_max_body(registered, SERVER_LIMIT).await
}

fn bytes(n: usize) -> Vec<u8> {
    vec![b'x'; n]
}

fn post(path: &str, n: usize) -> Call {
    Call::new(Method::POST, path).body(bytes(n))
}

#[tokio::test]
async fn an_unscoped_entry_reads_under_the_largest_route_limit_when_it_passes_the_server_s() {
    let app = app().await;

    let within = app.send(post("/large", 40).header("x-read-in-middleware", "1")).await;
    assert_eq!((within.status, within.text()), (StatusCode::OK, "40".to_owned()), "a body over the server's 16 and under the route's 64 is read before routing");
    let over = app.send(post("/large", 100).header("x-read-in-middleware", "1")).await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE, "a body over every limit ends the middleware's read: {}", over.text());
    app.stop().await;
}

#[tokio::test]
async fn an_unscoped_entry_s_read_of_a_body_of_no_known_length_ends_at_the_frame_past_the_ceiling() {
    let app = app().await;
    let frames = |frames: Vec<Vec<u8>>| Call::new(Method::POST, "/large").header("x-read-in-middleware", "1").chunks(frames);

    let within = app.send(frames(vec![bytes(30), bytes(30)])).await;
    assert_eq!((within.status, within.text()), (StatusCode::OK, "60".to_owned()));
    let over = app.send(frames(vec![bytes(30), bytes(30), bytes(30)])).await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", over.text());
    app.stop().await;
}

#[tokio::test]
async fn a_guard_taking_the_body_reads_under_the_route_s_limit_not_the_ceiling() {
    let app = app().await;

    let within = app.send(post("/small/guarded", 16)).await;
    assert_eq!((within.status, within.text(), within.header("x-read")), (StatusCode::OK, "admitted".to_owned(), Some("16")));
    let over = app.send(post("/small/guarded", 40)).await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE, "a 40-byte body is under the ceiling of 64 and over the route's 16: {}", over.text());
    assert_eq!(over.json()["detail"], ExtractError::too_large("body", SERVER_LIMIT).to_string());

    let chunked = app.send(Call::new(Method::POST, "/small/guarded").chunks([bytes(10), bytes(10)])).await;
    assert_eq!(chunked.status, StatusCode::PAYLOAD_TOO_LARGE, "a body of no known length ends at the frame past the limit: {}", chunked.text());
    app.stop().await;
}

/// A body a middleware rebuilt before routing is held to the route's limit from routing on as the
/// body it replaced.
#[tokio::test]
async fn a_body_an_unscoped_entry_rebuilt_is_held_to_the_route_s_limit_after_routing() {
    let app = app().await;

    let reply = app.send(post("/small/guarded", 40).header("x-read-in-middleware", "1")).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", reply.text());
    app.stop().await;
}

#[tokio::test]
async fn a_scoped_entry_reads_under_the_route_s_limit() {
    let app = app().await;

    let within = app.send(post("/small/scoped", 16)).await;
    assert_eq!((within.status, within.text()), (StatusCode::OK, "16".to_owned()));
    let over = app.send(post("/small/scoped", 40)).await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", over.text());
    app.stop().await;
}

/// The route's limit counts the bytes an unscoped entry read before routing: 30 read there pass
/// the route's 16 with nothing left to read, and 10 there and 10 after pass it together.
#[tokio::test]
async fn the_route_s_limit_counts_what_an_unscoped_entry_read_before_routing() {
    let app = app().await;
    let peeked = |frames: Vec<Vec<u8>>| Call::new(Method::POST, "/small/guarded").header("x-peek", "1").chunks(frames);

    let before = app.send(peeked(vec![bytes(30)])).await;
    assert_eq!(before.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", before.text());
    let across = app.send(peeked(vec![bytes(10), bytes(10)])).await;
    assert_eq!(across.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", across.text());
    let within = app.send(peeked(vec![bytes(10), bytes(6)])).await;
    assert_eq!((within.status, within.header("x-read")), (StatusCode::OK, Some("6")), "the guard reads what the entry left");
    app.stop().await;
}

/// The frame that takes the count past the limit is refused, not handed over: a reader never
/// holds more than the limit's bytes.
#[tokio::test]
async fn the_frame_that_passes_the_limit_is_never_handed_over() {
    let app = app().await;

    let reply = app.send(Call::new(Method::POST, "/small/counted").chunks([bytes(10), bytes(10), bytes(10)])).await;
    assert_eq!((reply.status, reply.header("x-read")), (StatusCode::OK, Some("10")));
    app.stop().await;
}

/// A body a scoped entry replaced after routing is held to the route's limit as the one it
/// replaced.
#[tokio::test]
async fn a_body_a_scoped_entry_replaced_is_held_to_the_route_s_limit() {
    let app = app().await;

    let reply = app.send(post("/small/expanded", 4)).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE, "the guard read {:?} bytes", reply.header("x-read"));
    app.stop().await;
}

#[tokio::test]
async fn an_error_handler_answering_a_miss_reads_under_the_server_s_limit() {
    let app = app().await;

    let within = app.send(post("/nowhere", 16)).await;
    assert_eq!((within.status, within.text()), (StatusCode::OK, "16".to_owned()));
    let over = app.send(post("/nowhere", 40)).await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE, "a miss is held to the server's 16, not the ceiling of 64: {}", over.text());
    app.stop().await;
}

#[tokio::test]
async fn an_upgrade_handler_reads_under_the_server_s_limit() {
    let app = app().await;
    let upgrade = |n: usize| post("/socket", n).header("upgrade", "probe").header("connection", "upgrade");

    let within = app.send(upgrade(16)).await;
    assert_eq!((within.status, within.text()), (StatusCode::OK, "16".to_owned()));
    let over = app.send(upgrade(40)).await;
    assert_eq!((over.status, over.text()), (StatusCode::PAYLOAD_TOO_LARGE, format!("TooLarge|body|{SERVER_LIMIT}")));
    app.stop().await;
}
