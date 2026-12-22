//! The application every scenario runs: one controller, a global error handler, a CORS entry, a
//! scoped entry over `/guarded/*`, the echo upgrade handler where the host takes upgrades, and the
//! probe the scenarios read what a handler recorded from.

use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use futures_channel::oneshot;
use futures_util::stream::{self, BoxStream};
use futures_util::{AsyncReadExt, AsyncWriteExt, StreamExt};
use serde::{Deserialize, Serialize};
use ulo::{
    AnyErrorHandler, BoxError, BoxFuture, CancelReason, Dep, ErrorHandler, Module, ModuleDef, ModuleIdentity, Runtime,
    StreamOutcome, Timer, controller, handlers, injectable,
};
use ulo_http::embed::EmbedLimits;
use ulo_http::{
    Cors, Event, Host, Http, HttpBody, HttpCx, Json, MaxBody, Path, PreDispatch, Query, Request, Response, Sse,
    StatusCode, UpgradeHandler, Upgrades, WithHeaders,
};
use ulo_transport::{CallError, Classify, ErrorKind, IntoReply, Valid, Validate};

/// The origin the CORS entry admits.
pub const ORIGIN: &str = "https://suite.example";

/// The value a host puts in its own request store from the `x-host-value` header, read back by
/// `GET /host-value` as `Host<HostValue>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostValue(pub String);

/// The header a host copies into [`HostValue`].
pub const HOST_VALUE_HEADER: &str = "x-host-value";

/// How long `GET /endless` stays idle after its first event, before it writes every 100 ms.
pub(crate) const IDLE: Duration = Duration::from_millis(600);

pub(crate) struct SuiteModule {
    pub(crate) limits: EmbedLimits,
}

impl Module for SuiteModule {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.value(Probe::default());
        m.controller::<Suite>();
        let reshape: Arc<AnyErrorHandler<Http>> = Arc::new(Reshape);
        m.enhancer::<AnyErrorHandler<Http>>().value(reshape);
        m.provide::<KeyGate>();
        m.meta::<PreDispatch>().apply_value(Cors::new().allow_origin(ORIGIN)).apply_for::<KeyGate>(["/guarded/*"]);
        // A host declared without `upgrades` refuses any upgrade handler in `prepare`.
        if self.limits.upgrades() {
            m.meta::<Upgrades>().register(Echo::default());
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Page {
    pub page: u32,
}

#[derive(Debug, Deserialize, Serialize, Validate)]
pub struct Item {
    #[validate(length(min = 1, max = 8))]
    pub name: String,
}

/// The error `GET /fail` and the SSE stream's second item return, classified `conflict` and
/// reshaped to `forbidden` by [`Reshape`].
#[derive(Debug, Classify)]
#[classify(conflict)]
pub struct SuiteError;

impl fmt::Display for SuiteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the suite refused")
    }
}

impl Error for SuiteError {}

/// The error `GET /recover` returns, classified `not_found`, which [`Substitute`] answers with a
/// value of its own.
#[derive(Debug, Classify)]
#[classify(not_found)]
pub struct Shortage;

impl fmt::Display for Shortage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the suite has none left")
    }
}

impl Error for Shortage {}

/// The item [`Substitute`] answers a [`Shortage`] with.
pub(crate) const SPARE: &str = "spare";

/// `GET /recover`'s error handler: a [`Shortage`] is answered with the JSON item named [`SPARE`],
/// anything else passes on.
pub struct Substitute;

impl ErrorHandler<Http> for Substitute {
    async fn handle(&self, err: BoxError, cx: &HttpCx) -> Result<Response, BoxError> {
        let short = err.downcast_ref::<Shortage>().is_some()
            || err.downcast_ref::<CallError>().is_some_and(|call| call.source_as::<Shortage>().is_some());
        if !short {
            return Err(err);
        }
        Ok(Json(Item { name: SPARE.to_owned() }).into_reply(cx)?)
    }
}

#[controller]
pub struct Suite;

#[handlers]
impl Suite {
    #[ulo_http::get("/hit")]
    fn hit(&self) -> &'static str {
        "hit"
    }

    #[ulo_http::get("/page")]
    fn page(&self, page: Query<Page>) -> String {
        page.0.page.to_string()
    }

    #[ulo_http::post("/json")]
    fn json(&self, item: Json<Item>) -> Json<Item> {
        item
    }

    #[ulo_http::post("/small")]
    #[meta(MaxBody(16))]
    fn small(&self, item: Json<Item>) -> Json<Item> {
        item
    }

    #[ulo_http::post("/valid")]
    fn valid(&self, item: Valid<Json<Item>>) -> Json<Item> {
        item.into_inner()
    }

    #[ulo_http::get("/fail")]
    fn fail(&self) -> Result<String, SuiteError> {
        Err(SuiteError)
    }

    #[ulo_http::get("/recover")]
    #[error_handlers(value = Substitute)]
    fn recover(&self) -> Result<String, Shortage> {
        Err(Shortage)
    }

    #[ulo_http::get("/sse")]
    fn sse(&self) -> Sse<stream::Iter<std::vec::IntoIter<Result<Event, SuiteError>>>> {
        Sse::new(stream::iter(vec![Ok(Event::default().data("one")), Err(SuiteError)]))
    }

    #[ulo_http::get("/endless")]
    fn endless(&self, cx: HttpCx, probe: Dep<Probe>, timer: Dep<dyn Timer>) -> Sse<BoxStream<'static, Event>> {
        let probe = Probe::clone(&probe);
        let exec = cx.exec().clone();
        cx.exec().on_stream_end(move |outcome| probe.record(outcome, exec.cancel_reason()));
        let first = stream::once(async { Event::default().data("start") });
        let idle = stream::once({
            let timer = timer.clone();
            async move {
                timer.sleep(IDLE).await;
                Event::default().data("awake")
            }
        });
        let ticks = stream::unfold(timer, |timer| async move {
            timer.sleep(Duration::from_millis(100)).await;
            Some((Event::default().data("tick"), timer))
        });
        Sse::new(first.chain(idle).chain(ticks).boxed())
    }

    #[ulo_http::get("/echo/{name}")]
    fn echo(&self, name: Path<String>) -> String {
        name.0
    }

    /// The event `one`, then `two` once the test opens the gate: a host that holds frames back
    /// until the response ends never delivers the first before the gate opens.
    #[ulo_http::get("/gated")]
    fn gated(&self, probe: Dep<Probe>) -> Sse<BoxStream<'static, Event>> {
        let gate = probe.gate.take();
        let first = stream::once(async { Event::default().data("one") });
        let second = stream::once(async move {
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            Event::default().data("two")
        });
        Sse::new(first.chain(second).boxed())
    }

    /// Held until the scenario releases it, then answers "released": the call a client leaves
    /// before its head is produced. [`HeldWatch`] records the cancellation reason it is dropped
    /// with when it never answers.
    #[ulo_http::get("/held")]
    async fn held(&self, cx: HttpCx, probe: Dep<Probe>) -> &'static str {
        let released = probe.hold();
        let mut watch = HeldWatch { probe: Probe::clone(&probe), exec: cx.exec().clone(), answered: false };
        let _ = released.await;
        watch.answered = true;
        "released"
    }

    #[ulo_http::get("/guarded/hit")]
    fn guarded(&self) -> &'static str {
        "guarded"
    }

    #[ulo_http::get("/host-value")]
    fn host_value(&self, value: Host<HostValue>) -> String {
        value.0.0
    }

    /// Two `Set-Cookie` values, each its own field line.
    #[ulo_http::get("/cookies")]
    fn cookies(&self) -> WithHeaders<&'static str> {
        WithHeaders::new("cookies").header("set-cookie", "a=1; Path=/").header("set-cookie", "b=2; Path=/")
    }

    /// 204 carrying a body of known length, which the client must never read.
    #[ulo_http::get("/no-content")]
    fn no_content(&self) -> Response {
        let mut response = Response::new(HttpBody::from(LEAK));
        *response.status_mut() = StatusCode::NO_CONTENT;
        response
    }

    /// 204 carrying a streaming body, which the client must never read either.
    #[ulo_http::get("/no-content/stream")]
    fn no_content_stream(&self) -> Response {
        let chunks = stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from_static(LEAK.as_bytes()))]);
        let mut response = Response::new(HttpBody::stream(chunks));
        *response.status_mut() = StatusCode::NO_CONTENT;
        response
    }

    /// A 205 whose handler sets the framing headers itself: `Content-Length: 4` beside a 4-byte
    /// body, or `Transfer-Encoding: chunked`.
    #[ulo_http::get("/reset/{framing}")]
    fn reset(&self, framing: Path<String>) -> Response {
        let mut response = Response::new(HttpBody::from(LEAK));
        *response.status_mut() = StatusCode::RESET_CONTENT;
        let (name, value) = match framing.0.as_str() {
            "length" => (http::header::CONTENT_LENGTH, http::HeaderValue::from(LEAK.len())),
            _ => (http::header::TRANSFER_ENCODING, http::HeaderValue::from_static("chunked")),
        };
        response.headers_mut().insert(name, value);
        response
    }

    /// The status `code` names, with the text `status`.
    #[ulo_http::get("/status/{code}")]
    fn status(&self, code: Path<u16>) -> Result<(StatusCode, &'static str), SuiteError> {
        StatusCode::from_u16(code.0).map(|status| (status, "status")).map_err(|_| SuiteError)
    }

    /// A header value holding CR LF, which the reply refuses where it is built.
    #[ulo_http::get("/crlf")]
    fn crlf(&self) -> WithHeaders<&'static str> {
        WithHeaders::new("split").header("x-split", "a\r\ninjected: yes")
    }

    /// Two header values beyond ASCII: [`UTF8_VALUE`], valid UTF-8, and [`LATIN1_VALUE`], a byte
    /// RFC 9110 §5.5 admits as obs-text that is no UTF-8.
    #[ulo_http::get("/obs-text")]
    fn obs_text(&self) -> Response {
        let mut response = Response::new(HttpBody::from("obs-text"));
        response.headers_mut().insert("x-utf8", http::HeaderValue::from_bytes(UTF8_VALUE).expect("obs-text is a valid value"));
        response.headers_mut().insert("x-latin1", http::HeaderValue::from_bytes(LATIN1_VALUE).expect("obs-text is a valid value"));
        response
    }
}

/// The body the 204 and 205 handlers write, which no client may read.
pub(crate) const LEAK: &str = "LEAK";

/// `café` as UTF-8.
pub(crate) const UTF8_VALUE: &[u8] = b"caf\xc3\xa9";

/// `café` as Latin-1, `0xE9` being obs-text and no UTF-8.
pub(crate) const LATIN1_VALUE: &[u8] = b"caf\xe9";

/// The header [`KeyGate`] admits a request on.
pub(crate) const KEY_HEADER: &str = "x-suite-key";

/// The scoped entry over `/guarded/*`: 401 unless the request carries [`KEY_HEADER`].
#[injectable]
pub(crate) struct KeyGate;

impl ulo_http::middleware::Middleware for KeyGate {
    async fn handle(&self, req: Request, next: ulo_http::middleware::Next<'_>) -> Result<Response, BoxError> {
        if !req.headers().contains_key(KEY_HEADER) {
            return Err(CallError::unauthorized("SuiteKey").into());
        }
        next.run(req).await
    }
}

/// The global error handler: a [`SuiteError`] becomes a `forbidden` error, anything else passes on.
pub struct Reshape;

impl ErrorHandler<Http> for Reshape {
    async fn handle(&self, err: BoxError, _cx: &HttpCx) -> Result<Response, BoxError> {
        let ours = err.downcast_ref::<SuiteError>().is_some()
            || err.downcast_ref::<CallError>().is_some_and(|call| call.source_as::<SuiteError>().is_some());
        if ours {
            return Err(Box::new(CallError::new(ErrorKind::Forbidden, "reshaped by the suite")));
        }
        Err(err)
    }
}

type Ends = Arc<Mutex<Vec<(StreamOutcome, Option<CancelReason>)>>>;

/// What the app's handlers record for a scenario to read: each end of `GET /endless`, as the
/// stream's outcome and the execution's cancellation reason read then, and the calls `GET /held`
/// took. It also holds the gate `GET /gated` waits on.
#[derive(Clone)]
pub struct Probe {
    ends: Ends,
    held: Arc<Mutex<Held>>,
    pub(crate) gate: Gate,
}

impl Default for Probe {
    fn default() -> Self {
        Probe { ends: Arc::default(), held: Arc::default(), gate: Gate::new() }
    }
}

/// The calls `GET /held` has taken: how many entered, the cancellation reason of each dropped
/// before it answered, and the senders that release the ones still held.
#[derive(Default)]
struct Held {
    entered: usize,
    dropped: Vec<Option<CancelReason>>,
    release: Vec<oneshot::Sender<()>>,
}

/// Records the execution's cancellation reason when `GET /held` is dropped before it answers.
struct HeldWatch {
    probe: Probe,
    exec: ulo::ExecutionRef,
    answered: bool,
}

impl Drop for HeldWatch {
    fn drop(&mut self) {
        if !self.answered {
            self.probe.held().dropped.push(self.exec.cancel_reason());
        }
    }
}

/// The gate `GET /gated` waits on after its first event: runtime-free, so any host's runtime
/// drives it. Taken by the one request that waits.
#[derive(Clone)]
pub(crate) struct Gate {
    waiting: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    open: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl Gate {
    fn new() -> Self {
        let (open, waiting) = oneshot::channel();
        Gate { waiting: Arc::new(Mutex::new(Some(waiting))), open: Arc::new(Mutex::new(Some(open))) }
    }

    fn take(&self) -> Option<oneshot::Receiver<()>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// Lets `GET /gated` write its second event.
    pub(crate) fn open(&self) {
        if let Some(open) = self.open.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = open.send(());
        }
    }
}

impl Probe {
    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one `GET /held` call in, answering the receiver that releases it.
    fn hold(&self) -> oneshot::Receiver<()> {
        let (release, released) = oneshot::channel();
        let mut held = self.held();
        held.entered += 1;
        held.release.push(release);
        released
    }

    /// How many `GET /held` calls have entered the handler.
    pub(crate) fn held_entered(&self) -> usize {
        self.held().entered
    }

    /// The cancellation reason of each `GET /held` call dropped before it answered.
    pub(crate) fn held_dropped(&self) -> Vec<Option<CancelReason>> {
        self.held().dropped.clone()
    }

    /// Lets every `GET /held` call still held answer.
    pub(crate) fn release_held(&self) {
        for release in std::mem::take(&mut self.held().release) {
            let _ = release.send(());
        }
    }

    fn record(&self, outcome: StreamOutcome, reason: Option<CancelReason>) {
        self.ends.lock().unwrap_or_else(PoisonError::into_inner).push((outcome, reason));
    }

    /// Whether a stream was cut off by a disconnect.
    pub(crate) fn disconnected(&self) -> bool {
        self.ends.lock().unwrap_or_else(PoisonError::into_inner).iter().any(|(outcome, reason)| {
            matches!(outcome, StreamOutcome::CutOff(_))
                && (*outcome == StreamOutcome::CutOff(Some(CancelReason::Disconnected))
                    || *reason == Some(CancelReason::Disconnected))
        })
    }
}

/// The upgrade handler at `/echo`: answers 101 naming `websocket`, then writes back whatever the
/// client sends on the upgraded connection, on a task of the app's runtime. No WebSocket framing
/// is spoken; the scenario checks the hand-off of the connection, not the protocol.
#[derive(Default)]
struct Echo {
    /// The app's runtime, taken when the server prepares.
    runtime: OnceLock<Arc<dyn Runtime>>,
}

impl UpgradeHandler for Echo {
    fn paths(&self, _app: &ulo::AppHandle) -> Vec<std::borrow::Cow<'static, str>> {
        vec!["/echo".into()]
    }

    fn prepare(&self, app: &ulo::AppHandle) -> Result<(), BoxError> {
        let runtime = app.runtime().ok_or("the suite's app has no runtime for the echo's connections")?;
        let _ = self.runtime.set(Arc::clone(runtime));
        Ok(())
    }

    fn upgrade(&self, req: Request) -> BoxFuture<'static, Response> {
        let runtime = self.runtime.get().cloned();
        Box::pin(async move {
            let Some(pending) = req.upgrade else {
                let mut response = Response::new(HttpBody::from("the host handed over no upgrade"));
                *response.status_mut() = StatusCode::BAD_REQUEST;
                return response;
            };
            let Some(runtime) = runtime else {
                let mut response = Response::new(HttpBody::from("the echo was not prepared"));
                *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
                return response;
            };
            drop(runtime.spawn(Box::pin(async move {
                let Ok(mut io) = pending.await else { return };
                let mut buffer = [0u8; 64];
                while let Ok(read) = io.read(&mut buffer).await {
                    if read == 0 || io.write_all(&buffer[..read]).await.is_err() || io.flush().await.is_err() {
                        return;
                    }
                }
            })));
            let mut response = Response::new(HttpBody::empty());
            *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
            let headers = response.headers_mut();
            headers.insert(http::header::CONNECTION, http::HeaderValue::from_static("upgrade"));
            headers.insert(http::header::UPGRADE, http::HeaderValue::from_static("websocket"));
            response
        })
    }
}
