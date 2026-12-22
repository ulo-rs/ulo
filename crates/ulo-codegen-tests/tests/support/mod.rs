//! What the gRPC tests share: an app serving `ulo_grpc::Server` on an ephemeral port, the two
//! clients a test calls it through, a record a handler writes to and a test reads back, and a
//! subscriber capturing the `warn` lines the server logs.
//!
//! Every wait after an app has started is bounded by [`WAIT`] and fails the test when it runs out.

#![allow(dead_code)]

use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::sync::watch;
use tonic::transport::{Channel, Endpoint, Uri};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record as SpanRecord};
use tracing::{Event, Level, Metadata};
use ulo::{App, AppHandle, Module, Signal};

/// The longest any one wait in these tests lasts before it fails the test.
pub const WAIT: Duration = Duration::from_secs(5);

/// Awaits `fut`, failing the test with `what` named when it takes longer than [`WAIT`].
pub async fn within<F: Future>(what: &str, fut: F) -> F::Output {
    match tokio::time::timeout(WAIT, fut).await {
        Ok(output) => output,
        Err(_) => panic!("{what} did not happen within {WAIT:?}"),
    }
}

/// An app listening on one ephemeral port, serving until the test stops it.
pub struct Running {
    pub addr: SocketAddr,
    pub handle: AppHandle,
    serving: tokio::task::JoinHandle<()>,
}

impl Running {
    /// Wires and connects `root`, binds `server`, and serves in a task until [`stop`](Self::stop).
    /// The app's drain window is four seconds. Panics naming the phase when one fails, and when
    /// the app binds other than one address.
    pub async fn start(root: impl Module, server: ulo_grpc::Server) -> Running {
        let app = App::builder(root)
            .runtime(ulo_runtime_tokio::Tokio::current())
            .drain_timeout(Duration::from_secs(4))
            .wire()
            .unwrap_or_else(|error| panic!("the gRPC app did not wire: {error}"))
            .connect()
            .await
            .unwrap_or_else(|error| panic!("the gRPC app did not connect: {error}"))
            .bind(server)
            .listen()
            .await
            .unwrap_or_else(|error| panic!("the gRPC app did not listen: {error}"));
        let addr = match app.addresses().as_slice() {
            [bound] => bound.addr,
            other => panic!("expected one bound address, got {other:?}"),
        };
        let handle = app.handle();
        let serving = tokio::spawn(async move {
            let _ = app.serve(std::future::pending::<Signal>()).await;
        });
        Running { addr, handle, serving }
    }

    /// The `http://` URL of the bound address.
    pub fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// A tonic channel, connected.
    pub async fn channel(&self) -> Channel {
        within("the channel's connection", async {
            Endpoint::from_shared(self.origin())
                .unwrap_or_else(|error| panic!("bad endpoint: {error}"))
                .connect()
                .await
                .unwrap_or_else(|error| panic!("the client did not connect to {}: {error}", self.addr))
        })
        .await
    }

    /// An HTTP/2 client with no clock of its own, and the origin to build a generated client over
    /// it with: `ClockClient::with_origin(client, origin)`.
    ///
    /// A tonic `Channel` enforces a request's `grpc-timeout` itself and answers CANCELLED when it
    /// passes, which would race the server's own answer to the same deadline.
    pub fn plain_http2(&self) -> (PlainHttp2, Uri) {
        let client = Client::builder(TokioExecutor::new()).http2_only(true).build_http::<tonic::body::Body>();
        let origin: Uri = self.origin().parse().unwrap_or_else(|error| panic!("bad origin: {error}"));
        (client, origin)
    }

    /// Closes the app and waits for `serve` to return, both within one [`WAIT`].
    pub async fn stop(self) {
        within("the app's close", async {
            let _ = self.handle.close(Signal::new("test")).await;
            let _ = self.serving.await;
        })
        .await;
    }
}

/// The client [`Running::plain_http2`] returns.
pub type PlainHttp2 = Client<HttpConnector, tonic::body::Body>;

/// Items a handler writes while a test runs, which the test reads back or waits for.
pub struct Record<T> {
    items: Arc<Mutex<Vec<T>>>,
    count: Arc<watch::Sender<usize>>,
}

impl<T> Clone for Record<T> {
    fn clone(&self) -> Self {
        Record { items: Arc::clone(&self.items), count: Arc::clone(&self.count) }
    }
}

impl<T: Clone> Record<T> {
    /// An empty record.
    pub fn new() -> Self {
        Record { items: Arc::new(Mutex::new(Vec::new())), count: Arc::new(watch::channel(0).0) }
    }

    /// Appends `item` and wakes any [`at_least`](Self::at_least) waiting on the count.
    pub fn push(&self, item: T) {
        let mut items = self.items.lock().unwrap_or_else(PoisonError::into_inner);
        items.push(item);
        let len = items.len();
        drop(items);
        self.count.send_replace(len);
    }

    /// A copy of the items so far.
    pub fn snapshot(&self) -> Vec<T> {
        self.items.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Waits until the record holds `n` items, then returns them; fails the test naming `what` after
    /// [`WAIT`].
    pub async fn at_least(&self, n: usize, what: &str) -> Vec<T> {
        let mut count = self.count.subscribe();
        within(what, count.wait_for(|len| *len >= n)).await.unwrap_or_else(|_| panic!("the record of {what} closed"));
        self.snapshot()
    }
}

/// Every `warn` and `error` event on the thread it is the default subscriber of, as its message
/// followed by `name=value` for each other field. A test on a current-thread runtime installs it
/// with `tracing::subscriber::set_default`, and the server's tasks then log on that thread.
#[derive(Clone, Default)]
pub struct Capture {
    lines: Arc<Mutex<Vec<String>>>,
    next_span: Arc<AtomicU64>,
}

impl Capture {
    /// The lines captured so far, in the order they were logged.
    pub fn warnings(&self) -> Vec<String> {
        self.lines.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl tracing::Subscriber for Capture {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_span() || *metadata.level() <= Level::WARN
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(self.next_span.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn record(&self, _span: &Id, _values: &SpanRecord<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut line = Line::default();
        event.record(&mut line);
        self.lines.lock().unwrap_or_else(PoisonError::into_inner).push(format!("{}{}", line.message, line.fields));
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

#[derive(Default)]
struct Line {
    message: String,
    fields: String,
}

impl Visit for Line {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_owned();
        } else {
            self.fields.push_str(&format!(" {}={value}", field.name()));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields.push_str(&format!(" {}={value:?}", field.name()));
        }
    }
}
