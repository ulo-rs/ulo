//! A server with no socket, for tests that hold the transport under a connection: the table it
//! builds in `prepare` is handed to the test, which drives each connection through
//! `Switch::serve` on one end of an in-memory pipe, a WebSocket client on the other. The server's
//! end can be held behind a [`Gate`] that takes no byte until the test opens it, as a peer that
//! has stopped reading leaves a socket.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use futures_io::{AsyncRead, AsyncWrite};
use http::request::Parts;
use http::{Method, Version};
use tokio::io::DuplexStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};
use ulo::{BoxError, DrainToken, Mounted};
use ulo_transport::prepare::Failures;
use ulo_ws::{GatewayDefaults, GatewayTable, Handshake, Ws};

/// A server whose `prepare` builds the table of the gateways declared `port = own`, which the
/// test reads through [`table`](Self::table).
#[derive(Clone, Default)]
pub struct TableServer {
    slot: Arc<Mutex<Option<GatewayTable>>>,
}

impl TableServer {
    pub fn table(&self) -> GatewayTable {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner).clone().expect("the server built its table")
    }
}

impl ulo::Server for TableServer {
    type Transport = Ws;

    async fn prepare(&mut self, mounted: Mounted<'_, Ws>) -> Result<(), BoxError> {
        let mut failures = Failures::new();
        let table = GatewayTable::own_port("TableServer", &mounted, &GatewayDefaults::default(), &mut failures);
        failures.into_result()?;
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(table);
        Ok(())
    }

    async fn bind(&mut self, _mounted: Mounted<'_, Ws>) -> Result<(), BoxError> {
        self.table().start().await
    }

    async fn serve(&self) -> Result<(), BoxError> {
        std::future::pending().await
    }

    async fn drain(&self, token: DrainToken) {
        self.table().drain(token).await;
    }

    async fn close(&self) -> Result<(), BoxError> {
        self.table().close().await;
        Ok(())
    }
}

/// A valid upgrade request's head for `path`.
pub fn head(path: &str) -> Parts {
    http::Request::builder()
        .method(Method::GET)
        .uri(path)
        .version(Version::HTTP_11)
        .header("host", "localhost")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(())
        .expect("a request head")
        .into_parts()
        .0
}

pub type Client = WebSocketStream<DuplexStream>;

/// A connection to `path` through `table`, served on a pipe holding `capacity` bytes each way,
/// its server end behind `gate`, and the client on the other end.
pub async fn connect(table: &GatewayTable, path: &str, capacity: usize, gate: Gate) -> Client {
    let Handshake::Switch(switch) = table.handshake(head(path), None).await else {
        panic!("the upgrade to {path} was refused");
    };
    let (server, client) = tokio::io::duplex(capacity);
    let server = Gated { io: server.compat(), gate };
    switch.serve(async move { Ok::<_, BoxError>(server) });
    WebSocketStream::from_raw_socket(client, Role::Client, None).await
}

/// Whether the server's end of a pipe takes bytes. Shut, a write waits as a full socket's does,
/// and the first such wait raises [`blocked`](Self::blocked).
#[derive(Clone)]
pub struct Gate(Arc<GateState>);

struct GateState {
    open: AtomicBool,
    waiting: Mutex<Option<Waker>>,
    blocked: tokio::sync::Notify,
}

impl Gate {
    pub fn open() -> Gate {
        Gate::with(true)
    }

    pub fn shut() -> Gate {
        Gate::with(false)
    }

    fn with(open: bool) -> Gate {
        Gate(Arc::new(GateState { open: AtomicBool::new(open), waiting: Mutex::new(None), blocked: tokio::sync::Notify::new() }))
    }

    /// Opens the gate and wakes the write waiting at it.
    pub fn release(&self) {
        self.0.open.store(true, Ordering::SeqCst);
        if let Some(waker) = self.0.waiting.lock().unwrap_or_else(PoisonError::into_inner).take() {
            waker.wake();
        }
    }

    /// Returns once a write has waited at the shut gate.
    pub async fn blocked(&self) {
        self.0.blocked.notified().await;
    }

    /// Pending while shut, the waker kept for [`release`](Self::release).
    fn poll_pass(&self, cx: &mut Context<'_>) -> Poll<()> {
        if self.0.open.load(Ordering::SeqCst) {
            return Poll::Ready(());
        }
        *self.0.waiting.lock().unwrap_or_else(PoisonError::into_inner) = Some(cx.waker().clone());
        if self.0.open.load(Ordering::SeqCst) {
            return Poll::Ready(());
        }
        self.0.blocked.notify_one();
        Poll::Pending
    }
}

/// The server's end of the pipe, its writes behind a [`Gate`].
struct Gated {
    io: Compat<DuplexStream>,
    gate: Gate,
}

impl AsyncRead for Gated {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Gated {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if self.gate.poll_pass(cx).is_pending() {
            return Poll::Pending;
        }
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_close(cx)
    }
}
