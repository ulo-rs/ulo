//! A handshake refused with `Connection: close` ends an HTTP/1.1 connection and an HTTP/1.0
//! `keep-alive` one, the request pipelined behind the refused one unanswered, the HTTP/1.0 answer
//! here carrying `Connection: close, keep-alive`. The refusal is `GatewayTable`'s; rocket 0.5
//! builds hyper's response with no version and keeps no request's.

use std::sync::Mutex;
use std::time::Duration;

use rocket::fairing::AdHoc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use ulo::{App, Module, ModuleDef, ModuleIdentity, Signal, controller, handlers};
use ulo_http_rocket::{Embedded, routes};
use ulo_runtime_tokio::Tokio;
use ulo_ws::WsModule;

#[controller]
struct Echo;

#[handlers]
#[ulo_ws::gateway(path = "/echo", port = http)]
impl Echo {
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
        m.import(WsModule::for_root());
        m.controller::<Echo>();
    }
}

/// What the server answers to `request` followed by a `GET /echo` of HTTP/1.1 on one connection,
/// read until it ends the connection or two seconds pass.
async fn answers(request: &str) -> String {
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
        .mount("/", routes(&embedded));
    let serving = {
        let embedded = embedded.clone();
        tokio::spawn(async move { ulo_http_rocket::run(app, &embedded, host, std::future::pending::<Signal>()).await })
    };
    let port = port.await.expect("rocket lifts off");
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.expect("connects");
    let behind = format!("GET /echo HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    stream.write_all(format!("{request}{behind}").as_bytes()).await.expect("writes");
    let mut read = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let mut chunk = [0u8; 1024];
        while let Ok(n @ 1..) = stream.read(&mut chunk).await {
            read.extend_from_slice(&chunk[..n]);
        }
    })
    .await;
    serving.abort();
    String::from_utf8_lossy(&read).into_owned()
}

fn status_lines(answer: &str) -> usize {
    answer
        .match_indices("HTTP/1.")
        .filter(|(at, _)| answer.as_bytes().get(at + 9..at + 12).is_some_and(|code| code.iter().all(u8::is_ascii_digit)))
        .count()
}

/// The refusal as HTTP/1.1 closes the connection: hyper writes the `Connection: close` the app's
/// response carries.
#[tokio::test(flavor = "multi_thread")]
async fn http_1_1_refusal_closes_the_connection() {
    let request = "GET /echo HTTP/1.1\r\nHost: a\r\nHost: b\r\nUpgrade: websocket\r\n\r\n";
    let answer = answers(request).await;
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer:?}");
    assert_eq!(status_lines(&answer), 1, "the request behind the refused one was answered: {answer:?}");
}

/// The limit the crate docs state: hyper adds `keep-alive` to the `close` of a response that
/// carries no version, and closes the connection on the `close`.
#[tokio::test(flavor = "multi_thread")]
async fn http_1_0_keep_alive_refusal_announces_keep_alive_and_closes() {
    let request = "GET /echo HTTP/1.0\r\nHost: a\r\nHost: b\r\nConnection: keep-alive\r\nUpgrade: websocket\r\n\r\n";
    let answer = answers(request).await;
    assert!(answer.contains(" 400 "), "{answer:?}");
    assert!(answer.to_ascii_lowercase().contains("connection: close, keep-alive"), "hyper adds `keep-alive` beside the `close`: {answer:?}");
    assert_eq!(status_lines(&answer), 1, "the request behind the refused one was answered: {answer:?}");
}
