//! The runtime half of a link on smol.

use std::future::Future;
use std::sync::Arc;

use ulo_runtime_smol::{Executor, Smol};

use crate::Harness;

/// The threads running a scenario's executor beside the test's own.
const WORKERS: usize = 3;

/// smol as a suite's [`Harness`]: each scenario on an `async-executor` `Executor` of its own, run
/// by the test's thread and three more through `Smol::block_on`, so a task may be polled on
/// another thread than the one that spawned it, and finds the runtime there too; the scenario that
/// runs on one thread runs its executor on the test's thread alone. No tokio runtime runs.
///
/// # Panics
///
/// [`runtime`](Harness::runtime) panics outside [`block_on`](Harness::block_on) and
/// [`block_on_one_thread`](Harness::block_on_one_thread), on a thread running no scenario's
/// executor. [`block_on`](Harness::block_on) also panics when the OS refuses one of its worker
/// threads; [`block_on_one_thread`](Harness::block_on_one_thread) starts none.
pub struct OnSmol;

impl Harness for OnSmol {
    type Runtime = Smol;

    fn runtime() -> Smol {
        Smol::current().expect("`runtime()` is called inside `block_on`, on a thread running the scenario's executor")
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        Smol::new(Arc::new(Executor::new())).with_workers(WORKERS).block_on(fut).expect("the OS starts the workers")
    }

    fn block_on_one_thread<F: Future>(fut: F) -> F::Output {
        Smol::new(Arc::new(Executor::new())).block_on(fut).expect("the OS starts the workers")
    }
}
