//! What the tests share: a smol executor run by the test's thread and one more, the app's runtime
//! on it, a counting runtime, a runtime whose aborts wait for a gate, and a bounded wait.

#![allow(dead_code)]

use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use ulo::{BoxFuture, RuntimeTask, Spawn, TaskHandle, Timer};
use ulo_runtime_smol::{Executor, Smol};

/// How long any one step may take.
pub const PATIENCE: Duration = Duration::from_secs(5);

/// Runs `test` with a `Smol` runtime on an executor of its own, run by this thread and one more.
pub fn on_smol<F, Fut>(test: F) -> Fut::Output
where
    F: FnOnce(Smol) -> Fut,
    Fut: Future,
{
    let smol = Smol::new(Arc::new(Executor::new())).with_workers(1);
    smol.block_on(test(smol.clone())).expect("the OS starts the workers")
}

/// `fut`'s output, or a failure naming `what` once [`PATIENCE`] has passed.
pub async fn within<F: Future>(what: &str, fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let mut expired = pin!(async_io::Timer::after(PATIENCE));
    poll_fn(|cx| {
        if let Poll::Ready(output) = fut.as_mut().poll(cx) {
            return Poll::Ready(output);
        }
        if expired.as_mut().poll(cx).is_ready() {
            panic!("{what} did not happen within {PATIENCE:?}");
        }
        Poll::Pending
    })
    .await
}

/// A runtime counting each task it is handed.
#[derive(Clone)]
pub struct Counting {
    pub smol: Smol,
    pub spawned: Arc<AtomicUsize>,
}

impl Counting {
    pub fn new(smol: Smol) -> Counting {
        Counting { smol, spawned: Arc::default() }
    }

    pub fn spawned(&self) -> usize {
        self.spawned.load(Ordering::SeqCst)
    }
}

impl Timer for Counting {
    fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
        self.smol.sleep(d)
    }

    fn now(&self) -> Instant {
        self.smol.now()
    }

    fn try_sleep(&self, d: Duration) -> BoxFuture<'static, Result<(), ulo::Refused>> {
        Timer::try_sleep(&self.smol, d)
    }
}

/// The aborts a [`Lingering`] runtime has been asked for, in the order asked, each held until the
/// gate lets it through.
#[derive(Default)]
pub struct Gate {
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    open: bool,
    held: Vec<Held>,
    waiting: Vec<Waker>,
}

/// One abort the gate holds. `released` is set under the gate's lock, so a `poll_ended` that reads
/// it unset has registered its waker before the release takes the wakers.
struct Held {
    task: Arc<Mutex<TaskHandle>>,
    released: Arc<AtomicBool>,
}

impl Gate {
    /// Lets every abort held through, and each later one at once.
    pub fn open(&self) {
        let (held, waiting) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.open = true;
            let held = std::mem::take(&mut state.held);
            held.iter().for_each(|held| held.released.store(true, Ordering::SeqCst));
            (held, std::mem::take(&mut state.waiting))
        };
        for held in held {
            held.task.lock().unwrap_or_else(PoisonError::into_inner).abort();
        }
        waiting.into_iter().for_each(Waker::wake);
    }

    /// How many aborts the gate is holding.
    pub fn held(&self) -> usize {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).held.len()
    }

    /// Lets the first abort held through and goes on holding the rest.
    pub fn release_first(&self) {
        let (first, waiting) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.held.is_empty() {
                return;
            }
            let first = state.held.remove(0);
            first.released.store(true, Ordering::SeqCst);
            (first, std::mem::take(&mut state.waiting))
        };
        first.task.lock().unwrap_or_else(PoisonError::into_inner).abort();
        waiting.into_iter().for_each(Waker::wake);
    }
}

/// A runtime on which an abort takes effect only once its [`Gate`] lets it through: until then
/// an aborted task runs on and its handle has not ended, as a task does whose future another
/// thread is polling when the abort arrives.
#[derive(Clone)]
pub struct Lingering {
    pub smol: Smol,
    pub gate: Arc<Gate>,
}

impl Lingering {
    pub fn new(smol: Smol) -> Lingering {
        Lingering { smol, gate: Arc::default() }
    }
}

struct LingeringTask {
    inner: Arc<Mutex<TaskHandle>>,
    gate: Arc<Gate>,
    /// `None` until aborted; then whether the gate has let the abort through.
    released: Option<Arc<AtomicBool>>,
}

impl RuntimeTask for LingeringTask {
    fn abort(&mut self) {
        if self.released.is_some() {
            return;
        }
        let mut state = self.gate.state.lock().unwrap_or_else(PoisonError::into_inner);
        let released = Arc::new(AtomicBool::new(state.open));
        self.released = Some(Arc::clone(&released));
        if state.open {
            drop(state);
            self.inner.lock().unwrap_or_else(PoisonError::into_inner).abort();
        } else {
            state.held.push(Held { task: Arc::clone(&self.inner), released });
        }
    }

    fn poll_ended(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if let Some(released) = &self.released {
            let mut state = self.gate.state.lock().unwrap_or_else(PoisonError::into_inner);
            if !released.load(Ordering::SeqCst) {
                state.waiting.push(cx.waker().clone());
                return Poll::Pending;
            }
        }
        Pin::new(&mut *self.inner.lock().unwrap_or_else(PoisonError::into_inner)).poll(cx).map(drop)
    }

    fn detach(self: Box<Self>) {}
}

impl Timer for Lingering {
    fn sleep(&self, d: Duration) -> BoxFuture<'static, ()> {
        self.smol.sleep(d)
    }

    fn now(&self) -> Instant {
        self.smol.now()
    }

    fn try_sleep(&self, d: Duration) -> BoxFuture<'static, Result<(), ulo::Refused>> {
        Timer::try_sleep(&self.smol, d)
    }
}

impl Spawn for Lingering {
    fn spawn(&self, fut: BoxFuture<'static, ()>) -> TaskHandle {
        TaskHandle::launch(fut, |wrapped| LingeringTask {
            inner: Arc::new(Mutex::new(self.smol.spawn(wrapped))),
            gate: Arc::clone(&self.gate),
            released: None,
        })
    }

    fn try_spawn(&self, fut: BoxFuture<'static, ()>) -> Result<TaskHandle, ulo::Refused> {
        Ok(self.spawn(fut))
    }

    fn spawn_blocking(&self, work: Box<dyn FnOnce() + Send>) -> TaskHandle {
        self.smol.spawn_blocking(work)
    }
}

impl Spawn for Counting {
    fn spawn(&self, fut: BoxFuture<'static, ()>) -> TaskHandle {
        self.spawned.fetch_add(1, Ordering::SeqCst);
        self.smol.spawn(fut)
    }

    fn try_spawn(&self, fut: BoxFuture<'static, ()>) -> Result<TaskHandle, ulo::Refused> {
        self.spawned.fetch_add(1, Ordering::SeqCst);
        Spawn::try_spawn(&self.smol, fut)
    }

    fn spawn_blocking(&self, work: Box<dyn FnOnce() + Send>) -> TaskHandle {
        self.smol.spawn_blocking(work)
    }
}
