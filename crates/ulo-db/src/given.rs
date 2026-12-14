use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use ulo::Runtime;

thread_local! {
    static GIVEN: RefCell<Option<Arc<dyn Runtime>>> = const { RefCell::new(None) };
}

/// The app's runtime, while a [`Store`](crate::Store) method or a [`Migrations`](crate::Migrations)
/// or [`MigrationLock`](crate::MigrationLock) method of the module is being polled; `None` anywhere
/// else, whatever runtime the thread has entered.
///
/// A store that must run work on the app's runtime itself, as `ulo-db-diesel` runs blocking
/// work, reads it here instead of looking one up from the thread. The value is the one the module
/// ran the call on, so it is the app's runtime and never a lookup that succeeds on some other one.
/// Only the poll of the method's own future sees it: a task the method spawns, or a thread it
/// starts, does not, so a method that needs the runtime there takes a clone first.
pub fn given_runtime() -> Option<Arc<dyn Runtime>> {
    GIVEN.with(|given| given.borrow().clone())
}

/// `future`, polled with `runtime` as [`given_runtime`]. The module wraps every store call this
/// way; a test of a store's own internals wraps its future the same way to stand where the module
/// would put it.
pub fn scoped<F: Future>(runtime: Arc<dyn Runtime>, future: F) -> Scoped<F> {
    Scoped { runtime, future: Box::pin(future) }
}

/// The future [`scoped`] returns.
pub struct Scoped<F> {
    runtime: Arc<dyn Runtime>,
    future: Pin<Box<F>>,
}

/// Puts the previous value back when a poll ends, an unwinding one included.
struct Restore(Option<Arc<dyn Runtime>>);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        let _ = GIVEN.try_with(|given| *given.borrow_mut() = previous);
    }
}

impl<F: Future> Future for Scoped<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let previous = GIVEN.with(|given| given.borrow_mut().replace(Arc::clone(&self.runtime)));
        let _restore = Restore(previous);
        self.future.as_mut().poll(cx)
    }
}

