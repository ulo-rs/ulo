//! `ulo-ws`'s serving surface without hyper or a socket: a test server builds a `GatewayTable` in
//! `prepare`, answers request heads with its handshake decision, and drives each accepted
//! connection through `Switch::serve` on one end of an in-memory pipe, a WebSocket client
//! speaking on the other. This is the whole of what a server on another HTTP stack or runtime
//! writes around the table.
//!
//! A server whose write of the 101 fails is the host here too: the connection hooks stay paired,
//! `on_disconnect` running once with `Lost` for a connection whose `OnConnect` ran in the
//! handshake, and nothing running for one whose connection phase had not begun. A connection over
//! `max_connections` runs no hook in either refusal mode, refused 503 with `Retry-After` before
//! the upgrade under `refuse = handshake` and closed 1013 after it under `refuse = close`, and a
//! connect guard decides before the slot is taken. Under `max_inflight = 1` a connection's answers leave in the order their
//! messages arrived, the first answer held before its queueing through `conformance-probe`'s
//! `AnswerHold`, and an answer held there past the drain's end is committed and not counted
//! abandoned, as is a streamed answer whose last frame waits for room in the outbound queue. The table's `GatewayDefaults::max_message` bounds a gateway whose attribute sets
//! none. Once a connection's WebSocket has ended, served or refused after its 101, the driver
//! closes the upgraded I/O and drops it only after that close completes.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use futures_util::{SinkExt, Stream, StreamExt, stream};
use http::header::{ALLOW, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderValue, RETRY_AFTER, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_VERSION, TRANSFER_ENCODING, UPGRADE};
use http::request::Parts;
use http::{Method, StatusCode, Version};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::sync::oneshot;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};
use ulo::app::Bound as Serving;
use ulo::{App, AppHandle, BoxError, DrainToken, Guard, Module, ModuleDef, ModuleIdentity, Mounted, Signal, controller, handlers};
use ulo_http::Upgraded;
use ulo_transport::prepare::Failures;
use ulo_ws::{
    AnswerHold, ConnId, ConnectCx, ConnectRefused, Connection, DisconnectReason, GatewayDefaults, GatewayTable, Handshake, OnConnect,
    OnDisconnect, Refusal, Ws, WsConnect,
};

const WAIT: Duration = Duration::from_secs(5);

/// RFC 6455 §1.3's sample key and the accept value it derives.
const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

#[controller]
struct Plain;

#[handlers]
#[ulo_ws::gateway(path = "/plain", port = own)]
impl Plain {
    #[ulo_ws::message("echo")]
    fn echo(&self, text: ulo_ws::Payload<String>) -> String {
        text.0
    }

    /// Closes the connection from the server with 4000.
    #[ulo_ws::message("kick")]
    async fn kick(&self, cx: ulo_ws::WsCx) -> &'static str {
        let code = ulo_ws::CloseCode::new(KICKED).expect("an application's code");
        cx.conn().close(code, "kicked").await.expect("the reason fits a Close frame");
        "closing"
    }
}

/// The code `/plain`'s `kick` closes with.
const KICKED: u16 = 4000;

/// The connections `Held`'s connection phase admitted.
#[derive(Clone, Default)]
struct Joined(Arc<Mutex<Vec<Connection>>>);

#[controller]
struct Held {
    joined: ulo::Dep<Joined>,
}

#[handlers]
#[ulo_ws::gateway(path = "/held", port = own, refuse = handshake)]
impl Held {
    #[ulo_ws::message("noop")]
    fn noop(&self) {}
}

impl OnConnect for Held {
    async fn on_connect(&self, cx: &ConnectCx) -> Result<(), ConnectRefused> {
        cx.conn().join("lobby").await;
        self.joined.0.lock().unwrap_or_else(PoisonError::into_inner).push(cx.conn().clone());
        Ok(())
    }
}

/// Each connection hook that ran, in order, on `Paired` and `Loose`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Hook {
    Connected(ConnId),
    Disconnected(ConnId, DisconnectReason),
}

#[derive(Clone, Default)]
struct Hooks(Arc<Mutex<Vec<Hook>>>);

impl Hooks {
    fn push(&self, hook: Hook) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(hook);
    }

    fn all(&self) -> Vec<Hook> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The connection the last `OnConnect` admitted.
    fn last_connected(&self) -> ConnId {
        self.all()
            .iter()
            .rev()
            .find_map(|hook| match hook {
                Hook::Connected(id) => Some(*id),
                Hook::Disconnected(..) => None,
            })
            .expect("`OnConnect` ran")
    }
}

/// Runs its connection phase in the handshake, one connection at a time.
#[controller]
struct Paired {
    hooks: ulo::Dep<Hooks>,
}

#[handlers]
#[ulo_ws::gateway(path = "/paired", port = own, refuse = handshake, max_connections = 1)]
impl Paired {
    #[ulo_ws::message("echo")]
    fn echo(&self, text: ulo_ws::Payload<String>) -> String {
        text.0
    }
}

impl OnConnect for Paired {
    async fn on_connect(&self, cx: &ConnectCx) -> Result<(), ConnectRefused> {
        self.hooks.push(Hook::Connected(cx.conn().id()));
        Ok(())
    }
}

impl OnDisconnect for Paired {
    async fn on_disconnect(&self, conn: &Connection, why: DisconnectReason) {
        self.hooks.push(Hook::Disconnected(conn.id(), why));
    }
}

/// Runs its connection phase once the connection is upgraded.
#[controller]
struct Loose {
    hooks: ulo::Dep<Hooks>,
}

#[handlers]
#[ulo_ws::gateway(path = "/loose", port = own)]
impl Loose {
    #[ulo_ws::message("noop")]
    fn noop(&self) {}

    /// Closes the connection from the server with 4000.
    #[ulo_ws::message("kick")]
    async fn kick(&self, cx: ulo_ws::WsCx) -> &'static str {
        let code = ulo_ws::CloseCode::new(KICKED).expect("an application's code");
        cx.conn().close(code, "kicked").await.expect("the reason fits a Close frame");
        "closing"
    }
}

impl OnConnect for Loose {
    async fn on_connect(&self, cx: &ConnectCx) -> Result<(), ConnectRefused> {
        self.hooks.push(Hook::Connected(cx.conn().id()));
        Ok(())
    }
}

impl OnDisconnect for Loose {
    async fn on_disconnect(&self, conn: &Connection, why: DisconnectReason) {
        self.hooks.push(Hook::Disconnected(conn.id(), why));
    }
}

/// The header whose presence `NoRefuseHeader` refuses.
const REFUSE: &str = "x-refuse";

/// Refuses an upgrade carrying [`REFUSE`].
struct NoRefuseHeader;

impl Guard<WsConnect> for NoRefuseHeader {
    async fn can_activate(&self, cx: &ConnectCx) -> Result<bool, BoxError> {
        Ok(cx.head().headers().get(REFUSE).is_none())
    }
}

/// Runs its connection phase once the connection is upgraded, one connection at a time, behind a
/// connect guard.
#[controller]
struct Capped {
    hooks: ulo::Dep<Hooks>,
}

#[handlers]
#[ulo_ws::gateway(path = "/capped", port = own, max_connections = 1, connect_guards(value = NoRefuseHeader))]
impl Capped {
    #[ulo_ws::message("echo")]
    fn echo(&self, text: ulo_ws::Payload<String>) -> String {
        text.0
    }
}

impl OnConnect for Capped {
    async fn on_connect(&self, cx: &ConnectCx) -> Result<(), ConnectRefused> {
        self.hooks.push(Hook::Connected(cx.conn().id()));
        Ok(())
    }
}

impl OnDisconnect for Capped {
    async fn on_disconnect(&self, conn: &Connection, why: DisconnectReason) {
        self.hooks.push(Hook::Disconnected(conn.id(), why));
    }
}

/// One message in flight per connection.
#[controller]
struct Serial;

#[handlers]
#[ulo_ws::gateway(path = "/serial", port = own, max_inflight = 1)]
impl Serial {
    #[ulo_ws::message("first")]
    fn first(&self) -> String {
        "first".to_owned()
    }

    #[ulo_ws::message("second")]
    fn second(&self) -> String {
        "second".to_owned()
    }

    /// Answers at once, leaving its execution where the answer hold finds it.
    #[ulo_ws::message("committed")]
    fn committed(&self, exec: ulo::ExecutionRef) -> String {
        let _ = COMMITTED.set(exec);
        "committed".to_owned()
    }
}

/// The execution of the `committed` message, for the answer hold to wait on.
static COMMITTED: std::sync::OnceLock<ulo::ExecutionRef> = std::sync::OnceLock::new();

/// A streamed answer whose end waits for room in a queue of one.
#[controller]
struct Streamed;

#[handlers]
#[ulo_ws::gateway(path = "/streamed", port = own, max_outbound = 1)]
impl Streamed {
    /// Two items larger than the pipe's buffer: with the client reading nothing, the first fills
    /// the pipe, the second the queue, and the stream's last frame waits for room.
    #[ulo_ws::message("large")]
    fn large(&self, exec: ulo::ExecutionRef) -> impl Stream<Item = Result<String, ulo_transport::CallError>> + use<> {
        let _ = STREAMED.set(exec);
        STREAMING.notify_one();
        stream::iter(["x".repeat(96 * 1024), "y".repeat(96 * 1024)].map(Ok))
    }
}

/// The execution of the `large` message, and the signal that its handler ran.
static STREAMED: std::sync::OnceLock<ulo::ExecutionRef> = std::sync::OnceLock::new();
static STREAMING: tokio::sync::Notify = tokio::sync::Notify::const_new();

struct Root {
    joined: Joined,
    hooks: Hooks,
}

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.value(self.joined.clone());
        m.value(self.hooks.clone());
        m.controller::<Plain>();
        m.controller::<Held>();
        m.controller::<Paired>();
        m.controller::<Loose>();
        m.controller::<Capped>();
        m.controller::<Serial>();
        m.controller::<Streamed>();
    }
}

/// A gate the server's `drain` waits at before it drains its table: the app is draining by then,
/// so no execution opens, while the table still takes handshakes.
#[derive(Clone, Default)]
struct DrainHold {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

/// A server with no socket: the table it builds in `prepare` is handed to the test.
struct TableServer {
    table: Arc<Mutex<Option<GatewayTable>>>,
    defaults: GatewayDefaults,
    hold: Option<DrainHold>,
}

impl TableServer {
    fn table(&self) -> Option<GatewayTable> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl ulo::Server for TableServer {
    type Transport = Ws;

    async fn prepare(&mut self, mounted: Mounted<'_, Ws>) -> Result<(), BoxError> {
        let mut failures = Failures::new();
        let table = GatewayTable::own_port("TableServer", &mounted, &self.defaults, &mut failures);
        failures.into_result()?;
        *self.table.lock().unwrap_or_else(PoisonError::into_inner) = Some(table);
        Ok(())
    }

    async fn bind(&mut self, _mounted: Mounted<'_, Ws>) -> Result<(), BoxError> {
        if let Some(table) = self.table() {
            table.start().await?;
        }
        Ok(())
    }

    async fn serve(&self) -> Result<(), BoxError> {
        std::future::pending().await
    }

    async fn drain(&self, token: DrainToken) {
        if let Some(hold) = &self.hold {
            hold.entered.notify_one();
            hold.release.notified().await;
        }
        if let Some(table) = self.table() {
            table.drain(token).await;
        }
    }

    async fn close(&self) -> Result<(), BoxError> {
        if let Some(table) = self.table() {
            table.close().await;
        }
        Ok(())
    }
}

struct Running {
    table: GatewayTable,
    joined: Joined,
    hooks: Hooks,
    handle: AppHandle,
    serving: tokio::task::JoinHandle<()>,
}

async fn start() -> Running {
    start_with(GatewayDefaults::default()).await
}

async fn start_with(defaults: GatewayDefaults) -> Running {
    start_on(defaults, None).await
}

async fn start_on(defaults: GatewayDefaults, hold: Option<DrainHold>) -> Running {
    let slot = Arc::new(Mutex::new(None));
    let joined = Joined::default();
    let hooks = Hooks::default();
    let app: App<Serving> = App::builder(Root { joined: joined.clone(), hooks: hooks.clone() })
        .runtime(ulo_runtime_tokio::Tokio::current())
        .drain_timeout(Duration::from_secs(2))
        .wire()
        .unwrap_or_else(|error| panic!("the app did not wire: {error}"))
        .connect()
        .await
        .unwrap_or_else(|error| panic!("the app did not connect: {error}"))
        .bind(TableServer { table: Arc::clone(&slot), defaults, hold })
        .listen()
        .await
        .unwrap_or_else(|error| panic!("the app did not listen: {error}"));
    let table = slot.lock().unwrap_or_else(PoisonError::into_inner).clone().expect("the server built its table");
    let handle = app.handle();
    let serving = tokio::spawn(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    });
    Running { table, joined, hooks, handle, serving }
}

impl Running {
    async fn stop(self) {
        within("the app's close", async {
            let _ = self.handle.close(Signal::new("test")).await;
            let _ = self.serving.await;
        })
        .await;
    }
}

async fn within<F: Future>(what: &str, fut: F) -> F::Output {
    tokio::time::timeout(WAIT, fut).await.unwrap_or_else(|_| panic!("{what} did not happen within {WAIT:?}"))
}

/// A valid upgrade request's head for `path`, which `edit` may spoil.
fn head(path: &str, edit: impl FnOnce(&mut Parts)) -> Parts {
    let mut head = http::Request::builder()
        .method(Method::GET)
        .uri(path)
        .version(Version::HTTP_11)
        .header("host", "localhost")
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", KEY)
        .body(())
        .expect("a request head")
        .into_parts()
        .0;
    edit(&mut head);
    head
}

/// The server's end handed to `switch.serve`, and the client's, already past the HTTP handshake.
async fn pipe() -> (DuplexStream, WebSocketStream<DuplexStream>) {
    let (server, client) = tokio::io::duplex(64 * 1024);
    (server, WebSocketStream::from_raw_socket(client, Role::Client, None).await)
}

#[tokio::test]
async fn a_server_without_hyper_serves_a_gateway_through_the_table() {
    let app = start().await;
    let Handshake::Switch(switch) = app.table.handshake(head("/plain", |_| {}), None).await else {
        panic!("a valid upgrade request to a gateway was refused");
    };
    let response = switch.response();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(response.headers().get(SEC_WEBSOCKET_ACCEPT).map(|value| value.as_bytes()), Some(ACCEPT.as_bytes()));
    let (server, mut client) = pipe().await;
    switch.serve(async move { Ok::<_, BoxError>(Upgraded::from_futures(server.compat())) });

    let message = json!({ "event": "echo", "id": 1, "data": "over a pipe" }).to_string();
    client.send(Message::text(message)).await.expect("the message was sent");
    let reply = within("the reply", client.next()).await.expect("the connection ended").expect("a read failed");
    let reply: Value = serde_json::from_str(reply.to_text().expect("a text reply")).expect("a JSON reply");
    assert_eq!(reply, json!({ "id": 1, "data": "over a pipe" }));

    let _ = client.close(None).await;
    within("the server's end of the connection", async { while let Some(Ok(_)) = client.next().await {} }).await;
    app.stop().await;
}

/// What a head is, the head, the status it is refused with, and a header that refusal carries.
type Case = (&'static str, Parts, StatusCode, Option<(http::HeaderName, &'static str)>);

#[tokio::test]
async fn the_handshake_refuses_a_head_with_the_status_and_headers_rfc_6455_names() {
    let app = start().await;
    let cases: Vec<Case> = vec![
        ("no gateway at the path", head("/nowhere", |_| {}), StatusCode::NOT_FOUND, None),
        ("a POST", head("/plain", |head| head.method = Method::POST), StatusCode::METHOD_NOT_ALLOWED, Some((ALLOW, "GET"))),
        ("HTTP/1.0", head("/plain", |head| head.version = Version::HTTP_10), StatusCode::BAD_REQUEST, None),
        (
            "version 12",
            head("/plain", |head| drop(head.headers.insert(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("12")))),
            StatusCode::UPGRADE_REQUIRED,
            Some((SEC_WEBSOCKET_VERSION, "13")),
        ),
        ("no upgrade token", head("/plain", |head| drop(head.headers.insert(UPGRADE, HeaderValue::from_static("h2c")))), StatusCode::BAD_REQUEST, None),
    ];
    for (what, head, status, header) in cases {
        let Handshake::Refuse(refusal) = app.table.handshake(head, None).await else {
            panic!("{what} was accepted");
        };
        assert_eq!(refusal.status(), status, "{what}");
        let response = refusal.into_response();
        assert_eq!(response.status(), status, "{what}");
        assert_eq!(
            response.headers().get(CONTENT_TYPE).map(|value| value.as_bytes()),
            Some(b"text/plain; charset=utf-8".as_slice()),
            "{what}"
        );
        assert!(!response.body().is_empty(), "{what}: the refusal carries no reason");
        if let Some((name, value)) = header {
            assert_eq!(response.headers().get(&name).map(|got| got.as_bytes()), Some(value.as_bytes()), "{what}: `{name}`");
        }
    }
    app.stop().await;
}

/// The head rules refuse a handshake before its path is looked up, each with its own reason, and
/// the refusal says the connection closes. `Content-Length` beside `Transfer-Encoding` is told
/// from `Transfer-Encoding` alone by that reason only, the status being the same.
#[tokio::test]
async fn the_handshake_refuses_a_head_two_readers_could_read_differently_and_closes() {
    let app = start().await;
    let host = |head: &mut Parts| {
        head.headers.append(HOST, HeaderValue::from_static("other.example"));
    };
    let coding = |head: &mut Parts| drop(head.headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked")));
    let cases = [
        ("no `Host`", head("/plain", |head| drop(head.headers.remove(HOST))), "an HTTP/1.1 request carries no `Host`"),
        ("no `Host`, no gateway at the path", head("/nowhere", |head| drop(head.headers.remove(HOST))), "an HTTP/1.1 request carries no `Host`"),
        ("two `Host` lines", head("/plain", host), "the request carries more than one `Host` line"),
        (
            "two `Host` lines on HTTP/1.0",
            head("/plain", |head| {
                head.version = Version::HTTP_10;
                host(head);
            }),
            "the request carries more than one `Host` line",
        ),
        ("`Transfer-Encoding`", head("/plain", coding), "a WebSocket handshake carries `Transfer-Encoding`"),
        (
            "`Content-Length` beside `Transfer-Encoding`",
            head("/plain", |head| {
                coding(head);
                head.headers.insert(CONTENT_LENGTH, HeaderValue::from_static("5"));
            }),
            "the request carries `Content-Length` beside `Transfer-Encoding`",
        ),
    ];
    for (what, head, reason) in cases {
        let Handshake::Refuse(refusal) = app.table.handshake(head, None).await else {
            panic!("{what} was accepted");
        };
        assert_eq!((refusal.status(), refusal.reason()), (StatusCode::BAD_REQUEST, reason), "{what}");
        let response = refusal.into_response();
        assert_eq!(response.headers().get(CONNECTION).map(|value| value.as_bytes()), Some(b"close".as_slice()), "{what}");
        // hyper writes `keep-alive` in place of the `close` of an HTTP/1.1 answer to an HTTP/1.0
        // request asking for it.
        let version = if what.ends_with("on HTTP/1.0") { Version::HTTP_10 } else { Version::HTTP_11 };
        assert_eq!(response.version(), version, "{what}");
    }
    app.stop().await;
}

/// What the head rules leave alone: an empty `Host`, a lone `Content-Length`, a head over HTTP/2,
/// which carries its authority outside `Host`, and a request that is no handshake, which is the
/// server's to check.
#[tokio::test]
async fn the_handshake_s_head_rules_pass_what_they_do_not_name() {
    let app = start().await;
    for (what, head) in [
        ("an empty `Host`", head("/plain", |head| drop(head.headers.insert(HOST, HeaderValue::from_static(""))))),
        ("a lone `Content-Length`", head("/plain", |head| drop(head.headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"))))),
        (
            "HTTP/2 with no `Host`",
            head("/plain", |head| {
                head.version = Version::HTTP_2;
                head.headers.remove(HOST);
            }),
        ),
    ] {
        let Handshake::Switch(switch) = app.table.handshake(head, None).await else {
            panic!("{what} was refused");
        };
        drop(switch);
    }
    let no_handshake = head("/plain", |head| {
        head.headers.remove(UPGRADE);
        head.headers.remove(HOST);
        head.headers.insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
    });
    let Handshake::Refuse(refusal) = app.table.handshake(no_handshake, None).await else {
        panic!("a request that is no handshake was switched");
    };
    assert_eq!(refusal.reason(), "a WebSocket handshake carries `Connection: Upgrade` and `Upgrade: websocket`");
    assert_eq!(refusal.into_response().headers().get(CONNECTION), None);
    app.stop().await;
}

#[tokio::test]
async fn a_switch_dropped_unserved_takes_its_admitted_connection_out_of_the_rooms() {
    let app = start().await;
    let Handshake::Switch(switch) = app.table.handshake(head("/held", |_| {}), None).await else {
        panic!("the connection phase refused a valid upgrade request");
    };
    let conn = app.joined.0.lock().unwrap_or_else(PoisonError::into_inner).pop().expect("`OnConnect` ran in the handshake");
    assert_eq!(conn.rooms(), vec!["lobby".to_owned()], "the connection phase joined the room before the 101");
    drop(switch);
    // The connection leaves its rooms after its `on_disconnect`, on a task the drain waits for.
    app.stop().await;
    assert!(conn.rooms().is_empty(), "a connection never served is still in its rooms: {:?}", conn.rooms());
}

/// The 101 as a server writes it, to a client that has already gone: the write fails.
async fn write_the_101_to_a_departed_client() {
    let (mut server, client) = tokio::io::duplex(64);
    drop(client);
    let written = server.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n").await;
    assert!(written.is_err(), "the 101 was written to a client that had gone");
}

/// The hooks one connection ran, read once the app has closed, whose drain waits for every
/// connection task, an unserved connection's `on_disconnect` included.
fn hooks_of(hooks: &Hooks, id: ConnId) -> Vec<Hook> {
    hooks
        .all()
        .into_iter()
        .filter(|hook| match hook {
            Hook::Connected(of) | Hook::Disconnected(of, _) => *of == id,
        })
        .collect()
}

#[tokio::test]
async fn a_switch_dropped_when_its_101_fails_to_write_runs_on_disconnect_once_as_lost() {
    let app = start().await;
    let hooks = app.hooks.clone();
    let Handshake::Switch(switch) = app.table.handshake(head("/paired", |_| {}), None).await else {
        panic!("the connection phase refused a valid upgrade request");
    };
    let id = hooks.last_connected();
    write_the_101_to_a_departed_client().await;
    drop(switch);
    app.stop().await;
    assert_eq!(hooks_of(&hooks, id), vec![Hook::Connected(id), Hook::Disconnected(id, DisconnectReason::Lost)]);
}

#[tokio::test]
async fn an_upgrade_that_fails_after_the_switch_is_served_runs_on_disconnect_once_as_lost() {
    let app = start().await;
    let hooks = app.hooks.clone();
    let Handshake::Switch(switch) = app.table.handshake(head("/paired", |_| {}), None).await else {
        panic!("the connection phase refused a valid upgrade request");
    };
    let id = hooks.last_connected();
    // hyper's shape: the upgrade future fails when the 101 cannot be written.
    switch.serve(async move {
        write_the_101_to_a_departed_client().await;
        Err::<Upgraded, BoxError>("the 101 could not be written".into())
    });
    app.stop().await;
    assert_eq!(hooks_of(&hooks, id), vec![Hook::Connected(id), Hook::Disconnected(id, DisconnectReason::Lost)]);
}

#[tokio::test]
async fn a_failed_101_before_the_connection_phase_runs_no_hook() {
    let app = start().await;
    let hooks = app.hooks.clone();
    let Handshake::Switch(dropped) = app.table.handshake(head("/loose", |_| {}), None).await else {
        panic!("a valid upgrade request was refused");
    };
    let Handshake::Switch(failed) = app.table.handshake(head("/loose", |_| {}), None).await else {
        panic!("a valid upgrade request was refused");
    };
    write_the_101_to_a_departed_client().await;
    drop(dropped);
    failed.serve(async move { Err::<Upgraded, BoxError>("the 101 could not be written".into()) });
    app.stop().await;
    assert_eq!(hooks.all(), Vec::new(), "a hook ran for a connection whose connection phase never began");
}

/// The connection holding `path`'s one slot, shown by an answered message, and its id.
async fn hold_the_slot(app: &Running, path: &str) -> (WebSocketStream<DuplexStream>, ConnId) {
    let Handshake::Switch(first) = app.table.handshake(head(path, |_| {}), None).await else {
        panic!("{path}: a valid upgrade request was refused");
    };
    let (server, mut holder) = pipe().await;
    first.serve(async move { Ok::<_, BoxError>(Upgraded::from_futures(server.compat())) });
    let message = json!({ "event": "echo", "id": 1, "data": "holding" }).to_string();
    holder.send(Message::text(message)).await.expect("the message was sent");
    within("the holder's reply", holder.next()).await.expect("the connection ended").expect("a read failed");
    (holder, app.hooks.last_connected())
}

/// The close code `ws`'s server sends first, read to the end of the connection, which sends the
/// client's answering Close the server waits for.
async fn close_code(what: &str, ws: &mut WebSocketStream<DuplexStream>) -> u16 {
    let close = within(what, ws.next()).await.expect("the connection ended").expect("a read failed");
    let Message::Close(Some(frame)) = close else { panic!("{what}: expected a Close frame, got {close:?}") };
    within(what, async { while let Some(Ok(_)) = ws.next().await {} }).await;
    u16::from(frame.code)
}

/// `Retry-After` on a refusal written by a server that is not `ulo_http`'s: `HttpConfig`'s default
/// `shed_retry_after`, one second.
const SHED_RETRY_AFTER: &str = "1";

/// The `Retry-After` `refusal` is written with.
fn retry_after(refusal: Refusal) -> Option<String> {
    let response = refusal.into_response();
    response.headers().get(RETRY_AFTER).map(|value| value.to_str().expect("an ASCII header").to_owned())
}

/// Hangs up `holder` and waits for its end.
async fn hang_up(mut holder: WebSocketStream<DuplexStream>) {
    let _ = holder.close(None).await;
    within("the holder's end of the connection", async { while let Some(Ok(_)) = holder.next().await {} }).await;
}

/// `refuse = close` closes a connection over the limit with 1013 after the 101 instead, as
/// `a_full_gateway_s_connect_guard_refuses_first_and_capacity_runs_no_hook` holds.
#[tokio::test]
async fn a_connection_over_max_connections_under_refuse_handshake_is_refused_503_with_no_hook() {
    let app = start().await;
    let hooks = app.hooks.clone();
    let (holder, holding) = hold_the_slot(&app, "/paired").await;

    let Handshake::Refuse(refusal) = app.table.handshake(head("/paired", |_| {}), None).await else {
        panic!("a connection over `max_connections` under `refuse = handshake` was switched");
    };
    assert_eq!((refusal.status(), refusal.reason()), (StatusCode::SERVICE_UNAVAILABLE, "unavailable: too many connections"));
    assert_eq!(retry_after(refusal), Some(SHED_RETRY_AFTER.to_owned()), "the capacity refusal's `Retry-After`");
    hang_up(holder).await;
    app.stop().await;
    let all = hooks.all();
    assert_eq!(
        all,
        vec![Hook::Connected(holding), Hook::Disconnected(holding, DisconnectReason::ClientClose { code: 1005, reason: String::new() })],
        "a hook ran for the connection refused for capacity"
    );
}

#[tokio::test]
async fn a_full_gateway_s_connect_guard_refuses_first_and_capacity_runs_no_hook() {
    let app = start().await;
    let hooks = app.hooks.clone();
    let (holder, holding) = hold_the_slot(&app, "/capped").await;

    // Refused by the guard, which decides before a slot is asked for.
    let Handshake::Switch(guarded) = app.table.handshake(head("/capped", |head| {
        head.headers.insert(REFUSE, HeaderValue::from_static("yes"));
    }), None).await else {
        panic!("`refuse = close` switches every valid upgrade request");
    };
    let (server, mut refused) = pipe().await;
    guarded.serve(async move { Ok::<_, BoxError>(Upgraded::from_futures(server.compat())) });
    assert_eq!(close_code("the guarded connection's close", &mut refused).await, 3003, "the connect guard's refusal");

    // Admitted by the guard, then refused for capacity before `OnConnect`.
    let Handshake::Switch(over) = app.table.handshake(head("/capped", |_| {}), None).await else {
        panic!("`refuse = close` switches every valid upgrade request");
    };
    let (server, mut full) = pipe().await;
    over.serve(async move { Ok::<_, BoxError>(Upgraded::from_futures(server.compat())) });
    assert_eq!(close_code("the connection over the limit", &mut full).await, 1013);

    hang_up(holder).await;
    app.stop().await;
    assert_eq!(
        hooks.all(),
        vec![Hook::Connected(holding), Hook::Disconnected(holding, DisconnectReason::ClientClose { code: 1005, reason: String::new() })],
        "a hook ran for a connection refused by its guard or for capacity"
    );
}

/// The table's own refusal at the drain: the one a standalone server writes, the HTTP server's
/// port answering with that server's own 503 first. It comes before the connection phase, which
/// runs for no gateway once the drain has begun.
#[tokio::test]
async fn a_handshake_once_the_drain_has_begun_is_refused_503_before_the_connection_phase() {
    let app = start().await;
    let (table, hooks) = (app.table.clone(), app.hooks.clone());
    app.stop().await;
    for path in ["/plain", "/paired"] {
        let Handshake::Refuse(refusal) = table.handshake(head(path, |_| {}), None).await else {
            panic!("{path}: a handshake once the drain had begun was accepted");
        };
        assert_eq!(refusal.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert_eq!(refusal.reason(), ulo_transport::SHUTDOWN_MESSAGE, "{path}");
        assert_eq!(retry_after(refusal), Some(SHED_RETRY_AFTER.to_owned()), "{path}: the drain's 503");
    }
    assert_eq!(hooks.all(), Vec::new(), "the connection phase ran once the drain had begun");
}

/// A handshake that passes the table's drain check while the app is already draining runs its
/// connection phase under `refuse = handshake` and opens no execution: the drain's 503, as the
/// table's own drain refusal is, with no hook run. The server's `drain` is held so the app's
/// phase has advanced and the table's has not.
#[tokio::test]
async fn a_connection_phase_that_meets_the_drain_is_refused_503() {
    let hold = DrainHold::default();
    let app = start_on(GatewayDefaults::default(), Some(hold.clone())).await;
    let (table, hooks) = (app.table.clone(), app.hooks.clone());
    let stopping = tokio::spawn(app.stop());
    within("the server's drain", hold.entered.notified()).await;
    let Handshake::Refuse(refusal) = within("the handshake", table.handshake(head("/paired", |_| {}), None)).await else {
        panic!("a handshake whose connection phase met the drain was accepted");
    };
    assert_eq!((refusal.status(), refusal.reason()), (StatusCode::SERVICE_UNAVAILABLE, ulo_transport::SHUTDOWN_MESSAGE));
    assert_eq!(retry_after(refusal), Some(SHED_RETRY_AFTER.to_owned()), "the drain's 503");
    hold.release.notify_one();
    within("the app's close", stopping).await.expect("the close task panicked");
    assert_eq!(hooks.all(), Vec::new(), "the connection phase ran a hook once the app was draining");
}

/// How long the probe holds `first`'s answer when `second` does not reach its own queueing.
const HELD: Duration = Duration::from_millis(300);

/// `GatewayDefaults::max_message` bounds a gateway whose attribute sets none: a message within it
/// is answered, and one over it closes the connection with 1009.
#[tokio::test]
async fn the_defaults_max_message_closes_a_connection_over_it_with_1009() {
    let app = start_with(GatewayDefaults::default().max_message(64)).await;
    let Handshake::Switch(switch) = app.table.handshake(head("/plain", |_| {}), None).await else {
        panic!("a valid upgrade request to a gateway was refused");
    };
    let (server, mut client) = pipe().await;
    switch.serve(async move { Ok::<_, BoxError>(Upgraded::from_futures(server.compat())) });

    let short = json!({ "event": "echo", "id": 1, "data": "short" }).to_string();
    assert!(short.len() <= 64, "{short}");
    client.send(Message::text(short)).await.expect("the message was sent");
    let reply = within("the reply", client.next()).await.expect("the connection ended").expect("a read failed");
    let reply: Value = serde_json::from_str(reply.to_text().expect("a text reply")).expect("a JSON reply");
    assert_eq!(reply, json!({ "id": 1, "data": "short" }));

    let long = json!({ "event": "echo", "id": 2, "data": "x".repeat(64) }).to_string();
    client.send(Message::text(long)).await.expect("the message was sent");
    assert_eq!(close_code("the connection over `max_message`", &mut client).await, 1009);
    app.stop().await;
}

/// F420: under `max_inflight = 1` a connection's answers leave in the order their messages
/// arrived. The client sends `first` and `second` at once; the probe holds `first`'s answer before
/// its queueing until `second`'s answer is about to be queued, or for [`HELD`]. A place given back
/// before the queueing lets the read loop read `second`, whose answer is then queued first on any
/// executor; held until the queueing, `second` is not read while `first`'s answer waits, and the
/// hold runs out.
#[tokio::test]
async fn under_a_bound_of_one_a_held_answer_is_not_overtaken() {
    let second_reached = Arc::new(tokio::sync::Notify::new());
    let held = Arc::new(Mutex::new(Vec::new()));
    let hold = AnswerHold::new({
        let (second_reached, held) = (Arc::clone(&second_reached), Arc::clone(&held));
        move |event| {
            let (second_reached, held, event) = (Arc::clone(&second_reached), Arc::clone(&held), event.to_owned());
            Box::pin(async move {
                if event == "first" {
                    let overtaken = tokio::time::timeout(HELD, second_reached.notified()).await.is_ok();
                    held.lock().unwrap_or_else(PoisonError::into_inner).push(format!("first, held until {}", if overtaken { "second reached its queueing" } else { "the hold ran out" }));
                } else {
                    held.lock().unwrap_or_else(PoisonError::into_inner).push(event.clone());
                    second_reached.notify_one();
                }
            })
        }
    });
    let app = start_with(GatewayDefaults::default().answer_hold(hold)).await;
    let Handshake::Switch(switch) = app.table.handshake(head("/serial", |_| {}), None).await else {
        panic!("a valid upgrade request to a gateway was refused");
    };
    let (server, mut client) = pipe().await;
    switch.serve(async move { Ok::<_, BoxError>(Upgraded::from_futures(server.compat())) });
    for (id, event) in [(1, "first"), (2, "second")] {
        client.send(Message::text(json!({ "event": event, "id": id }).to_string())).await.expect("the message was sent");
    }

    let mut answers = Vec::new();
    for _ in 0..2 {
        let answer = within("an answer", client.next()).await.expect("the connection ended").expect("a read failed");
        answers.push(serde_json::from_str::<Value>(answer.to_text().expect("a text answer")).expect("a JSON answer"));
    }
    assert_eq!(answers, vec![json!({ "id": 1, "data": "first" }), json!({ "id": 2, "data": "second" })], "the answers left out of order");
    assert_eq!(
        held.lock().unwrap_or_else(PoisonError::into_inner).clone(),
        vec!["first, held until the hold ran out".to_owned(), "second".to_owned()],
        "`second` reached its queueing while `first`'s answer was held"
    );
    let _ = client.close(None).await;
    within("the server's end of the connection", async { while let Some(Ok(_)) = client.next().await {} }).await;
    app.stop().await;
}

/// An answer decided and held before its queueing until the drain's end cancels its execution is
/// committed: the drain cancels it with the rest and does not count it abandoned. The hold releases
/// on the cancellation itself, so the drain's end, not a wall-clock margin, orders the two.
#[tokio::test]
async fn an_answer_held_before_its_queueing_past_the_drains_end_is_not_abandoned() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let hold = AnswerHold::new({
        let entered = Arc::clone(&entered);
        move |event| {
            let (entered, event) = (Arc::clone(&entered), event.to_owned());
            Box::pin(async move {
                if event == "committed" {
                    let exec = COMMITTED.get().expect("the handler ran before its answer is queued").clone();
                    entered.notify_one();
                    exec.cancelled().await;
                }
            })
        }
    });
    let app = start_with(GatewayDefaults::default().answer_hold(hold)).await;
    let Handshake::Switch(switch) = app.table.handshake(head("/serial", |_| {}), None).await else {
        panic!("a valid upgrade request to a gateway was refused");
    };
    let (server, mut client) = pipe().await;
    switch.serve(async move { Ok::<_, BoxError>(Upgraded::from_futures(server.compat())) });
    client.send(Message::text(json!({ "event": "committed", "id": 1 }).to_string())).await.expect("the message was sent");
    within("the answer reaching its hold", entered.notified()).await;

    let reading = tokio::spawn(async move { while let Some(Ok(_)) = client.next().await {} });
    let shutdown = within("the app's close", app.handle.close(Signal::new("test"))).await.expect("shutdown reported a failure");
    assert_eq!(shutdown.abandoned, 0, "the answer was decided and committed before the drain's end");
    assert!(COMMITTED.get().is_some_and(|exec| exec.cancel_reason() == Some(ulo::CancelReason::Drain)), "and its execution was cancelled");
    within("the client's end of the connection", reading).await.expect("the reading task");
    within("serve", app.serving).await.expect("the serving task");
}

/// A streamed answer whose last frame is waiting for room in the outbound queue when the drain ends
/// is committed: the drain cancels it and does not count it abandoned. The client starts reading
/// only once the drain's end has cancelled the execution, so the drain's end, not a wall-clock
/// margin, orders the two.
#[tokio::test]
async fn a_streamed_answer_whose_last_frame_waits_for_room_past_the_drains_end_is_not_abandoned() {
    let app = start().await;
    let Handshake::Switch(switch) = app.table.handshake(head("/streamed", |_| {}), None).await else {
        panic!("a valid upgrade request to a gateway was refused");
    };
    let (server, mut client) = pipe().await;
    switch.serve(async move { Ok::<_, BoxError>(Upgraded::from_futures(server.compat())) });
    client.send(Message::text(json!({ "event": "large", "id": 1 }).to_string())).await.expect("the message was sent");
    within("the handler", STREAMING.notified()).await;
    let exec = STREAMED.get().expect("the handler ran").clone();

    let reading = tokio::spawn(async move {
        exec.cancelled().await;
        while let Some(Ok(_)) = client.next().await {}
    });
    let shutdown = within("the app's close", app.handle.close(Signal::new("test"))).await.expect("shutdown reported a failure");
    assert_eq!(shutdown.abandoned, 0, "the stream's last frame was being queued when the drain ended");
    within("the client's end of the connection", reading).await.expect("the reading task");
    within("serve", app.serving).await.expect("the serving task");
}

/// The gate a [`GatedClose`]'s close waits at until the test opens it, and the report of the
/// driver's first poll of that close.
#[derive(Default)]
struct CloseGate {
    state: Mutex<(bool, Option<Waker>)>,
    polled: tokio::sync::Notify,
}

impl CloseGate {
    fn open(&self) {
        let waker = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.0 = true;
            state.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// A server end whose close completes only once its gate opens, reporting as it drops whether its
/// close had completed and the hooks that had run by then.
struct GatedClose {
    inner: Compat<DuplexStream>,
    gate: Arc<CloseGate>,
    closed: bool,
    hooks: Hooks,
    dropped: Option<oneshot::Sender<Dropped>>,
}

/// What a [`GatedClose`] reports as it drops.
#[derive(Debug)]
struct Dropped {
    closed: bool,
    hooks: Vec<Hook>,
}

impl futures_io::AsyncRead for GatedClose {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl futures_io::AsyncWrite for GatedClose {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.gate.polled.notify_one();
        {
            let mut state = self.gate.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.0 {
                state.1 = Some(cx.waker().clone());
                return Poll::Pending;
            }
        }
        let closed = std::task::ready!(Pin::new(&mut self.inner).poll_close(cx));
        self.closed = closed.is_ok();
        Poll::Ready(closed)
    }
}

impl Drop for GatedClose {
    fn drop(&mut self) {
        if let Some(dropped) = self.dropped.take() {
            let _ = dropped.send(Dropped { closed: self.closed, hooks: self.hooks.all() });
        }
    }
}

/// Serves `switch` on `server` behind `gate`: what the I/O reports as the driver drops it.
fn serve_gated(app: &Running, switch: ulo_ws::Switch, server: DuplexStream, gate: Arc<CloseGate>) -> oneshot::Receiver<Dropped> {
    let (report, dropped) = oneshot::channel();
    let io = GatedClose { inner: server.compat(), gate, closed: false, hooks: app.hooks.clone(), dropped: Some(report) };
    switch.serve(async move { Ok::<_, BoxError>(Upgraded::from_futures(io)) });
    dropped
}

/// Waits for the driver's close of the I/O, opens its gate, and answers whether the close had
/// completed when the I/O was dropped.
async fn closed_before_its_drop(gate: &CloseGate, dropped: oneshot::Receiver<Dropped>) -> bool {
    within("the driver's close of the upgraded I/O", gate.polled.notified()).await;
    gate.open();
    within("the upgraded I/O's drop", dropped).await.expect("the I/O reports its drop").closed
}

/// The reason `on_disconnect` received, once it has run. Sleeps between reads, so a paused clock
/// advances to the bound.
async fn disconnected(hooks: &Hooks) -> DisconnectReason {
    within("on_disconnect", async {
        loop {
            let why = hooks.all().into_iter().find_map(|hook| match hook {
                Hook::Disconnected(_, why) => Some(why),
                Hook::Connected(_) => None,
            });
            if let Some(why) = why {
                return why;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
}

/// Once the WebSocket has ended, the driver closes the upgraded I/O and drops it only after that
/// close completes, a close that is pending included: over TLS the close is what writes
/// `close_notify` (`tests/tls_close.rs`).
#[tokio::test]
async fn the_driver_waits_for_the_upgraded_io_s_close_before_dropping_it() {
    let app = start().await;
    let Handshake::Switch(switch) = app.table.handshake(head("/plain", |_| {}), None).await else {
        panic!("a valid upgrade request to a gateway was refused");
    };
    let (server, mut client) = pipe().await;
    let gate = Arc::new(CloseGate::default());
    let dropped = serve_gated(&app, switch, server, Arc::clone(&gate));
    within("the client's Close", client.close(None)).await.expect("the Close was written");
    assert!(closed_before_its_drop(&gate, dropped).await, "the driver dropped the upgraded I/O before its close completed");
    within("the client's end of the connection", async { while let Some(Ok(_)) = client.next().await {} }).await;
    app.stop().await;
}

/// A connection refused after its 101 closes its upgraded I/O the same way.
#[tokio::test]
async fn a_connection_refused_after_its_101_closes_its_upgraded_io_before_dropping_it() {
    let app = start().await;
    let Handshake::Switch(switch) = app.table.handshake(head("/capped", |head| {
        head.headers.insert(REFUSE, HeaderValue::from_static("yes"));
    }), None).await else {
        panic!("`refuse = close` switches every valid upgrade request");
    };
    let (server, mut client) = pipe().await;
    let gate = Arc::new(CloseGate::default());
    let dropped = serve_gated(&app, switch, server, Arc::clone(&gate));
    let close = within("the refusal", client.next()).await.expect("the connection ended").expect("a read failed");
    assert!(matches!(close, Message::Close(Some(ref frame)) if u16::from(frame.code) == 3003), "expected the guard's 3003, got {close:?}");
    within("the client's answer", client.flush()).await.expect("the answer was written");
    assert!(closed_before_its_drop(&gate, dropped).await, "the driver dropped the upgraded I/O before its close completed");
    app.stop().await;
}

/// The deadline tests' `pong_timeout`: the time a peer is given to answer the server's Close, and
/// the transport's close with it. Shorter than [`CLOSE_GRACE`], so it is the bound that ends them.
const CLOSE_WAIT: Duration = Duration::from_millis(200);

/// The most a transport's close may linger once the WebSocket has ended, whatever `pong_timeout`
/// allows: `ulo-ws`'s `CLOSE_GRACE`, the grace the table's close gives the connections.
const CLOSE_GRACE: Duration = Duration::from_millis(500);

/// A `pong_timeout` longer than [`CLOSE_GRACE`].
const LONG_WAIT: Duration = Duration::from_secs(10);

/// A connection to `path` whose transport's close never completes: the client's end, and what the
/// I/O reports as the driver drops it.
async fn ungated(app: &Running, path: &str, edit: impl FnOnce(&mut Parts)) -> (WebSocketStream<DuplexStream>, oneshot::Receiver<Dropped>) {
    let Handshake::Switch(switch) = app.table.handshake(head(path, edit), None).await else {
        panic!("a valid upgrade request to {path} was refused");
    };
    let (server, client) = pipe().await;
    let dropped = serve_gated(app, switch, server, Arc::new(CloseGate::default()));
    (client, dropped)
}

/// The server's Close off `client`, its code: the client's answer is queued and not written.
async fn server_close(client: &mut WebSocketStream<DuplexStream>) -> u16 {
    loop {
        match within("the server's Close", client.next()).await.expect("the connection ended").expect("a read failed") {
            Message::Close(Some(frame)) => return u16::from(frame.code),
            Message::Close(None) => panic!("the server's Close carries no code"),
            _ => {}
        }
    }
}

/// How long after the server's Close the driver dropped an I/O whose close never completes, and
/// the hooks that had run by then.
async fn held_after(closed: tokio::time::Instant, dropped: oneshot::Receiver<Dropped>) -> (Duration, Vec<Hook>) {
    let dropped = within("the upgraded I/O's drop", dropped).await.expect("the I/O reports its drop");
    assert!(!dropped.closed, "a close that never completes reported completing");
    (closed.elapsed(), dropped.hooks)
}

/// The deadline the server's Close starts bounds the transport's close as well: a peer answering
/// late, then reading nothing more, holds the connection until `pong_timeout` after the server's
/// Close, not `pong_timeout` after its answer.
#[tokio::test(start_paused = true)]
async fn a_late_answer_leaves_the_transport_s_close_what_is_left_of_the_close_deadline() {
    let app = start_with(GatewayDefaults::default().pong_timeout(ulo::Bound::After(CLOSE_WAIT))).await;
    let (mut client, dropped) = ungated(&app, "/plain", |_| {}).await;
    client.send(Message::text(json!({ "event": "kick", "id": 1 }).to_string())).await.expect("the message was sent");
    assert_eq!(server_close(&mut client).await, KICKED);
    let closed = tokio::time::Instant::now();
    tokio::time::sleep(CLOSE_WAIT / 2).await;
    within("the client's answer", client.flush()).await.expect("the answer was written");
    let (held, _) = held_after(closed, dropped).await;
    assert!(held >= CLOSE_WAIT && held < CLOSE_WAIT * 3 / 2, "the connection outlived the server's Close by {held:?}");
    app.stop().await;
}

/// The same deadline on a connection refused after its 101.
#[tokio::test(start_paused = true)]
async fn a_late_answer_to_a_refusal_leaves_the_transport_s_close_what_is_left_of_the_close_deadline() {
    let app = start_with(GatewayDefaults::default().pong_timeout(ulo::Bound::After(CLOSE_WAIT))).await;
    let (mut client, dropped) = ungated(&app, "/capped", |head| {
        head.headers.insert(REFUSE, HeaderValue::from_static("yes"));
    })
    .await;
    assert_eq!(server_close(&mut client).await, 3003, "the connect guard's refusal");
    let closed = tokio::time::Instant::now();
    tokio::time::sleep(CLOSE_WAIT / 2).await;
    within("the client's answer", client.flush()).await.expect("the answer was written");
    let (held, _) = held_after(closed, dropped).await;
    assert!(held >= CLOSE_WAIT && held < CLOSE_WAIT * 3 / 2, "the connection outlived the server's Close by {held:?}");
    app.stop().await;
}

/// A peer that never answers the server's Close holds the connection for `pong_timeout` in all:
/// once the deadline has passed, the transport's close is polled once and not waited for, and
/// `on_disconnect` runs after the drop.
#[tokio::test(start_paused = true)]
async fn a_peer_never_answering_the_close_is_dropped_at_the_close_deadline() {
    let app = start_with(GatewayDefaults::default().pong_timeout(ulo::Bound::After(CLOSE_WAIT))).await;
    let (mut client, dropped) = ungated(&app, "/loose", |_| {}).await;
    client.send(Message::text(json!({ "event": "kick", "id": 1 }).to_string())).await.expect("the message was sent");
    assert_eq!(server_close(&mut client).await, KICKED);
    let (held, at_drop) = held_after(tokio::time::Instant::now(), dropped).await;
    assert!(held >= CLOSE_WAIT && held < CLOSE_WAIT * 3 / 2, "the connection outlived the server's Close by {held:?}");
    assert!(at_drop.iter().all(|hook| matches!(hook, Hook::Connected(_))), "`on_disconnect` ran before the drop: {at_drop:?}");
    assert_eq!(disconnected(&app.hooks).await, DisconnectReason::ServerClose { code: KICKED });
    app.stop().await;
}

/// A close deadline that has already passed still gives the transport's close its one poll: a
/// close that completes at once completes before the drop.
#[tokio::test(start_paused = true)]
async fn a_passed_close_deadline_still_polls_the_transport_s_close_once() {
    let app = start_with(GatewayDefaults::default().pong_timeout(ulo::Bound::After(CLOSE_WAIT))).await;
    let Handshake::Switch(switch) = app.table.handshake(head("/plain", |_| {}), None).await else {
        panic!("a valid upgrade request to a gateway was refused");
    };
    let (server, mut client) = pipe().await;
    let gate = Arc::new(CloseGate::default());
    gate.open();
    let dropped = serve_gated(&app, switch, server, gate);
    client.send(Message::text(json!({ "event": "kick", "id": 1 }).to_string())).await.expect("the message was sent");
    assert_eq!(server_close(&mut client).await, KICKED);
    let dropped = within("the upgraded I/O's drop", dropped).await.expect("the I/O reports its drop");
    assert!(dropped.closed, "the driver dropped the upgraded I/O without polling its close");
    app.stop().await;
}

/// A connection ending with no close handshake under way, the server's 1002 for a protocol error
/// sent without waiting for an answer, gives the transport's close `pong_timeout` of its own.
#[tokio::test(start_paused = true)]
async fn a_connection_ending_without_a_close_handshake_gives_its_transport_s_close_pong_timeout() {
    let app = start_with(GatewayDefaults::default().pong_timeout(ulo::Bound::After(CLOSE_WAIT))).await;
    let (mut client, dropped) = ungated(&app, "/loose", |_| {}).await;
    // A masked text frame with RSV1 set, which no negotiated extension defines.
    client.get_mut().write_all(&[0xC1, 0x80, 0, 0, 0, 0]).await.expect("the frame was written");
    assert_eq!(server_close(&mut client).await, 1002, "the protocol error's Close");
    let (held, at_drop) = held_after(tokio::time::Instant::now(), dropped).await;
    assert!(held >= CLOSE_WAIT && held < CLOSE_WAIT * 3 / 2, "the connection outlived the server's Close by {held:?}");
    assert!(at_drop.iter().all(|hook| matches!(hook, Hook::Connected(_))), "`on_disconnect` ran before the drop: {at_drop:?}");
    assert_eq!(disconnected(&app.hooks).await, DisconnectReason::ProtocolError);
    app.stop().await;
}

/// Under `pong_timeout = Unbounded` a transport's close that never completes still ends at
/// `CLOSE_GRACE`: a peer that stopped reading does not hold the socket until the app closes.
#[tokio::test(start_paused = true)]
async fn an_unbounded_pong_timeout_bounds_the_transport_s_close_at_the_close_grace() {
    let app = start_with(GatewayDefaults::default().pong_timeout(ulo::Bound::Unbounded)).await;
    let (mut client, dropped) = ungated(&app, "/loose", |_| {}).await;
    client.get_mut().write_all(&[0xC1, 0x80, 0, 0, 0, 0]).await.expect("the frame was written");
    assert_eq!(server_close(&mut client).await, 1002, "the protocol error's Close");
    let (held, at_drop) = held_after(tokio::time::Instant::now(), dropped).await;
    assert!(held >= CLOSE_GRACE && held < CLOSE_GRACE * 3 / 2, "the connection outlived the server's Close by {held:?}");
    assert!(at_drop.iter().all(|hook| matches!(hook, Hook::Connected(_))), "`on_disconnect` ran before the drop: {at_drop:?}");
    assert_eq!(disconnected(&app.hooks).await, DisconnectReason::ProtocolError);
    app.stop().await;
}

/// A `pong_timeout` longer than `CLOSE_GRACE` gives a connection that ended with no close
/// handshake the grace and no more.
#[tokio::test(start_paused = true)]
async fn a_long_pong_timeout_bounds_the_transport_s_close_at_the_close_grace() {
    let app = start_with(GatewayDefaults::default().pong_timeout(ulo::Bound::After(LONG_WAIT))).await;
    let (mut client, dropped) = ungated(&app, "/loose", |_| {}).await;
    client.get_mut().write_all(&[0xC1, 0x80, 0, 0, 0, 0]).await.expect("the frame was written");
    assert_eq!(server_close(&mut client).await, 1002, "the protocol error's Close");
    let (held, _) = held_after(tokio::time::Instant::now(), dropped).await;
    assert!(held >= CLOSE_GRACE && held < CLOSE_GRACE * 3 / 2, "the connection outlived the server's Close by {held:?}");
    app.stop().await;
}

/// The same bound on a connection whose peer answered the server's Close at once: what is left of
/// a long close deadline does not extend the transport's close past `CLOSE_GRACE`.
#[tokio::test(start_paused = true)]
async fn a_long_close_deadline_leaves_the_transport_s_close_the_close_grace() {
    let app = start_with(GatewayDefaults::default().pong_timeout(ulo::Bound::After(LONG_WAIT))).await;
    let (mut client, dropped) = ungated(&app, "/plain", |_| {}).await;
    client.send(Message::text(json!({ "event": "kick", "id": 1 }).to_string())).await.expect("the message was sent");
    assert_eq!(server_close(&mut client).await, KICKED);
    within("the client's answer", client.flush()).await.expect("the answer was written");
    let (held, _) = held_after(tokio::time::Instant::now(), dropped).await;
    assert!(held >= CLOSE_GRACE && held < CLOSE_GRACE * 3 / 2, "the connection outlived the client's answer by {held:?}");
    app.stop().await;
}

/// The grace counts from the start of the transport's close, not from the server's Close: a peer
/// answering 400 ms late under a long close deadline holds the connection for those 400 ms and
/// then the whole grace.
#[tokio::test(start_paused = true)]
async fn a_late_answer_under_a_long_close_deadline_gives_the_transport_s_close_the_whole_grace() {
    let app = start_with(GatewayDefaults::default().pong_timeout(ulo::Bound::After(LONG_WAIT))).await;
    let (mut client, dropped) = ungated(&app, "/plain", |_| {}).await;
    client.send(Message::text(json!({ "event": "kick", "id": 1 }).to_string())).await.expect("the message was sent");
    assert_eq!(server_close(&mut client).await, KICKED);
    let closed = tokio::time::Instant::now();
    let late = Duration::from_millis(400);
    tokio::time::sleep(late).await;
    within("the client's answer", client.flush()).await.expect("the answer was written");
    let (held, _) = held_after(closed, dropped).await;
    assert!(held >= late + CLOSE_GRACE && held < late + CLOSE_GRACE * 3 / 2, "the connection outlived the server's Close by {held:?}");
    app.stop().await;
}
