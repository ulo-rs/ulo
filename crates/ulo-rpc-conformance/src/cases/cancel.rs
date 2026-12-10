//! Scenarios: cancel, how a streamed request read on a task of its own ends when its call ends
//! before the caller's last item, and the reason a reply to a caller the link lost cancels its call
//! with.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::{Either, join, select};
use futures_util::{StreamExt, stream};
use serde::Serialize;
use ulo::{AppHandle, Bound, BoundAddr, BoxError, CancelReason, Runtime};
use ulo_rpc::link::Inbound;
use ulo_rpc::{Capabilities, Frame, Link, Outbound, Subscription};
use ulo_transport::{Classify, Count, ErrorKind, ExtractError};

use crate::Broker;
use crate::cases::app::{
    ANSWER_WHEN_RELEASED, Fixture, Mounts, PARK, PARK_AND_ANSWER, RELEASE_SLOTS, TICKS, eventually, failed, refused_at_startup, streams,
    within,
};
use crate::rt::spawn;

const WAIT: Duration = Duration::from_secs(10);

/// Dropping a reply stream mid-stream sends `cancel`, which ends the producer's execution
/// `ClientCancelled` and stops the producer.
pub async fn mid_stream<B: Broker>() {
    let fixture = Fixture::<B>::start().await;
    if !streams(&fixture.capabilities()) {
        refused_at_startup(&fixture.broker, Mounts { streaming: true, binary: false, every_instance: false }).await;
        return fixture.stop().await;
    }
    let settle = fixture.broker.budget().settle;
    let mut ticks = fixture.rpc().stream::<_, u64>(TICKS, &()).idle_timeout(Bound::After(Duration::from_secs(10))).await.expect("the stream opens");
    for _ in 0..2 {
        within::<B, _>(Duration::from_secs(10), "a tick", ticks.next()).await.expect("the stream yields").expect("a tick arrives");
    }
    drop(ticks);
    let probe = fixture.server.probe.clone();
    assert!(eventually::<B>(settle.max(Duration::from_secs(2)), || probe.stopped()).await, "the producer kept running after `cancel`");
    assert_eq!(probe.cancelled(), Some(Some(CancelReason::ClientCancelled)));
    fixture.stop().await;
}

/// A streamed request its handler leaves for a task of its own ends there `Cancelled` when its
/// caller cancels the call before its last item: the caller left, not the server. The caller sends
/// one item and never `in_end`, and drops the call once the handler has the request.
pub async fn parked_request_after_cancel<B: Broker>() {
    let fixture = Fixture::<B>::start().await;
    if !streams(&fixture.capabilities()) {
        refused_at_startup(&fixture.broker, Mounts { streaming: true, binary: false, every_instance: false }).await;
        return fixture.stop().await;
    }
    let probe = fixture.server.probe.clone();
    let items = stream::iter([1i64]).chain(stream::pending());
    let call = async { fixture.rpc().send_stream::<_, i64>(PARK, items).timeout(WAIT).await };
    let parked = async {
        loop {
            if let Some(parked) = probe.take_parked() {
                return parked;
            }
            crate::rt::sleep::<B>(Duration::from_millis(20)).await;
        }
    };
    let parked = match within::<B, _>(WAIT, "the handler's taking the request", select(Box::pin(call), Box::pin(parked))).await {
        Either::Right((parked, call)) => {
            drop(call);
            parked
        }
        Either::Left((answer, _)) => panic!("the call was answered before its handler had the request: {answer:?}"),
    };
    let read: Vec<_> = within::<B, _>(WAIT, "the parked request's end", parked.collect()).await;
    let last = read.last().and_then(|item| item.as_ref().err()).unwrap_or_else(|| panic!("the request ended without a failure: {read:?}"));
    assert_eq!(last.classify(), ErrorKind::Cancelled, "the request's last item: {last}");
    fixture.stop().await;
}

/// A streamed request its handler leaves for a task of its own and answers before the caller's
/// last item ends there `CallEnded`, `Unavailable`: the server ended the call.
pub async fn parked_request_after_the_answer<B: Broker>() {
    let fixture = Fixture::<B>::start().await;
    if !streams(&fixture.capabilities()) {
        refused_at_startup(&fixture.broker, Mounts { streaming: true, binary: false, every_instance: false }).await;
        return fixture.stop().await;
    }
    let items = stream::iter([1i64]).chain(stream::pending());
    let answer = fixture.rpc().send_stream::<_, i64>(PARK_AND_ANSWER, items).timeout(WAIT).await;
    assert_eq!(answer.expect("the handler answers"), 0);
    let parked = fixture.server.probe.take_parked().expect("the handler left its request before it answered");
    let read: Vec<_> = within::<B, _>(WAIT, "the parked request's end", parked.collect()).await;
    let last = read.last().and_then(|item| item.as_ref().err()).unwrap_or_else(|| panic!("the request ended without a failure: {read:?}"));
    assert_eq!(last.classify(), ErrorKind::Unavailable, "the request's last item: {last}");
    fixture.stop().await;
}

/// The frame bound of the server's link in [`parked_request_over_the_frame_bound`], below the
/// client's and above the answer a TCP server writes to a frame over it.
const FRAME_BOUND: u64 = 64 * 1024;

/// An item of a streamed request: the number the parked handler reads, or text too large for the
/// server's link.
#[derive(Serialize)]
#[serde(untagged)]
enum Item {
    Number(i64),
    Text(String),
}

/// A streamed request its handler leaves for a task of its own ends there `TooLarge`, naming the
/// link's bound, when the server's link refuses one of its items for its size, and the call is
/// answered `BadRequest` with `payload_too_large`: the server ended the call, not the caller. The
/// server's link refuses frames over 64 KiB, which the client's carries; the caller sends
/// the large item once the request's first item has been read, and never `in_end`.
pub async fn parked_request_over_the_frame_bound<B: Broker>() {
    let fixture = Fixture::<B>::start().await;
    if !streams(&fixture.capabilities()) {
        refused_at_startup(&fixture.broker, Mounts { streaming: true, binary: false, every_instance: false }).await;
        return fixture.stop().await;
    }
    fixture.stop().await;
    let fixture = Fixture::<B>::start_over(Count::Default, |broker| {
        broker.link_with_max_frame(FRAME_BOUND).unwrap_or_else(|| {
            panic!("the server's link sets no frame bound below its client's (`Broker::link_with_max_frame`); declare this scenario not applicable")
        })
    })
    .await;
    let probe = fixture.server.probe.clone();
    let release = Arc::new(AtomicBool::new(false));
    let released = Arc::clone(&release);
    let large = stream::once(async move {
        while !released.load(Ordering::SeqCst) {
            crate::rt::sleep::<B>(Duration::from_millis(20)).await;
        }
        Item::Text("x".repeat(2 * usize::try_from(FRAME_BOUND).unwrap_or(usize::MAX / 2)))
    });
    let items = stream::iter([Item::Number(1)]).chain(large).chain(stream::pending());
    let call = async { fixture.rpc().send_stream::<_, i64>(PARK, items).timeout(WAIT).await };
    let read = async {
        let mut parked = loop {
            if let Some(parked) = probe.take_parked() {
                break parked;
            }
            crate::rt::sleep::<B>(Duration::from_millis(20)).await;
        };
        let first = parked.next().await;
        release.store(true, Ordering::SeqCst);
        let rest: Vec<_> = parked.collect().await;
        (first, rest)
    };
    let (answer, (first, rest)) = within::<B, _>(WAIT, "the call's answer and the parked request's end", join(call, read)).await;
    assert!(matches!(first, Some(Ok(1))), "the request's first item: {first:?}");
    match rest.as_slice() {
        [Err(error @ ExtractError::TooLarge { limit, .. })] => {
            assert_eq!(*limit, FRAME_BOUND, "the bound the request's end names: {error}");
            assert_eq!(error.classify(), ErrorKind::BadRequest, "{error}");
        }
        other => panic!("the request after its first item, which ends `TooLarge` alone: {other:?}"),
    }
    let error = failed(answer, ErrorKind::BadRequest);
    assert_eq!(error.reason(), Some("payload_too_large"), "{error:?}");
    fixture.stop().await;
}

/// The calls of a caller the link lost are cancelled `Disconnected`, not `ReplyFailed`: the link
/// delivers `cancel` with no reply path for each call it holds of that caller, and fails every
/// reply send for them with `CallerGone`. A link learns of the loss where its transport tells it:
/// TCP as the connection closes, before any reply, and Redis at a reply's `PUBLISH` reaching no
/// subscriber, which fails that send with `CallerGone` and delivers the `cancel` for the caller's
/// other calls. The server's link here withholds each such `cancel`, counting it, so a reply send
/// is the only way the server learns of the loss.
///
/// The client holds two calls in flight and `disrupt` severs it. The first call's handler answers,
/// which is where a link learning of the loss at a reply's send learns it, and that reply either
/// reads as delivered or fails with `CallerGone`. Once the link has delivered a `cancel` for the
/// second call, its handler answers, and its reply has to fail with `CallerGone`.
///
/// A link whose server never learns that a caller left, UDP's or that of a broker that does not
/// tell, reports no such `cancel` and declares this scenario not applicable.
pub async fn reply_to_a_lost_caller<B: Broker>() {
    let seen = Arc::new(LossSeen::default());
    let watched = Arc::clone(&seen);
    let fixture = Fixture::<B>::start_over(Count::Default, |broker| WithholdsLoss { link: broker.link(), seen: watched }).await;
    let budget = fixture.broker.budget();
    let probe = fixture.server.probe.clone();
    // Sent one after the other, so the server's link delivers the first call's request first.
    let mut calls = Vec::new();
    for slot in 0..RELEASE_SLOTS {
        let rpc = fixture.rpc().clone();
        calls.push(spawn::<B, _, _>(async move { rpc.request::<_, u64>(ANSWER_WHEN_RELEASED, &slot).timeout(WAIT).await }));
        assert!(eventually::<B>(WAIT, || probe.answering(slot).is_some()).await, "call {slot} did not reach its handler");
    }
    let second_id = lock(&seen.requests)[1];
    within::<B, _>(budget.recovery, "`Broker::disrupt`", fixture.broker.disrupt()).await;
    let [first, second] = [0, 1].map(|slot| probe.answering(slot).expect("the handler holds the call"));
    assert_eq!((first.cancel_reason(), second.cancel_reason()), (None, None), "a call was cancelled before its handler answered");

    probe.release(0);
    assert!(
        eventually::<B>(budget.recovery, || lock(&seen.withheld).contains(&second_id)).await,
        "the server's link delivered no `cancel` without a reply path for the severed caller's second call, withholding {:?}; a link \
         whose server cannot learn that a caller left declares this scenario not applicable",
        lock(&seen.withheld)
    );
    assert_eq!(second.cancel_reason(), None, "the second call was cancelled before its handler answered");

    probe.release(1);
    assert!(
        eventually::<B>(WAIT, || second.cancel_reason().is_some()).await,
        "the reply to a call the link reported lost did not fail: a link that delivered its `cancel` fails its replies with `CallerGone`"
    );
    assert_eq!(
        second.cancel_reason(),
        Some(CancelReason::Disconnected),
        "the reply to a call the link reported lost fails with `CallerGone`, itself or on its `source()` chain"
    );
    // A link that learns of the loss as the connection closes may not have learned it when the
    // first reply is written, which then reads as delivered.
    assert!(
        matches!(first.cancel_reason(), None | Some(CancelReason::Disconnected)),
        "the first reply to the severed caller reads as delivered or fails with `CallerGone`, got {:?}",
        first.cancel_reason()
    );
    // How the caller's side of the severed calls ends is `recovery_after_disrupt`'s.
    for call in calls {
        let _ = within::<B, _>(WAIT + budget.recovery, "the severed call's end", call).await;
    }
    fixture.stop().await;
}

/// The broker's link, its server not handed the `cancel` the link reports a lost caller with,
/// which is recorded instead. A `cancel` the caller sent carries its reply path and passes.
struct WithholdsLoss<L> {
    link: L,
    seen: Arc<LossSeen>,
}

/// The ids of the releasable handler's requests in the order the link delivered them, and of the
/// `cancel`s withheld.
#[derive(Default)]
struct LossSeen {
    requests: Mutex<Vec<u64>>,
    withheld: Mutex<Vec<u64>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<L: Link> Link for WithholdsLoss<L> {
    const NAME: &'static str = L::NAME;

    fn capabilities(&self) -> Capabilities {
        self.link.capabilities()
    }

    fn prepare(&mut self, app: &AppHandle) -> impl Future<Output = Result<(), BoxError>> + Send {
        self.link.prepare(app)
    }

    fn usable(&self) -> Result<(), BoxError> {
        self.link.usable()
    }

    fn max_inflight(&mut self, calls: Count) {
        self.link.max_inflight(calls);
    }

    fn subscribable(&self, subscriptions: &[Subscription]) -> Result<(), BoxError> {
        self.link.subscribable(subscriptions)
    }

    fn listen(&self, subscriptions: &[Subscription]) -> impl Future<Output = Result<Inbound, BoxError>> + Send {
        let listening = self.link.listen(subscriptions);
        let seen = Arc::clone(&self.seen);
        async move {
            let inbound = listening.await?;
            let passed: Inbound = inbound
                .filter(move |delivery| {
                    let loss = match &delivery.frame {
                        Frame::Cancel { id, .. } if delivery.reply.is_none() => {
                            lock(&seen.withheld).push(*id);
                            true
                        }
                        Frame::Req { id, pattern, .. } if pattern == ANSWER_WHEN_RELEASED => {
                            lock(&seen.requests).push(*id);
                            false
                        }
                        _ => false,
                    };
                    std::future::ready(!loss)
                })
                .boxed();
            Ok(passed)
        }
    }

    fn connect(&self, runtime: &Arc<dyn Runtime>) -> impl Future<Output = Result<Outbound, BoxError>> + Send {
        self.link.connect(runtime)
    }

    fn drain(&self) -> impl Future<Output = ()> + Send {
        self.link.drain()
    }

    fn close(&self) -> impl Future<Output = Result<(), BoxError>> + Send {
        self.link.close()
    }

    fn bound(&self) -> Vec<BoundAddr> {
        self.link.bound()
    }

    fn endpoint(&self) -> Option<String> {
        self.link.endpoint()
    }
}
