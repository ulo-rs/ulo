//! An empty body is absent to `Option<Bytes>`, `Option<BodyStream>` and `Option<Multipart>` over
//! the wire, however it is framed: an HTTP/1.1 chunked body of no chunks, and an HTTP/2 stream
//! ending with its HEADERS, with an empty DATA frame, or with trailers. A body with bytes is `Some`
//! and reaches the handler whole, the frame the `Option` read to tell the two apart first. A bare
//! `BodyStream` or `Multipart` reads none of the body before its handler runs, so an HTTP/2 request
//! whose HEADERS leave the stream open and whose DATA has not been sent is answered, and an empty
//! body reaches a bare `Multipart`'s handler and fails its first `next_field`.
//!
//! The HTTP/1.1 client is raw over a socket and reads until the server closes the connection; the
//! HTTP/2 client is `h2` over cleartext, which sends each frame as written.

use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use ulo::{App, AppHandle, BoxError, Module, ModuleDef, ModuleIdentity, Signal, controller, handlers};
use ulo_http::multipart::Error as MultipartError;
use ulo_http::{BodyStream, Bytes, Form, HeaderMap, Json, Multipart};

/// The longest any one exchange below lasts before it fails the test. A passing exchange ends as
/// soon as the server answers; only a server that never answers meets it.
const PATIENCE: Duration = Duration::from_secs(5);

const MULTIPART: &str = "multipart/form-data; boundary=XB";

/// A two-part form, split inside its first part's headers.
const FORM_HEAD: &str = "--XB\r\nContent-Disposition: form-data; ";
const FORM_REST: &str = "name=\"title\"\r\n\r\nHello\r\n--XB\r\nContent-Disposition: form-data; name=\"doc\"\r\n\r\ncontents\r\n--XB--\r\n";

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

    /// Answers without reading the body.
    #[ulo_http::post("/multipart")]
    async fn multipart(&self, _parts: Multipart) -> &'static str {
        "ran"
    }

    /// Reads the parts, propagating a read error.
    #[ulo_http::post("/multipart-through")]
    async fn multipart_through(&self, mut parts: Multipart) -> Result<String, MultipartError> {
        let mut seen = Vec::new();
        while let Some(field) = parts.next_field().await? {
            seen.push(field.text().await?);
        }
        Ok(seen.join(";"))
    }

    #[ulo_http::post("/optional-json")]
    async fn optional_json(&self, body: Option<Json<serde_json::Value>>) -> &'static str {
        if body.is_some() { "some" } else { "none" }
    }

    #[ulo_http::post("/optional-form")]
    async fn optional_form(&self, body: Option<Form<std::collections::HashMap<String, String>>>) -> &'static str {
        if body.is_some() { "some" } else { "none" }
    }

    /// Answers `none`, or `some|` and the parts' text joined by `;`, or the read error that ended
    /// the parts.
    #[ulo_http::post("/optional-multipart")]
    async fn optional_multipart(&self, parts: Option<Multipart>) -> String {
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
        self.chunked_as(path, None, chunks).await
    }

    /// [`chunked`](Self::chunked), with `content_type` as the request's `Content-Type`.
    async fn chunked_as(&self, path: &str, content_type: Option<&str>, chunks: &[&str]) -> (u16, String) {
        let exchange = async {
            let mut socket = TcpStream::connect(self.addr).await.expect("the client connects");
            let typed = content_type.map(|value| format!("Content-Type: {value}\r\n")).unwrap_or_default();
            let head = format!("POST {path} HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\n{typed}Connection: close\r\n\r\n");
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
        self.h2_as(path, None, end).await
    }

    /// [`h2`](Self::h2), with `content_type` as the request's `content-type`.
    async fn h2_as(&self, path: &str, content_type: Option<&str>, end: H2End) -> (u16, String) {
        let exchange = async {
            let tcp = TcpStream::connect(self.addr).await.expect("the client connects");
            let (client, connection) = h2::client::handshake(tcp).await.expect("the HTTP/2 handshake");
            let connection = tokio::spawn(async move {
                let _ = connection.await;
            });
            let mut client = client.ready().await.expect("the connection is ready");
            let mut request = http::Request::post(format!("http://{}{path}", self.addr));
            if let Some(content_type) = content_type {
                request = request.header("content-type", content_type);
            }
            let request = request.body(()).expect("a request");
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

/// A bare `Multipart` hands the body to its handler unread: an HTTP/2 request that has sent its
/// HEADERS and no DATA, its stream open, is answered.
///
/// Planted break: `Multipart::from_call` reading the body up to its first byte, as
/// `Option<Multipart>` does, which leaves this request unanswered until [`PATIENCE`] fails it.
#[tokio::test]
async fn a_bare_multipart_runs_its_handler_before_any_of_the_body_arrives() {
    let app = Running::start().await;
    assert_eq!(app.h2_as("/multipart", Some(MULTIPART), H2End::Open).await, (200, "ran".to_owned()), "HTTP/2 HEADERS with no DATA");
    app.stop().await;
}

/// An empty body reaches a bare `Multipart`'s handler, whose first `next_field` fails; returned
/// with `?` it answers 400, its detail saying the body ended before the first boundary.
///
/// Planted break: the parts read without the item for an empty body, which answers multer's
/// `incomplete multipart stream`.
#[tokio::test]
async fn an_empty_body_fails_a_bare_multipart_s_first_next_field_chunked_or_over_h2() {
    let app = Running::start().await;
    let reason = "the body ended before the first boundary, with no bytes";
    let answers = [
        ("HTTP/1.1 chunked with no chunks", app.chunked_as("/multipart-through", Some(MULTIPART), &[]).await),
        ("HTTP/2 ending with its HEADERS", app.h2_as("/multipart-through", Some(MULTIPART), H2End::Headers).await),
        ("HTTP/2 ending with an empty DATA frame", app.h2_as("/multipart-through", Some(MULTIPART), H2End::Data(&[])).await),
    ];
    for (framing, (status, body)) in answers {
        assert_eq!(status, 400, "{framing}: {body}");
        assert!(body.contains(reason), "{framing}: {body}");
    }
    app.stop().await;
}

/// Planted break: `Multipart` keeping the default `from_call_optional`, which reads none of the
/// body and reads each empty body below as `Some`.
#[tokio::test]
async fn an_option_of_multipart_is_none_for_an_empty_body_chunked_or_over_h2() {
    let app = Running::start().await;
    let path = "/optional-multipart";
    let none = (200, "none".to_owned());
    assert_eq!(app.chunked_as(path, Some(MULTIPART), &[]).await, none, "HTTP/1.1 chunked with no chunks");
    assert_eq!(app.h2_as(path, Some(MULTIPART), H2End::Headers).await, none, "HTTP/2 ending with its HEADERS");
    assert_eq!(app.h2_as(path, Some(MULTIPART), H2End::Data(&[])).await, none, "HTTP/2 ending with an empty DATA frame");
    assert_eq!(app.h2_as(path, Some(MULTIPART), H2End::Data(&["", ""])).await, none, "HTTP/2 ending after two empty DATA frames");
    assert_eq!(app.h2_as(path, Some(MULTIPART), H2End::Trailers).await, none, "HTTP/2 ending with trailers");
    app.stop().await;
}

/// Under `Option`, absence is decided before the `Content-Type` is read: an empty body is `None`
/// whatever the header says, missing or wrong, however the body is framed, and the handler runs. A
/// body with bytes and a `Content-Type` the extractor does not read is 415 and the handler does not
/// run. `Json`, `Form` and `Multipart` follow the one rule.
///
/// Planted break: the absence test moved after the media-type check, which refuses each empty body
/// below with 415.
#[tokio::test]
async fn an_option_of_json_form_or_multipart_decides_absence_before_the_content_type_chunked_or_over_h2() {
    let app = Running::start().await;
    let none = (200, "none".to_owned());

    for path in ["/optional-json", "/optional-form", "/optional-multipart"] {
        for content_type in [None, Some("text/plain")] {
            assert_eq!(app.chunked_as(path, content_type, &[]).await, none, "{path}: HTTP/1.1 chunked with no chunks, {content_type:?}");
            assert_eq!(app.h2_as(path, content_type, H2End::Headers).await, none, "{path}: HTTP/2 ending with its HEADERS, {content_type:?}");
            assert_eq!(app.h2_as(path, content_type, H2End::Data(&[])).await, none, "{path}: HTTP/2 ending with an empty DATA frame, {content_type:?}");
            assert_eq!(app.h2_as(path, content_type, H2End::Trailers).await, none, "{path}: HTTP/2 ending with trailers, {content_type:?}");

            let (status, _) = app.chunked_as(path, content_type, &["x=1"]).await;
            assert_eq!(status, 415, "{path}: HTTP/1.1 chunked with bytes, {content_type:?}");
            let (status, _) = app.h2_as(path, content_type, H2End::Data(&["", "x=1"])).await;
            assert_eq!(status, 415, "{path}: HTTP/2 with bytes, {content_type:?}");
        }
    }
    app.stop().await;
}

/// `Option<Multipart>` is `Some` for a body with bytes, its first part intact after the frame read
/// to find the first byte, and `Some` for a body with bytes that is not multipart, which fails at
/// `next_field`.
///
/// Planted breaks: the frame read to find the first byte dropped rather than handed on, which
/// loses the first part; and `Option<Multipart>` answering `None` for a body whose first bytes are
/// not its boundary.
#[tokio::test]
async fn an_option_of_multipart_is_some_for_a_body_with_bytes_chunked_or_over_h2() {
    let app = Running::start().await;
    let path = "/optional-multipart";
    let read = (200, "some|Hello;contents".to_owned());
    let malformed = (200, "some|incomplete multipart stream".to_owned());
    assert_eq!(app.chunked_as(path, Some(MULTIPART), &[FORM_HEAD, FORM_REST]).await, read, "HTTP/1.1 chunked");
    assert_eq!(app.h2_as(path, Some(MULTIPART), H2End::Data(&["", FORM_HEAD, "", FORM_REST])).await, read, "HTTP/2");
    assert_eq!(app.chunked_as(path, Some(MULTIPART), &["not multipart"]).await, malformed, "HTTP/1.1 chunked, not multipart");
    assert_eq!(app.h2_as(path, Some(MULTIPART), H2End::Data(&["", "not multipart"])).await, malformed, "HTTP/2, not multipart");
    app.stop().await;
}
