//! A one-shot, runtime-free notification with a waker list, and the two public futures built on
//! it: cancellation of one execution, and the app's stop-accepting notice.

use std::future::Future;
use std::ops::Deref;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

/// Fires once and stays fired. Every listener registered before or after the fire resolves.
#[derive(Default)]
pub(crate) struct Notify {
    fired: AtomicBool,
    waiters: Mutex<Waiters>,
}

/// One slot per pending listener, so a listener polled many times before the fire, such as a
/// `Cancelled` raced in a loop, replaces its own waker instead of growing the list.
#[derive(Default)]
struct Waiters {
    slots: Vec<Option<Waker>>,
    free: Vec<usize>,
}

impl Notify {
    pub(crate) fn new() -> Self {
        Notify::default()
    }

    pub(crate) fn fire(&self) {
        if self.fired.swap(true, Ordering::AcqRel) {
            return;
        }
        // `fired` is set before the lock is taken, and a listener re-checks it under the lock
        // before registering, so no waker can be pushed after this take.
        let slots = {
            let mut waiters = self.waiters();
            waiters.free.clear();
            std::mem::take(&mut waiters.slots)
        };
        // Woken outside the lock: an executor may poll the listener inside `wake`.
        for waker in slots.into_iter().flatten() {
            waker.wake();
        }
    }

    pub(crate) fn is_fired(&self) -> bool {
        self.fired.load(Ordering::Acquire)
    }

    pub(crate) fn listen(&self) -> Listen<'_> {
        Listen { notify: Source::Borrowed(self), slot: None }
    }

    /// A listener that holds the `Notify` itself, for a future that outlives its caller's borrow.
    pub(crate) fn listen_owned(self: &Arc<Self>) -> Listen<'static> {
        Listen { notify: Source::Owned(Arc::clone(self)), slot: None }
    }

    fn waiters(&self) -> MutexGuard<'_, Waiters> {
        self.waiters.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Resolves once its `Notify` has fired.
pub(crate) struct Listen<'a> {
    notify: Source<'a>,
    slot: Option<usize>,
}

enum Source<'a> {
    Borrowed(&'a Notify),
    Owned(Arc<Notify>),
}

impl Deref for Source<'_> {
    type Target = Notify;

    fn deref(&self) -> &Notify {
        match self {
            Source::Borrowed(notify) => notify,
            Source::Owned(notify) => notify,
        }
    }
}

impl Future for Listen<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = &mut *self;
        if this.notify.is_fired() {
            return Poll::Ready(());
        }
        let mut waiters = this.notify.waiters();
        if this.notify.is_fired() {
            return Poll::Ready(());
        }
        match this.slot.filter(|&i| i < waiters.slots.len()) {
            Some(i) => {
                let slot = &mut waiters.slots[i];
                if !slot.as_ref().is_some_and(|waker| waker.will_wake(cx.waker())) {
                    *slot = Some(cx.waker().clone());
                }
            }
            None => {
                let waker = Some(cx.waker().clone());
                let index = match waiters.free.pop() {
                    Some(i) => {
                        waiters.slots[i] = waker;
                        i
                    }
                    None => {
                        waiters.slots.push(waker);
                        waiters.slots.len() - 1
                    }
                };
                this.slot = Some(index);
            }
        }
        Poll::Pending
    }
}

impl Drop for Listen<'_> {
    fn drop(&mut self) {
        let Some(index) = self.slot.take() else { return };
        let mut waiters = self.notify.waiters();
        // After the fire the slots were taken and the index means nothing.
        if self.notify.is_fired() {
            return;
        }
        if let Some(slot) = waiters.slots.get_mut(index) {
            *slot = None;
            waiters.free.push(index);
        }
    }
}

/// Resolves when the execution's cancellation fires, for any [`CancelReason`](crate::CancelReason):
/// a client disconnect, a cancel frame or the deadline for a call, the deadline for a standalone
/// execution, the end of the drain for either, and a `cancel()` by whoever holds it. Resolves at
/// once when it has already fired, and stays resolved.
///
/// Built by [`Execution::cancelled`](crate::Execution::cancelled), which borrows the execution, and
/// [`ExecutionRef::cancelled`](crate::ExecutionRef::cancelled), which is `'static`. Runtime-free:
/// it registers a waker and spawns nothing, and dropping it unregisters the waker. Cancellation
/// is a signal: nothing is dropped when it fires, and work that should stop races its own future
/// against this one.
///
/// ```
/// use ulo::ExecutionRef;
///
/// async fn until_cancelled(exec: ExecutionRef, work: impl Future<Output = ()>) {
///     let mut work = std::pin::pin!(work);
///     let mut cancelled = std::pin::pin!(exec.cancelled());
///     std::future::poll_fn(|cx| {
///         if cancelled.as_mut().poll(cx).is_ready() {
///             return std::task::Poll::Ready(());
///         }
///         work.as_mut().poll(cx)
///     })
///     .await;
/// }
/// ```
pub struct Cancelled<'a> {
    inner: Listen<'a>,
}

impl<'a> Cancelled<'a> {
    pub(crate) fn new(inner: Listen<'a>) -> Self {
        Cancelled { inner }
    }
}

impl Future for Cancelled<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        Pin::new(&mut self.inner).poll(cx)
    }
}

/// Resolves as the drain begins, a moment before the servers stop accepting: the core fires it, then
/// starts each server's `drain`, where an HTTP server closes idle keep-alive connections and sends
/// HTTP/2 GOAWAY if its host supports it. No execution opens from then on, so a request arriving in
/// that moment is refused, not served. It does not resolve during the before-shutdown stage.
///
/// The same notice on an execution ([`Execution::draining`](crate::Execution::draining),
/// [`ExecutionRef::draining`](crate::ExecutionRef::draining)) and on an
/// [`AppHandle`](crate::AppHandle::draining), resolving at the same moment. It also resolves when
/// the `App` value's drop, or the last `AppHandle::close` future's after it, releases the servers
/// before a shutdown closed them. Resolves at once
/// when it has already fired, and stays resolved. Runtime-free; dropping it unregisters its waker.
///
/// A background loop stops pulling work on it; a long reply stream ends on it, so the drain does
/// not wait out its window for a stream that never ends.
pub struct Draining<'a> {
    inner: Listen<'a>,
}

impl<'a> Draining<'a> {
    pub(crate) fn new(inner: Listen<'a>) -> Self {
        Draining { inner }
    }
}

impl Future for Draining<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        Pin::new(&mut self.inner).poll(cx)
    }
}
