//! A response body of known length that fails while collected is answered with the app's 500
//! problem document, and a request carrying `Transfer-Encoding` still has its connection closed
//! after that answer: the request pipelined behind it is not read.

use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body::{Frame, SizeHint};
use rocket::fairing::AdHoc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use ulo::{App, Module, ModuleDef, ModuleIdentity, Signal, controller, handlers};
use ulo_http::{HttpBody, Response};
use ulo_http_rocket::{Embedded, routes};
use ulo_runtime_tokio::Tokio;

/// A body declaring five bytes whose first frame is an error.
struct Failing;

impl http_body::Body for Failing {
    type Data = Bytes;
    type Error = ulo::BoxError;

    fn poll_frame(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        Poll::Ready(Some(Err("the first frame failed".into())))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(5)
    }
}

#[controller]
struct Bodies;

#[handlers]
impl Bodies {
    #[ulo_http::post("/fail")]
    fn fail(&self) -> Response {
        Response::new(HttpBody::new(Failing))
    }

    #[ulo_http::get("/ok")]
    fn ok(&self) -> &'static str {
        "behind"
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Bodies>();
    }
}

/// What the server writes for `request` followed by a `GET /ok` on one connection, read until it
/// ends the connection or two seconds pass.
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
    stream.write_all(format!("{request}GET /ok HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes()).await.expect("writes");
    let mut read = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let mut buffer = [0u8; 4096];
        while let Ok(n @ 1..) = stream.read(&mut buffer).await {
            read.extend_from_slice(&buffer[..n]);
        }
    })
    .await;
    serving.abort();
    String::from_utf8_lossy(&read).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_body_answers_500_and_a_transfer_encoding_request_still_closes() {
    let answer = answers("POST /fail HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 500"), "{answer}");
    assert!(answer.to_ascii_lowercase().contains("connection: close"), "the 500 dropped `Connection: close`: {answer}");
    assert!(!answer.contains("behind"), "the request pipelined behind it was answered: {answer}");
}
