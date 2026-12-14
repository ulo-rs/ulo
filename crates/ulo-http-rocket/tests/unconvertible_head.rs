//! A request whose head does not convert to `http` 1's types is answered with the app's 400
//! problem document, not rocket's catcher. A fairing adding a header whose value holds LF produces
//! such a head from any request.

use std::sync::Mutex;
use std::time::Duration;

use rocket::fairing::AdHoc;
use rocket::http::Header;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use ulo::{App, Module, ModuleDef, ModuleIdentity, Signal, controller, handlers};
use ulo_http_rocket::{Embedded, routes};
use ulo_runtime_tokio::Tokio;

#[controller]
struct Api;

#[handlers]
impl Api {
    #[ulo_http::get("/ok")]
    fn ok(&self) -> &'static str {
        "ok"
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Api>();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_header_value_holding_lf_is_answered_with_the_apps_400() {
    let server = Embedded::new();
    let embedded = server.handle();
    let app = App::builder(Root)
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
    let figment = rocket::Config::figment().merge(("address", "127.0.0.1")).merge(("port", 0)).merge(("log_level", "off"));
    let (bound, port) = oneshot::channel::<u16>();
    let bound = Mutex::new(Some(bound));
    let host = rocket::custom(figment)
        .attach(AdHoc::on_liftoff("bound port", move |rocket| {
            let port = rocket.config().port;
            Box::pin(async move {
                if let Some(bound) = bound.lock().ok().and_then(|mut bound| bound.take()) {
                    let _ = bound.send(port);
                }
            })
        }))
        .attach(AdHoc::on_request("header with LF", |request, _| {
            Box::pin(async move { request.add_header(Header::new("x-folded", "a\nb")) })
        }))
        .mount("/", routes(&embedded));
    let serving = {
        let embedded = embedded.clone();
        tokio::spawn(async move { ulo_http_rocket::run(app, &embedded, host, std::future::pending::<Signal>()).await })
    };
    let port = port.await.expect("rocket lifts off");
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.expect("connects");
    stream.write_all(b"GET /ok HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").await.expect("writes");
    let mut read = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut read)).await;
    serving.abort();
    let answer = String::from_utf8_lossy(&read).into_owned();
    assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
    assert!(answer.to_ascii_lowercase().contains("content-type: application/problem+json"), "{answer}");
    assert!(answer.contains("the request head holds a method, target or header that is not valid HTTP"), "{answer}");
}
