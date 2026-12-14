//! `Service::refuse_head`, what an adapter answers for a request head it cannot convert into the
//! app's `Request`: the app's 400 problem document, offered to no error handler, while the app
//! listens; the 503s `respond` gives before `listen()` and after `close`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use http_body_util::BodyExt;
use ulo::{AnyErrorHandler, App, BoxError, ErrorHandler, Module, ModuleDef, ModuleIdentity, Signal, controller, handlers};
use ulo_http::embed::{Embed, EmbedLimits, Embedded, Service};
use ulo_http::{ConnInfo, Http, HttpBody, HttpCx, Request, Response, Routing};
use ulo_runtime_tokio::Tokio;

struct Host;

impl Embed for Host {
    const NAME: &'static str = "refusing";

    type HostRequest<'r> = http::request::Parts;

    fn limits() -> EmbedLimits {
        EmbedLimits::NONE
    }
}

#[controller]
struct Api;

#[handlers]
impl Api {
    #[ulo_http::get("/known")]
    fn known(&self) -> &'static str {
        "known"
    }
}

/// Claims every error as a 200, counting each one it is offered.
struct ClaimAll(Arc<AtomicUsize>);

impl ErrorHandler<Http> for ClaimAll {
    async fn handle(&self, _err: BoxError, _cx: &HttpCx) -> Result<Response, BoxError> {
        self.0.fetch_add(1, Ordering::AcqRel);
        Ok(Response::new(HttpBody::from("claimed")))
    }
}

struct Root(Arc<AtomicUsize>);

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Api>();
        let claim: Arc<AnyErrorHandler<Http>> = Arc::new(ClaimAll(Arc::clone(&self.0)));
        m.enhancer::<AnyErrorHandler<Http>>().value(claim);
    }
}

async fn get(service: &Service<Host>, path: &str) -> Response {
    let (head, ()) = http::Request::get(path).body(()).expect("a request").into_parts();
    let req = Request { head: head.clone(), body: HttpBody::from(""), conn: ConnInfo::new(http::Version::HTTP_11), upgrade: None };
    service.respond(&head, req).await
}

async fn body(response: Response) -> String {
    let bytes = response.into_body().collect().await.expect("the body reads").to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn an_unconvertible_head_is_the_apps_400_offered_to_no_error_handler() {
    let offered = Arc::new(AtomicUsize::new(0));
    let server = Embedded::<Host>::new();
    let handle = server.handle();
    let _app = App::builder(Root(Arc::clone(&offered)))
        .runtime(Tokio::current())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects")
        .bind(server)
        .listen()
        .await
        .expect("the app listens");
    let service = handle.service();

    let miss = get(&service, "/unknown").await;
    assert_eq!((miss.status(), offered.load(Ordering::Acquire)), (http::StatusCode::OK, 1), "the error handler claims a miss");

    let refused = service.refuse_head();
    assert_eq!(refused.status(), 400);
    assert_eq!(refused.headers().get("content-type").map(|v| v.as_bytes()), Some(&b"application/problem+json"[..]));
    assert!(matches!(refused.extensions().get::<Routing>(), Some(Routing::Unrouted)), "the refusal is not marked unrouted");
    let text = body(refused).await;
    assert!(text.contains("the request head holds a method, target or header that is not valid HTTP"), "{text}");
    assert_eq!(offered.load(Ordering::Acquire), 1, "the refusal was offered to the error handler");
}

#[tokio::test]
async fn an_unconvertible_head_is_answered_503_before_listen_and_after_close() {
    let server = Embedded::<Host>::new();
    let handle = server.handle();
    let connected = App::builder(Root(Arc::new(AtomicUsize::new(0))))
        .runtime(Tokio::current())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects");

    let early = handle.service().refuse_head();
    assert_eq!(early.status(), 503);
    assert!(body(early).await.contains("not yet listening"));

    let app = connected.bind(server).listen().await.expect("the app listens");
    app.handle().close(Signal::new("test")).await.expect("the app closes");
    let late = handle.service().refuse_head();
    assert_eq!(late.status(), 503);
    assert_eq!(late.headers().get("connection").map(|v| v.as_bytes()), Some(&b"close"[..]));
}
