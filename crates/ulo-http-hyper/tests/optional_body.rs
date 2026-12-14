//! An empty body is absent to `Option<Bytes>` and `Option<BodyStream>` over the wire, however it is
//! framed: an HTTP/1.1 chunked body of no chunks, and an HTTP/2 stream ending with its HEADERS, with
//! an empty DATA frame, or with trailers. A body with bytes is `Some` and reaches the handler whole,
//! the frame `Option<BodyStream>` read to tell the two apart first. A bare `BodyStream` reads none
//! of the body before its handler runs, so an HTTP/2 request whose HEADERS leave the stream open and
//! whose DATA has not been sent is answered.
//!
//! The HTTP/1.1 client is raw over a socket and reads until the server closes the connection; the
//! HTTP/2 client is `h2` over cleartext, which sends each frame as written.

use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use ulo::{App, AppHandle, BoxError, Module, ModuleDef, ModuleIdentity, Signal, controller, handlers};
use ulo_http::{BodyStream, Bytes, HeaderMap};

/// The longest any one exchange below lasts before it fails the test. A passing exchange ends as
/// soon as the server answers; only a server that never answers meets it.
const PATIENCE: Duration = Duration::from_secs(5);

#[controller]
struct Bodies;

#[handlers]
impl Bodies {
    #[ulo_http::post("/optional-bytes")]
    async fn optional_bytes(&self, body: Option<Bytes>) -> String {
        body.map_or_else(|| "none".to_owned(), |body| String::from_utf8_lossy(&body).into_owned())
    }

    #[ulo_http::post("/optional-stream")]
    async fn optional_stream(&self, body: Option<BodyStream>) -> Result<String, BoxError> {
        let Some(mut body) = body else { return Ok("none".to_owned()) };
        let mut read = Vec::new();
        while let Some(chunk) = body.next().await {
            read.extend_from_slice(&chunk?);
        }
        Ok(String::from_utf8_lossy(&read).into_owned())
    }

    /// Answers without reading the body.
    #[ulo_http::post("/stream")]
    async fn stream(&self, _body: BodyStream) -> &'static str {
        "ran"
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

struct Running {
    addr: std::net::SocketAddr,
    handle: AppHandle,
    serving: tokio::task::JoinHandle<()>,
}

impl Running {
    async fn start() -> Running {
        let app = App::builder(Root)
            .runtime(ulo_runtime_tokio::Tokio::current())
            .wire()
            .expect("the app wires")
            .connect()
            .await
            .expect("the app connects")
            .bind(ulo_http_hyper::Server::new("127.0.0.1:0").h2c(true))
            .listen()
            .await
            .expect("the app listens");
        let addr = app.addresses().first().map(|bound| bound.addr).expect("the app is bound");
        let handle = app.handle();
        let serving = tokio::spawn(async move {
            let _ = app.serve(std::future::pending::<Signal>()).await;
        });
        Running { addr, handle, serving }
    }

    /// `POST path` over HTTP/1.1 with a chunked body of `chunks`, each written and flushed apart,
    /// read until the server closes the connection: the status code and the body.
    async fn chunked(&self, path: &str, chunks: &[&str]) -> (u16, String) {
        let exchange = async {
            let mut socket = TcpStream::connect(self.addr).await.expect("the client connects");
            let head = format!("POST {path} HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
            socket.write_all(head.as_bytes()).await.expect("the head is written");
            for chunk in chunks {
                socket.write_all(format!("{:x}\r\n{chunk}\r\n", chunk.len()).as_bytes()).await.expect("a chunk is written");
                socket.flush().await.expect("a chunk is flushed");
            }
            socket.write_all(b"0\r\n\r\n").await.expect("the last chunk is written");
            let mut response = Vec::new();
            socket.read_to_end(&mut response).await.expect("the response is read");
            response
        };
        let response = tokio::time::timeout(PATIENCE, exchange).await.unwrap_or_else(|_| panic!("`POST {path}` was not answered within {PATIENCE:?}"));
        let response = String::from_utf8_lossy(&response).into_owned();
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        let status = head.split(' ').nth(1).and_then(|code| code.parse().ok()).unwrap_or_else(|| panic!("a status line: {head}"));
        (status, body.to_owned())
    }

    /// `POST path` over HTTP/2, its request stream ended as `end`: the status code and the body.
    async fn h2(&self, path: &str, end: H2End) -> (u16, String) {
        let exchange = async {
            let tcp = TcpStream::connect(self.addr).await.expect("the client connects");
            let (client, connection) = h2::client::handshake(tcp).await.expect("the HTTP/2 handshake");
            let connection = tokio::spawn(async move {
                let _ = connection.await;
            });
            let mut client = client.ready().await.expect("the connection is ready");
            let request = http::Request::post(format!("http://{}{path}", self.addr)).body(()).expect("a request");
            let ends_with_headers = matches!(end, H2End::Headers);
            let (response, mut stream) = client.send_request(request, ends_with_headers).expect("the stream opens");
            match end {
                H2End::Headers | H2End::Open => {}
                H2End::Data(frames) => {
                    let last = frames.len().saturating_sub(1);
                    if frames.is_empty() {
                        stream.send_data(Bytes::new(), true).expect("the empty DATA frame is sent");
                    }
                    for (n, frame) in frames.iter().enumerate() {
                        stream.send_data(Bytes::from_static(frame.as_bytes()), n == last).expect("a DATA frame is sent");
                    }
                }
                H2End::Trailers => stream.send_trailers(HeaderMap::new()).expect("the trailers are sent"),
            }
            let response = response.await.expect("the response head");
            let status = response.status().as_u16();
            let mut body = response.into_body();
            let mut read = Vec::new();
            while let Some(chunk) = body.data().await {
                let chunk = chunk.expect("a response DATA frame");
                let _ = body.flow_control().release_capacity(chunk.len());
                read.extend_from_slice(&chunk);
            }
            drop(stream);
            connection.abort();
            (status, String::from_utf8_lossy(&read).into_owned())
        };
        tokio::time::timeout(PATIENCE, exchange).await.unwrap_or_else(|_| panic!("`POST {path}` over HTTP/2 was not answered within {PATIENCE:?}"))
    }

    async fn stop(self) {
        let _ = self.handle.close(Signal::new("test")).await;
        let _ = self.serving.await;
    }
}

/// How an HTTP/2 request stream ends after its HEADERS.
enum H2End {
    /// END_STREAM on the HEADERS frame.
    Headers,
    /// These DATA frames, END_STREAM on the last; none is one empty DATA frame carrying it.
    Data(&'static [&'static str]),
    /// A trailers HEADERS frame and no DATA.
    Trailers,
    /// Not ended: no DATA and no END_STREAM while the response is awaited.
    Open,
}

/// Planted breaks: `Bytes` or `BodyStream` keeping the default `from_call_optional`, which reads
/// each empty body below as `Some` of nothing.
#[tokio::test]
async fn an_option_of_bytes_or_a_body_stream_is_none_for_an_empty_body_chunked_or_over_h2() {
    let app = Running::start().await;
    for path in ["/optional-bytes", "/optional-stream"] {
        assert_eq!(app.chunked(path, &[]).await, (200, "none".to_owned()), "{path}, HTTP/1.1 chunked with no chunks");
        assert_eq!(app.h2(path, H2End::Headers).await, (200, "none".to_owned()), "{path}, HTTP/2 ending with its HEADERS");
        assert_eq!(app.h2(path, H2End::Data(&[])).await, (200, "none".to_owned()), "{path}, HTTP/2 ending with an empty DATA frame");
        assert_eq!(app.h2(path, H2End::Data(&["", ""])).await, (200, "none".to_owned()), "{path}, HTTP/2 ending after two empty DATA frames");
        assert_eq!(app.h2(path, H2End::Trailers).await, (200, "none".to_owned()), "{path}, HTTP/2 ending with trailers");
    }
    app.stop().await;
}

/// Planted break: `Option<BodyStream>` dropping the frame it read to find the first byte rather
/// than handing it out first, which loses `hello ` and `ab`.
#[tokio::test]
async fn an_option_of_bytes_or_a_body_stream_is_some_of_the_whole_body_chunked_or_over_h2() {
    let app = Running::start().await;
    for path in ["/optional-bytes", "/optional-stream"] {
        assert_eq!(app.chunked(path, &["ab", "cd"]).await, (200, "abcd".to_owned()), "{path}, HTTP/1.1 chunked");
        assert_eq!(app.h2(path, H2End::Data(&["", "hello ", "", "world"])).await, (200, "hello world".to_owned()), "{path}, HTTP/2");
    }
    app.stop().await;
}

/// A bare `BodyStream` hands the body to its handler unread: an HTTP/2 request that has sent its
/// HEADERS and no DATA, its stream open, is answered.
///
/// Planted break: `BodyStream::from_call` reading the body up to its first byte, as
/// `Option<BodyStream>` does, which leaves this request unanswered until [`PATIENCE`] fails it.
#[tokio::test]
async fn a_bare_body_stream_runs_its_handler_before_any_of_the_body_arrives() {
    let app = Running::start().await;
    assert_eq!(app.h2("/stream", H2End::Open).await, (200, "ran".to_owned()), "HTTP/2 HEADERS with no DATA");
    app.stop().await;
}
