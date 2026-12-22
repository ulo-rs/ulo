//! The harness pieces the conformance suites share: the runtime half a suite's scenarios run on
//! ([`Harness`]), the [`Budget`] a scenario waits within, startup failures written to files
//! ([`startup_failed!`]), the [`Slots`] that bound how many scenarios hold an environment at once,
//! and the TCP [`relay`].
//!
//! A link, store or runtime author does not depend on this crate: `ulo-rpc-conformance` and
//! `ulo-db-conformance` re-export what their `Broker` and `Host` implementations name. A crate
//! writing a suite of its own, with a stamping macro and scenarios, depends on this one:
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.3"
//! # `smol` for `OnSmol`, as below; `tokio` for `OnTokio`.
//! ulo-conformance-support = { version = "=0.1.0-alpha.3", features = ["smol"] }
//! ```
//!
//! # Cargo features
//!
//! None is on by default, and the crate then names no runtime.
//!
//! - `tokio`: `OnTokio`, a [`Harness`] running each scenario on a multi-thread tokio runtime of its
//!   own.
//! - `smol`: `OnSmol`, a [`Harness`] running each scenario on an `async-executor` `Executor` of its
//!   own, and the `starvation` module's harness.
//!
//! # How the pieces fit
//!
//! A suite's [`Harness`] is its runtime half: the app's runtime, which every server and client in a
//! scenario runs on and every wait and task of the scenario's own goes through, and a `block_on`
//! each scenario runs inside, beside a one-thread `block_on` for the scenario that shows a connect
//! does not stall its thread. The [`relay`] runs on threads of its own, on `std` sockets, so it
//! carries a client whichever harness runs the scenario.
//!
//! A suite's stamping macro declares one `static` [`Slots`] and writes one `#[test]` per scenario,
//! each holding a slot before its environment starts and running the scenario through
//! [`Harness::block_on`]:
//!
//! ```
//! use std::num::NonZeroUsize;
//!
//! use ulo::Timer;
//! use ulo_conformance_support::{Budget, Harness, OnSmol, Slots};
//!
//! static SLOTS: Slots = Slots::new();
//!
//! async fn scenario<H: Harness>(budget: Budget) {
//!     H::runtime().sleep(budget.settle / 100).await;
//! }
//!
//! // The body of one stamped test: at most four scenarios hold an environment at once.
//! let _slot = SLOTS.hold(NonZeroUsize::new(4));
//! OnSmol::block_on(scenario::<OnSmol>(Budget::default()));
//! ```
//!
//! A host short of memory bounds how many scenarios hold an environment at once by setting
//! [`PARALLEL_VAR`], `ULO_CONFORMANCE_PARALLEL`, to a positive integer: the bound is the smaller of
//! it and the suite's own declared bound, or it alone when the suite declares none. Unset or empty,
//! it bounds nothing, and libtest's `--test-threads` still applies on top of either.
//!
//! ```text
//! ULO_CONFORMANCE_PARALLEL=6 cargo test -p ulo-rpc-rabbitmq --features integration --test conformance
//! ```

#![warn(missing_docs)]

use std::error::Error;
use std::future::Future;
use std::time::Duration;

use ulo::Runtime;

mod failures;
pub mod relay;
mod slots;
#[cfg(feature = "smol")]
mod smol_harness;
#[cfg(feature = "smol")]
pub mod starvation;
#[cfg(feature = "tokio")]
mod tokio_harness;

pub use failures::{failures_dir, startup_failed};
pub use slots::{Slot, Slots};
/// `ulo::testing::ScriptedTimer`, a clock a test moves by hand, re-exported for suite code that
/// names it through this crate.
pub use ulo::testing::ScriptedTimer;
#[cfg(feature = "smol")]
pub use smol_harness::OnSmol;
#[cfg(feature = "tokio")]
pub use tokio_harness::OnTokio;

/// The environment variable through which a host bounds how many scenarios of one suite hold an
/// environment at once: the smaller of its value and the suite's own declared bound applies. Unset
/// or empty, it bounds nothing. A value that is not a positive integer fails every scenario through
/// [`startup_failed!`].
pub const PARALLEL_VAR: &str = "ULO_CONFORMANCE_PARALLEL";

/// `error` and every source under it, joined by `: `, for a failure message: a scenario that fails
/// while its environment starts says what failed, the broker's container, the server's bind or the
/// client's connect, and why. A source whose text the message already carries is not repeated.
///
/// ```
/// use std::fmt;
///
/// #[derive(Debug)]
/// struct Bind(std::io::Error);
///
/// impl fmt::Display for Bind {
///     fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
///         f.write_str("the server did not bind")
///     }
/// }
///
/// impl std::error::Error for Bind {
///     fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
///         Some(&self.0)
///     }
/// }
///
/// let error = Bind(std::io::Error::other("address in use"));
/// assert_eq!(ulo_conformance_support::report(&error), "the server did not bind: address in use");
/// ```
pub fn report(error: &(dyn Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let line = cause.to_string();
        if !text.contains(&line) {
            text.push_str(": ");
            text.push_str(&line);
        }
        source = cause.source();
    }
    text
}

/// Reports a scenario skipped because its host or link declares the capability it needs absent:
/// writes one line, ``skipped `<scenario>`: declared without `<capability>`: <reason>``, to the
/// process's standard error, which libtest does not capture, so the line is in the run's output
/// whether the test passes or fails. The caller returns from the scenario afterwards, and libtest
/// counts it as passed.
pub fn skipped(scenario: &str, capability: &str, reason: &str) {
    use std::io::Write;
    // One write, so the line is not split by another test thread's output.
    let line = format!("skipped `{scenario}`: declared without `{capability}`: {reason}\n");
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// Fails a scenario whose environment did not start, as `panic!` with the same arguments would,
/// after writing the message to a file of its own under [`failures_dir`]; the panic names the file.
/// Every startup path in a suite fails through it, and a suite's environment implementation's own
/// startup should too, so the cause survives a runner that keeps only part of the test output.
///
/// Takes `format!` arguments and has type `!`, so it fits any arm that has to produce a value.
///
/// # Panics
///
/// Always, with the message and the path written to, or the reason nothing was written.
///
/// ```no_run
/// use ulo_conformance_support::startup_failed;
///
/// let port: u16 = "none".parse().unwrap_or_else(|error| startup_failed!("the broker's port: {error}"));
/// # let _ = port;
/// ```
#[macro_export]
macro_rules! startup_failed {
    ($($arg:tt)+) => {
        $crate::startup_failed(::std::format!($($arg)+))
    };
}

/// The runtime a suite's scenarios run on, as the suite drives it: the app's runtime and the
/// executor each scenario is run to its end on.
///
/// A link or store on tokio names `OnTokio` (feature `tokio`), one on smol `OnSmol` (feature
/// `smol`). A runtime neither covers implements this trait itself. The stamped tests call
/// [`block_on`](Self::block_on) or [`block_on_one_thread`](Self::block_on_one_thread) once per
/// scenario from the test's thread, and the scenario calls [`runtime`](Self::runtime) from inside
/// the future either one runs. A scenario run through `block_on` may also call
/// `block_on_one_thread` on a thread it spawns, for an app whose start can deadlock a one-thread
/// runtime: the scenario's own runtime keeps the server and the scenario's wait running.
pub trait Harness: Send + Sync + 'static {
    /// The app's runtime: every server and client a scenario starts runs on it, and the scenario's
    /// own sleeps, timeouts and tasks go through it.
    type Runtime: Runtime;

    /// A runtime value, taken wherever a scenario needs one: on the thread `block_on` runs and on
    /// every thread running the tasks the runtime spawns while it does. `OnTokio` panics on a
    /// thread inside no tokio runtime, `OnSmol` on one running no `Smol` executor.
    fn runtime() -> Self::Runtime;

    /// Runs `fut` to its end from a plain `#[test]` thread, on an executor that runs the tasks the
    /// runtime spawns while `fut` waits. Each scenario calls it once.
    fn block_on<F: Future>(fut: F) -> F::Output;

    /// [`block_on`](Self::block_on) on the calling thread alone: `fut` and every task the runtime
    /// spawns while it waits are polled there and nowhere else, so work that blocks the thread
    /// polling it stalls every one of them. The scenario that shows a link's connect and bind do
    /// not stall that thread runs through it, and fails on a harness that polls a task elsewhere.
    fn block_on_one_thread<F: Future>(fut: F) -> F::Output;
}

/// How long a scenario waits on its environment: the broker, server or database a suite's
/// scenarios run against. A suite reads the fields its scenarios wait on, and the database suite
/// reads no [`boot`](Self::boot).
///
/// The default is a 5 s `boot`, a 500 ms `settle`, a 10 s `recovery` and a 50 ms `stall`. The type
/// is `#[non_exhaustive]`: build one with [`new`](Self::new) and
/// [`with_stall`](Self::with_stall).
///
/// ```
/// use std::time::Duration;
///
/// use ulo_conformance_support::Budget;
///
/// // A broker container slow to boot and to recover, on a host often descheduled.
/// let budget = Budget::new(Duration::from_secs(60), Duration::from_secs(1), Duration::from_secs(30))
///     .with_stall(Duration::from_millis(100));
/// assert_eq!(budget.settle, Duration::from_secs(1));
/// ```
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// From `start` until the server answers its first call.
    pub boot: Duration,
    /// For an effect nothing answers for to show: in the RPC suite an event handled or a
    /// subscription in place, in the database suite a health reading turned.
    pub settle: Duration,
    /// From the end of an outage until the environment answers again: after `Broker::disrupt` in
    /// the RPC suite, after `Host::restore` in the database suite.
    pub recovery: Duration,
    /// The longest the scenario's thread may go without polling a task that is due, while the code
    /// under test connects on a harness's one thread: 50 ms unless
    /// [`with_stall`](Self::with_stall) sets another. [`new`](Self::new) leaves it at 50 ms
    /// whatever the other three are: a server slow to answer is waited on, not blocked on, so it
    /// is no reason to stall the thread, and a client handle whose drop blocks for 100 ms has to
    /// fail on the slowest server too.
    pub stall: Duration,
}

/// [`Budget::stall`] unless a host sets another.
const STALL: Duration = Duration::from_millis(50);

impl Budget {
    /// A budget of `boot`, `settle` and `recovery`, its [`stall`](Self::stall) at 50 ms.
    pub const fn new(boot: Duration, settle: Duration, recovery: Duration) -> Self {
        Budget { boot, settle, recovery, stall: STALL }
    }

    /// The budget with its [`stall`](Self::stall) set, for a host whose thread is descheduled for
    /// longer than 50 ms while it is busy.
    pub const fn with_stall(self, stall: Duration) -> Self {
        Budget { stall, ..self }
    }
}

impl Default for Budget {
    fn default() -> Self {
        Budget::new(Duration::from_secs(5), Duration::from_millis(500), Duration::from_secs(10))
    }
}
