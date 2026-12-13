//! A response body that fails: one of known length, collected before rocket writes it, is answered
//! with the app's 500 problem document in its place; a streamed one that fails after a frame has
//! gone out ends without the last chunk, so the client cannot read it as complete.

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

/// A body of unknown length yielding `first`, then an error.
struct FailsAfterFirst {
    sent: bool,
}

impl http_body::Body for FailsAfterFirst {
    type Data = Bytes;
    type Error = ulo::BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if self.sent {
            return Poll::Ready(Some(Err("the second frame failed".into())));
        }
        self.sent = true;
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b"first")))))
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

    #[ulo_http::post("/fail-streamed")]
    fn fail_streamed(&self) -> Response {
        Response::new(HttpBody::new(FailsAfterFirst { sent: false }))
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

/// What the server writes for `request` on one connection, read until it ends the connection or two
/// seconds pass.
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
    stream.write_all(request.as_bytes()).await.expect("writes");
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
async fn a_failed_body_answers_500() {
    let answer = answers("POST /fail HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 500"), "{answer}");
    assert!(answer.to_ascii_lowercase().contains("content-type: application/problem+json"), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_streamed_body_failing_midway_ends_without_its_last_chunk() {
    let answer = answers("POST /fail-streamed HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.to_ascii_lowercase().contains("transfer-encoding: chunked"), "{answer}");
    assert!(answer.contains("5\r\nfirst\r\n"), "the frame before the failure went out: {answer:?}");
    assert!(!answer.contains("0\r\n\r\n"), "the failed stream ended with its last chunk, as if complete: {answer:?}");
}
