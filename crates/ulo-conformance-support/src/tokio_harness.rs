//! The runtime half of a link on tokio.

use std::future::Future;

use ulo_runtime_tokio::Tokio;

use crate::Harness;

/// Tokio as a suite's [`Harness`]: each scenario on a multi-thread tokio runtime of its own, built
/// with every driver enabled, and a scenario run through
/// [`block_on_one_thread`](Harness::block_on_one_thread) on a current-thread runtime of its own.
///
/// [`runtime`](Harness::runtime) is `Tokio::current()`, which panics outside a tokio runtime. A
/// runtime that fails to build fails the scenario through
/// [`startup_failed!`](macro@crate::startup_failed).
pub struct OnTokio;

impl Harness for OnTokio {
    type Runtime = Tokio;

    fn runtime() -> Tokio {
        Tokio::current()
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|error| crate::startup_failed!("a tokio runtime for the scenario: {error}"))
            .block_on(fut)
    }

    fn block_on_one_thread<F: Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|error| crate::startup_failed!("a current-thread tokio runtime for the scenario: {error}"))
            .block_on(fut)
    }
}
