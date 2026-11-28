//! A WebSocket server for `ulo-ws`'s gateways, over a bare tokio listener: the server owns the
//! socket, the accept loop and the HTTP/1.1 request heads, and `ulo-ws` decides each handshake and
//! drives each upgraded connection.
//!
//! Everything here is `ulo`'s and `ulo-ws`'s public API: `Server` for the lifecycle, `GatewayTable`
//! for the gateways the app declared `port = own`, its `handshake` for each request head and
//! `Switch::serve` for the connection a 101 upgrades.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use http::header::{CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING};
use http::{HeaderMap, Method, StatusCode, Version};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::compat::TokioAsyncReadCompatExt;
use ulo::{BoundAddr, BoxError, DrainToken, Mounted, Transport};
use ulo_http::Upgraded;
use ulo_ws::{GatewayDefaults, GatewayTable, Handshake, Ws};
use ulo_transport::prepare::Failures;

/// The longest request head the server reads.
const MAX_HEAD: usize = 64 * 1024;

/// How many connections the server has read from, each counted at its first byte.
#[derive(Clone, Default)]
pub struct ReadCount(Arc<AtomicUsize>);

impl ReadCount {
    pub fn get(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

/// What the accept loop, the connections and the drain share.
struct Running {
    listener: TcpListener,
    table: GatewayTable,
    /// Raised by the drain: an idle connection closes, a busy one after its answer.
    draining: watch::Sender<bool>,
    /// Raised by the close: the accept loop stops and the connections still open are aborted.
    closing: watch::Sender<bool>,
    /// Connections whose task has not ended, which the drain waits for.
    live: watch::Sender<usize>,
}

/// The server: bind it to an app with `app.bind(Lite::new(addr))`.
pub struct Lite {
    addr: SocketAddr,
    table: Option<GatewayTable>,
    running: Option<Arc<Running>>,
    bound: Vec<BoundAddr>,
    read: ReadCount,
}

impl Lite {
    pub fn new(addr: SocketAddr) -> Self {
        Lite { addr, table: None, running: None, bound: Vec::new(), read: ReadCount::default() }
    }

    /// The count of connections the server has read from, readable after the server moves into
    /// the app.
    pub fn read_count(&self) -> ReadCount {
        self.read.clone()
    }
}

impl ulo::Server for Lite {
    type Transport = Ws;

    async fn prepare(&mut self, mounted: Mounted<'_, Ws>) -> Result<(), BoxError> {
        let mut failures = Failures::new();
        let table = GatewayTable::own_port("Lite", &mounted, &GatewayDefaults::default(), &mut failures);
        if !failures.is_empty() {
            return Err(Box::new(failures.into_error()));
        }
        self.table = Some(table);
        Ok(())
    }

    async fn bind(&mut self, _mounted: Mounted<'_, Ws>) -> Result<(), BoxError> {
        let Some(table) = self.table.take() else {
            return Err(BoxError::from("the server was bound before it was prepared"));
        };
        let listener = TcpListener::bind(self.addr).await?;
        let addr = listener.local_addr()?;
        // The subscription is live before `bind` returns; a failure drops the listener.
        table.start().await?;
        table.bound_at(&[addr]);
        self.bound = vec![BoundAddr::new(<Ws as Transport>::KEY, addr)];
        self.running = Some(Arc::new(Running {
            listener,
            table,
            draining: watch::channel(false).0,
            closing: watch::channel(false).0,
            live: watch::channel(0).0,
        }));
        Ok(())
    }

    async fn serve(&self) -> Result<(), BoxError> {
        let Some(running) = &self.running else {
            return Err(BoxError::from("the server was asked to serve before it was bound"));
        };
        let mut closing = running.closing.subscribe();
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = running.listener.accept() => {
                    let Ok((stream, peer)) = accepted else { continue };
                    running.live.send_modify(|live| *live += 1);
                    let live = Live(Arc::clone(running));
                    connections.spawn(connection(stream, peer, Arc::clone(running), self.read.clone(), live));
                }
                _ = closing.wait_for(|closing| *closing) => break,
            }
        }
        connections.abort_all();
        while connections.join_next().await.is_some() {}
        Ok(())
    }

    async fn drain(&self, token: DrainToken) {
        let Some(running) = &self.running else { return };
        running.draining.send_replace(true);
        let mut live = running.live.subscribe();
        let ended = async {
            let _ = live.wait_for(|live| *live == 0).await;
        };
        tokio::join!(running.table.drain(token), ended);
    }

    async fn close(&self) -> Result<(), BoxError> {
        if let Some(running) = &self.running {
            running.closing.send_replace(true);
            running.table.close().await;
        }
        Ok(())
    }

    fn bound(&self) -> Vec<BoundAddr> {
        self.bound.clone()
    }
}

/// A connection task's place in the count the drain waits on, given back however the task ends.
struct Live(Arc<Running>);

impl Drop for Live {
    fn drop(&mut self) {
        self.0.live.send_modify(|live| *live -= 1);
    }
}

/// One connection: request heads read and answered until the client leaves, a 101 hands the
/// stream to the table's driver, or the drain closes it.
async fn connection(mut stream: TcpStream, peer: SocketAddr, running: Arc<Running>, read: ReadCount, live: Live) {
    let mut draining = running.draining.subscribe();
    let mut counted = false;
    let mut live = Some(live);
    loop {
        let mut byte = [0u8; 1];
        let first = tokio::select! {
            read = stream.read(&mut byte) => match read {
                Ok(1) => byte[0],
                _ => return,
            },
            _ = draining.wait_for(|draining| *draining) => return,
        };
        if !counted {
            counted = true;
            read.0.fetch_add(1, Ordering::AcqRel);
        }
        let Some(head) = read_head(&mut stream, first).await else { return };
        let Some((parts, length)) = parse(&head) else {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
            return;
        };
        if lacks_host(parts.version, &parts.headers) || ambiguous(&parts.headers) {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
            return;
        }
        if length > 0 && skip(&mut stream, length).await.is_err() {
            return;
        }
        let closes = parts.version == Version::HTTP_10
            || parts.headers.get(CONNECTION).is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"close"));
        match running.table.handshake(parts, Some(peer)).await {
            Handshake::Switch(switch) => {
                let response = switch.response();
                if write_head(&mut stream, response.status(), response.headers(), 0).await.is_err() {
                    return;
                }
                live.take();
                switch.serve(async move { Ok::<_, BoxError>(Upgraded::from_futures(stream.compat())) });
                return;
            }
            Handshake::Refuse(refusal) => {
                let response = refusal.into_response();
                let body = response.body().as_bytes();
                if write_head(&mut stream, response.status(), response.headers(), body.len()).await.is_err()
                    || stream.write_all(body).await.is_err()
                {
                    return;
                }
            }
        }
        if closes || *running.draining.borrow() {
            return;
        }
    }
}

/// An HTTP/1.1 request carries one `Host` (RFC 9112 §3.2); a WebSocket handshake needs it for the
/// origin check (RFC 6455 §4.2.1).
fn lacks_host(version: Version, headers: &HeaderMap) -> bool {
    version == Version::HTTP_11 && !headers.contains_key(HOST)
}

/// A head two readers could frame differently, which `GatewayTable::handshake` admits: two `Host`
/// lines (RFC 9112 §3.2), or any `Transfer-Encoding`, since this server frames a body by
/// `Content-Length` alone and a 101 would hand a handshake's body to the connection unread.
fn ambiguous(headers: &HeaderMap) -> bool {
    headers.get_all(HOST).iter().nth(1).is_some() || headers.contains_key(TRANSFER_ENCODING)
}

/// The rest of a request head whose first byte is `first`, through its blank line, a byte at a
/// time so nothing past it is read; `None` when the client leaves first or the head is too long.
async fn read_head(stream: &mut TcpStream, first: u8) -> Option<Vec<u8>> {
    let mut head = vec![first];
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_HEAD {
            return None;
        }
        match stream.read(&mut byte).await {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    Some(head)
}

/// The head as `http`'s parts, and its `Content-Length`.
fn parse(head: &[u8]) -> Option<(http::request::Parts, usize)> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    if !matches!(request.parse(head), Ok(httparse::Status::Complete(_))) {
        return None;
    }
    let version = if request.version == Some(0) { Version::HTTP_10 } else { Version::HTTP_11 };
    let method = Method::from_bytes(request.method?.as_bytes()).ok()?;
    let mut builder = http::Request::builder().method(method).uri(request.path?).version(version);
    let mut length = 0;
    for header in request.headers.iter() {
        if header.name.eq_ignore_ascii_case(CONTENT_LENGTH.as_str()) {
            length = std::str::from_utf8(header.value).ok()?.trim().parse().ok()?;
        }
        builder = builder.header(header.name, header.value);
    }
    let (parts, ()) = builder.body(()).ok()?.into_parts();
    Some((parts, length))
}

/// Reads and drops a body of `length` bytes.
async fn skip(stream: &mut TcpStream, length: usize) -> io::Result<()> {
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).await.map(|_| ())
}

/// A response head with `length` as its `Content-Length` unless the response is a 101.
async fn write_head(stream: &mut TcpStream, status: StatusCode, headers: &HeaderMap, length: usize) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), status.canonical_reason().unwrap_or(""));
    for (name, value) in headers {
        head.push_str(&format!("{name}: {}\r\n", String::from_utf8_lossy(value.as_bytes())));
    }
    if status != StatusCode::SWITCHING_PROTOCOLS && !headers.contains_key(CONTENT_LENGTH) {
        head.push_str(&format!("content-length: {length}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await
}
