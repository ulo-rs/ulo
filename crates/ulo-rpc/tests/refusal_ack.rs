//! A request the server answers without running its handler has its delivery acknowledged once
//! the answer is sent: over the in-flight limit, once the drain began, and for a pattern nothing
//! handles once the drain began. A broker redelivering it would run a call its caller was told was
//! refused. A refusal that fails to send leaves the delivery unsettled, its caller told nothing.
//!
//! The frames are fed to the server through a scripted link, each delivery's `Ack` reporting how
//! it was settled.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::stream;
use tokio::sync::{Notify, mpsc, oneshot};
use ulo::{App, AppHandle, BoxError, Module, ModuleDef, ModuleIdentity, Runtime, Signal, controller, handlers};
use ulo_rpc::link::Inbound;
use ulo_rpc::{Ack, CallHeaders, Capabilities, Codec, Data, Delivery, DeliveryMode, Frame, Link, Outbound, ReplyPath, Subscription};
use ulo_transport::{Classify, Count, ErrorKind};

const PATIENCE: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct Never;

impl std::fmt::Display for Never {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("never")
    }
}

impl std::error::Error for Never {}

impl Classify for Never {
    fn classify(&self) -> ErrorKind {
        ErrorKind::Internal
    }
}

static HELD: Notify = Notify::const_new();
static RELEASE: Notify = Notify::const_new();

#[controller]
struct Handlers;

#[handlers]
impl Handlers {
    #[ulo_rpc::message("refusal.hold")]
    async fn hold(&self) -> Result<u32, Never> {
        HELD.notify_one();
        RELEASE.notified().await;
        Ok(1)
    }

    #[ulo_rpc::message("refusal.plain")]
    async fn plain(&self) -> Result<u32, Never> {
        Ok(2)
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Handlers>();
    }
}

/// A link whose inbound stream the test feeds.
struct Scripted(Mutex<Option<Inbound>>);

impl Link for Scripted {
    const NAME: &'static str = "scripted";

    fn capabilities(&self) -> Capabilities {
        Capabilities::new(DeliveryMode::Addressed).codec(Codec::Json)
    }

    async fn listen(&self, _patterns: &[Subscription]) -> Result<Inbound, BoxError> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take().ok_or_else(|| "the scripted link listened twice".into())
    }

    async fn connect(&self, _runtime: &Arc<dyn Runtime>) -> Result<Outbound, BoxError> {
        Err("the scripted link has no client side".into())
    }

    async fn drain(&self) {}

    async fn close(&self) -> Result<(), BoxError> {
        Ok(())
    }
}

/// A request for `pattern`, the receiver of the frames the server writes back, and the receiver of
/// its settlement: `true` acknowledged, `false` rejected, and a closed channel unsettled.
fn request(id: u64, pattern: &str) -> (Delivery, mpsc::UnboundedReceiver<Frame>, oneshot::Receiver<bool>) {
    let (frames, written) = mpsc::unbounded_channel();
    let reply = ReplyPath::new(move |frame: Frame| {
        let sent = frames.send(frame).map_err(BoxError::from);
        Box::pin(async move { sent })
    });
    let (settle, settled) = oneshot::channel();
    let ack = Ack::new(move |accepted| {
        let _ = settle.send(accepted);
    });
    let frame = Frame::req(id, pattern, CallHeaders::new(), Data::new(b"null".as_slice()));
    (Delivery { frame, reply: Some(reply), ack }, written, settled)
}

struct Serving {
    deliveries: mpsc::UnboundedSender<Delivery>,
    handle: AppHandle,
    serving: tokio::task::JoinHandle<()>,
}

async fn serve(max_inflight: Count) -> Serving {
    let (deliveries, mut receiver) = mpsc::unbounded_channel::<Delivery>();
    let inbound: Inbound = Box::pin(stream::poll_fn(move |cx| receiver.poll_recv(cx)));
    let app = App::builder(Root)
        .runtime(ulo_runtime_tokio::Tokio::current())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects")
        .bind(ulo_rpc::Server::new(Scripted(Mutex::new(Some(inbound)))).max_inflight(max_inflight))
        .listen()
        .await
        .expect("the server binds");
    let handle = app.handle();
    let serving = tokio::spawn(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    });
    Serving { deliveries, handle, serving }
}

/// Sends `pattern` as request `id` and answers the frame written back and how the delivery was
/// settled.
async fn refused(serving: &Serving, id: u64, pattern: &str) -> (Option<Frame>, Result<bool, oneshot::error::RecvError>) {
    let (delivery, mut frames, settled) = request(id, pattern);
    serving.deliveries.send(delivery).expect("the server reads its link");
    let answer = tokio::time::timeout(PATIENCE, frames.recv()).await.expect("the refusal in time");
    let settled = tokio::time::timeout(PATIENCE, settled).await.expect("the settlement in time");
    (answer, settled)
}

async fn close(serving: Serving) {
    let Serving { deliveries, handle, serving } = serving;
    drop(deliveries);
    let _ = tokio::time::timeout(PATIENCE, handle.close(Signal::new("test"))).await.expect("close finished in time");
    let _ = tokio::time::timeout(PATIENCE, serving).await.expect("serve ended in time");
}

/// Begins the app's close and returns once its drain has begun.
async fn draining(serving: &Serving) -> tokio::task::JoinHandle<()> {
    let closing = tokio::spawn({
        let close = serving.handle.close(Signal::new("test"));
        async move {
            let _ = close.await;
        }
    });
    tokio::time::timeout(PATIENCE, serving.handle.draining()).await.expect("the drain began in time");
    closing
}

#[tokio::test(flavor = "current_thread")]
async fn a_request_shed_over_the_in_flight_limit_is_acknowledged() {
    let serving = serve(Count::Max(1)).await;
    let (held, _held_frames, _held_settled) = request(1, "refusal.hold");
    serving.deliveries.send(held).expect("the server reads its link");
    tokio::time::timeout(PATIENCE, HELD.notified()).await.expect("the first call reached its handler");

    let (answer, settled) = refused(&serving, 2, "refusal.hold").await;
    assert!(matches!(answer, Some(Frame::Err { id: 2, .. })), "the call over the bound was answered {answer:?}");
    assert_eq!(settled, Ok(true), "the shed request's delivery was not acknowledged");

    RELEASE.notify_one();
    close(serving).await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_request_refused_during_the_drain_is_acknowledged() {
    let serving = serve(Count::Unlimited).await;
    let closing = draining(&serving).await;

    let (answer, settled) = refused(&serving, 1, "refusal.plain").await;
    let Some(Frame::Err { id: 1, error, .. }) = &answer else { panic!("the call during the drain was answered {answer:?}") };
    assert_eq!((error.kind, error.message.as_str()), (ErrorKind::Unavailable, ulo_transport::SHUTDOWN_MESSAGE));
    assert_eq!(settled, Ok(true), "the refused request's delivery was not acknowledged");

    drop(serving.deliveries);
    let _ = tokio::time::timeout(PATIENCE, closing).await.expect("close finished in time");
    let _ = tokio::time::timeout(PATIENCE, serving.serving).await.expect("serve ended in time");
}

#[tokio::test(flavor = "current_thread")]
async fn a_request_for_an_unhandled_pattern_refused_during_the_drain_is_acknowledged() {
    let serving = serve(Count::Unlimited).await;
    let closing = draining(&serving).await;

    let (answer, settled) = refused(&serving, 1, "refusal.nowhere").await;
    let Some(Frame::Err { id: 1, error, .. }) = &answer else { panic!("the call during the drain was answered {answer:?}") };
    assert_eq!((error.kind, error.message.as_str()), (ErrorKind::Unavailable, ulo_transport::SHUTDOWN_MESSAGE));
    assert_eq!(settled, Ok(true), "the refused request's delivery was not acknowledged");

    drop(serving.deliveries);
    let _ = tokio::time::timeout(PATIENCE, closing).await.expect("close finished in time");
    let _ = tokio::time::timeout(PATIENCE, serving.serving).await.expect("serve ended in time");
}

#[tokio::test(flavor = "current_thread")]
async fn a_refusal_that_fails_to_send_leaves_its_delivery_unsettled() {
    let serving = serve(Count::Unlimited).await;
    let closing = draining(&serving).await;

    let (settle, settled) = oneshot::channel();
    let ack = Ack::new(move |accepted| {
        let _ = settle.send(accepted);
    });
    let reply = ReplyPath::new(|_frame: Frame| Box::pin(async { Err(BoxError::from("the reply path is gone")) }));
    let frame = Frame::req(1, "refusal.plain", CallHeaders::new(), Data::new(b"null".as_slice()));
    serving.deliveries.send(Delivery { frame, reply: Some(reply), ack }).expect("the server reads its link");
    let settled = tokio::time::timeout(PATIENCE, settled).await.expect("the delivery was let go in time");
    assert!(settled.is_err(), "a refusal its caller never received settled the delivery: {settled:?}");

    drop(serving.deliveries);
    let _ = tokio::time::timeout(PATIENCE, closing).await.expect("close finished in time");
    let _ = tokio::time::timeout(PATIENCE, serving.serving).await.expect("serve ended in time");
}
