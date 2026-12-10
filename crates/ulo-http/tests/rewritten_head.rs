//! A path an unscoped pre-dispatch entry rewrites is the path the request has from routing on:
//! the seeded `Dep<RequestHead>` and `HttpCx::head` answer the one path routing matched, in the
//! handler, in an error handler answering a scoped entry's failure and in one answering a miss, and
//! a rewrite a scoped entry makes after routing reaches both, on a route and on a miss alike. The target as the app received it
//! stays readable as `received_uri`, and as the `ReceivedUri` in the request's extensions.

mod o1_support;

use std::sync::Arc;

use http::{HeaderValue, StatusCode};
use o1_support::{Call, Running, start};
use ulo::{AnyErrorHandler, BoxError, ErrorHandler, ModuleDef, controller, handlers};
use ulo_http::middleware::{Middleware, Next};
use ulo_http::{HeaderMap, Http, HttpBody, HttpCx, PreDispatch, ReceivedUri, Request, RequestHead, Response};

/// Unscoped: rewrites `/old/..` to `/new/..`, keeping the query, and records the `ReceivedUri` it
/// was handed in `x-received`.
struct Rewrite;

impl Middleware for Rewrite {
    async fn handle(&self, mut req: Request, next: Next<'_>) -> Result<Response, BoxError> {
        let received = req.head.extensions.get::<ReceivedUri>().map_or_else(|| "none".to_owned(), |received| received.0.to_string());
        req.head.headers.insert("x-received", HeaderValue::from_str(&received)?);
        if let Some(rest) = req.path().strip_prefix("/old/") {
            let rewritten = format!("/new/{rest}");
            req.set_path(&rewritten)?;
        }
        next.run(req).await
    }
}

/// Scoped to `/new/*`: fails a request carrying `x-fail`, and rewrites `/new/scoped`, a route, and
/// `/new/gone`, a miss, once more, after routing.
#[ulo::injectable]
struct Scoped;

impl Middleware for Scoped {
    async fn handle(&self, mut req: Request, next: Next<'_>) -> Result<Response, BoxError> {
        if req.headers().contains_key("x-fail") {
            return Err("refused by the scoped entry".into());
        }
        if req.path() == "/new/scoped" {
            req.set_path("/new/scoped-after")?;
        }
        if req.path() == "/new/gone" {
            req.set_path("/new/gone-after")?;
        }
        next.run(req).await
    }
}

/// `Dep<RequestHead>`'s path, `cx.head()`'s path and the received target, `|`-separated.
fn heads(cx: &HttpCx) -> String {
    let seeded = cx.exec().resolver().input::<RequestHead>().map_or_else(|error| format!("unseeded: {error}"), |head| head.path().to_owned());
    format!("{seeded}|{}|{}", cx.head().path(), cx.received_uri())
}

#[controller]
struct Pages;

#[handlers]
impl Pages {
    #[ulo_http::get("/new/plain")]
    fn plain(&self, cx: HttpCx, headers: HeaderMap) -> String {
        let received = headers.get("x-received").and_then(|value| value.to_str().ok()).unwrap_or("-");
        format!("{}|mw:{received}", heads(&cx))
    }

    #[ulo_http::get("/new/scoped")]
    fn scoped(&self, cx: HttpCx) -> String {
        heads(&cx)
    }
}

/// Answers every error with the heads its context reads.
struct Heads;

impl ErrorHandler<Http> for Heads {
    async fn handle(&self, _err: BoxError, cx: &HttpCx) -> Result<Response, BoxError> {
        Ok(Response::new(HttpBody::from(heads(cx))))
    }
}

fn register(m: &mut ModuleDef<'_>) {
    m.controller::<Pages>();
    let heads: Arc<AnyErrorHandler<Http>> = Arc::new(Heads);
    m.enhancer::<AnyErrorHandler<Http>>().value(heads);
    m.provide::<Scoped>();
    m.meta::<PreDispatch>().apply_value(Rewrite).apply_for::<Scoped>(["/new/*"]);
}

async fn app() -> Running {
    start(register).await
}

#[tokio::test]
async fn a_handler_s_seeded_head_and_context_head_both_hold_the_path_routing_matched() {
    let app = app().await;

    let reply = app.send(Call::get("/old/plain?q=1")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "/new/plain|/new/plain|/old/plain?q=1|mw:/old/plain?q=1".to_owned()));
    let untouched = app.send(Call::get("/new/plain")).await;
    assert_eq!(untouched.text(), "/new/plain|/new/plain|/new/plain|mw:/new/plain");
    app.stop().await;
}

#[tokio::test]
async fn a_rewrite_a_scoped_entry_makes_after_routing_reaches_the_seeded_head_and_the_context_alike() {
    let app = app().await;

    let reply = app.send(Call::get("/old/scoped")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "/new/scoped-after|/new/scoped-after|/old/scoped".to_owned()));
    app.stop().await;
}

#[tokio::test]
async fn an_error_handler_answering_a_scoped_entry_s_failure_reads_the_path_routing_matched() {
    let app = app().await;

    let reply = app.send(Call::get("/old/plain").header("x-fail", "1")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "/new/plain|/new/plain|/old/plain".to_owned()));
    app.stop().await;
}

#[tokio::test]
async fn an_error_handler_answering_a_rewritten_miss_reads_the_rewritten_path() {
    let app = app().await;

    let reply = app.send(Call::get("/old/missing")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "/new/missing|/new/missing|/old/missing".to_owned()));
    app.stop().await;
}

#[tokio::test]
async fn an_error_handler_answering_a_miss_reads_the_path_a_scoped_entry_rewrote_after_routing() {
    let app = app().await;

    let reply = app.send(Call::get("/old/gone")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "/new/gone-after|/new/gone-after|/old/gone".to_owned()));
    app.stop().await;
}
