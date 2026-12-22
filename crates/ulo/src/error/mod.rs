//! The core's public error types, re-exported at the crate root. Code outside the core reads them
//! and builds almost none: the few an integration or a transport writes, `Permanent`,
//! `EndStream`, `PrepareError`, `PrepareEntry` and `Unreached`, have constructors or a unit
//! value, and the rest are closed by `#[non_exhaustive]` or private fields, `LookupKind` aside.
//!
//! The outcomes a caller propagates out of `main`, `StartupError`, `LoadError`, `ShutdownError`
//! and `WiringErrors`, write their `Display` text under `Debug` too, so `main` returning
//! `Box<dyn Error>` prints the report rather than the structure.
//!
//! Each type a function returns as its `Err` stays under 128 bytes, where clippy's
//! `result_large_err` fires on every function returning it; the `const` assertion beside each
//! holds the size. `ConnectError` travels boxed and carries none.

pub(crate) mod configure;
pub(crate) mod wiring;

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::construct::ConstructError;
use crate::hooks::HookKind;
use crate::key::{BindingKind, KeyName};
use crate::module::{ModuleName, colliding_names};
use crate::redact::{PanicMessage, Redacted};
use crate::signal::Signal;
use crate::timer::BoxError;
use crate::type_name::{TypeName, short_type_name};

pub use configure::{ConfigureError, ConfigureErrors, PrepareEntry, PrepareError, Unreached};
pub use wiring::WiringErrors;

/// Why an application did not start: what [`App`](crate::App)'s startup phases fail with,
/// `wire` as [`Wiring`](Self::Wiring), `connect` as [`Connect`](Self::Connect), and `listen` as
/// [`Configure`](Self::Configure) or [`Bind`](Self::Bind).
///
/// `Display` writes the whole report, and `Debug` writes the same text, so `main` returning
/// `Box<dyn Error>` prints it. [`is_permanent`] tells a start that retrying cannot mend from one
/// it might, and [`is_panic`] finds a panic under it.
///
/// ```
/// use ulo::{StartupError, is_permanent};
///
/// /// The exit status a supervisor reads: `EX_CONFIG` when a restart cannot help, `EX_TEMPFAIL`
/// /// when it might.
/// fn exit_status(error: &StartupError) -> i32 {
///     match error {
///         StartupError::Wiring(report) => {
///             eprintln!("{} wiring errors", report.len());
///             78
///         }
///         other if is_permanent(other) => 78,
///         _ => 75,
///     }
/// }
/// ```
#[non_exhaustive]
pub enum StartupError {
    /// Every problem `wire()` found in the module graph, one entry each. A wiring failure is
    /// always permanent: the graph is fixed by the code.
    Wiring(WiringErrors),
    /// `connect()` failed: a construction, a readiness check, an `OnModuleInit` or
    /// `OnApplicationBootstrap` hook, or the read of the bound `dyn TraceSource` under
    /// `TraceMode::On`. The `OnModuleDestroy` hooks then ran for every binding and module that had
    /// initialized, in reverse startup order, all under `shutdown_timeout`.
    ///
    /// A pattern binds `error` and matches `*error`: stable Rust has no pattern through a `Box`.
    #[non_exhaustive]
    Connect {
        /// The failure that ended the connect walk.
        error: Box<ConnectError>,
        /// Each failure the destroy hooks recorded while undoing what had initialized, in the order
        /// they ran; empty when none failed.
        teardown: Vec<ShutdownFailure>,
    },
    /// `listen()` refused before binding anything: every failure a server's `prepare` reported,
    /// collected across every queued server, and an entry for each controller no queued server
    /// serves. Nothing binds while any entry stands, so a configuration error is always reported
    /// before a port conflict. The `OnModuleDestroy` hooks then ran for every binding and module
    /// `connect` and any `load` had initialized, as the shutdown's destroy step runs them, and what
    /// they recorded is in [`ConfigureErrors::teardown`].
    Configure(ConfigureErrors),
    /// A server's `bind` in `listen()` failed or panicked, such as a port already taken, or the app
    /// queued a server and has no `Runtime`. The servers already bound are closed, then the
    /// `OnModuleDestroy` hooks run for every binding and module `connect` and any `load` had
    /// initialized, before `listen()` returns.
    #[non_exhaustive]
    Bind {
        /// The failing server's transport marker type, such as `ulo_http::Http`. It is the one type
        /// name the headline prints, so it prints short.
        transport: TypeName,
        /// The transport's error, redacted; the message of a `bind` that panicked, which
        /// [`is_panic`] recognises; or the core's [`RuntimeMissing`], which
        /// `source.downcast_ref::<RuntimeMissing>()` tells apart.
        source: Redacted,
        /// Each failure the clean-up recorded, in the order it ran: a `ShutdownFailure::Close` for
        /// each server already bound whose `close` failed, in bind order, then a
        /// `ShutdownFailure::Hook` for each destroy hook that failed. Empty when none failed.
        teardown: Vec<ShutdownFailure>,
    },
}

const _: () = assert!(size_of::<StartupError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StartupError::Wiring(e) => fmt::Display::fmt(e, f),
            StartupError::Connect { error, teardown } => write_connect(f, error, teardown),
            StartupError::Configure(e) => fmt::Display::fmt(e, f),
            StartupError::Bind { transport, source, teardown } => {
                write!(f, "transport `{transport}` failed to bind: {source}")?;
                write_teardown(f, LISTEN_TEARDOWN, teardown)
            }
        }
    }
}

impl fmt::Debug for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Transparent: the wrapped error's text is this error's text, so its source is the wrapped
/// error's source rather than the wrapped error, which a chain reporter would print twice.
impl Error for StartupError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            StartupError::Wiring(e) => e.source(),
            StartupError::Connect { error, .. } => error.source(),
            StartupError::Configure(e) => e.source(),
            StartupError::Bind { .. } => None,
        }
    }
}

impl From<WiringErrors> for StartupError {
    fn from(e: WiringErrors) -> Self {
        StartupError::Wiring(e)
    }
}

impl From<ConfigureErrors> for StartupError {
    fn from(e: ConfigureErrors) -> Self {
        StartupError::Configure(e)
    }
}

/// The refusal of a transport on an app with no `Runtime`: `listen()` stores it in
/// [`StartupError::Bind`]'s `source` like a transport's error, where
/// `source.downcast_ref::<RuntimeMissing>()` tells it from a port already taken, and
/// [`AppHandle::mounted`](crate::AppHandle::mounted) answers it directly.
///
/// Every transport spawns its connections and calls on the app's runtime and times them on its
/// clock, so an app given `.timer(..)` alone is refused too; one that binds no transport, a job
/// or a CLI command, needs only the clock. [`is_permanent`] reads it as permanent.
#[non_exhaustive]
#[derive(Debug)]
pub struct RuntimeMissing {
    /// The transport refused: from `listen()`, the first server queued; from `mounted`, its `T`.
    pub transport: TypeName,
    /// From `listen()`, the transport of every other server queued, in the order queued, each
    /// named once and `transport` not repeated; empty from `mounted`.
    pub others: Vec<TypeName>,
}

const _: () = assert!(size_of::<RuntimeMissing>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl RuntimeMissing {
    /// The refusal of `transport` alone, as `mounted` answers it.
    pub(crate) fn new(transport: TypeName) -> Self {
        RuntimeMissing { transport, others: Vec::new() }
    }

    /// The refusal of `first` and of every transport in `queued`, each named once in the order
    /// given.
    pub(crate) fn of(first: TypeName, queued: impl IntoIterator<Item = TypeName>) -> Self {
        let mut others: Vec<TypeName> = Vec::new();
        for transport in queued {
            if transport != first && !others.contains(&transport) {
                others.push(transport);
            }
        }
        RuntimeMissing { transport: first, others }
    }
}

impl fmt::Display for RuntimeMissing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<TypeName> = std::iter::once(self.transport).chain(self.others.iter().copied()).collect();
        let full = TypeName::colliding(names.iter().copied());
        let written: Vec<String> = names.iter().map(|name| format!("`{}`", name.written(&full))).collect();
        let (noun, verb) = if written.len() == 1 { ("transport", "is") } else { ("transports", "are") };
        write!(
            f,
            "{noun} {} {verb} bound on an app with no `Runtime`; set one with `.runtime(..)`, which supplies the app's clock when none was given",
            written.join(", ")
        )
    }
}

impl Error for RuntimeMissing {}

/// A server's `prepare` that panicked, caught by `listen()` and reported as that server's
/// [`ConfigureError`], whose `source` holds it. The other servers' `prepare` still run, and
/// nothing binds. [`is_panic`] recognises it.
#[non_exhaustive]
#[derive(Debug)]
pub struct PreparePanicked {
    /// The payload, converted to a message and redacted.
    pub message: Redacted,
}

const _: () = assert!(size_of::<PreparePanicked>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for PreparePanicked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "`prepare` panicked: {}", self.message)
    }
}

impl Error for PreparePanicked {}

/// The failure that ended a connect walk: the `error` of [`StartupError::Connect`] from
/// `App::connect`, and of [`LoadError::Connect`] from `AppHandle::load`. The walk stops at the
/// first failure, so there is one.
#[non_exhaustive]
#[derive(Debug)]
pub enum ConnectError {
    /// A singleton's construction failed, panicked or timed out. A constructor's failed read of a
    /// dependency whose own construction failed names that dependency, the deepest one built.
    #[non_exhaustive]
    Construct {
        /// The binding whose construction failed.
        key: KeyName,
        /// The module that registers it.
        module: ModuleName,
        /// How the construction ended.
        reason: FailureReason,
    },
    /// A binding's readiness check (`.ready(..)` on its handle) failed after its retries.
    #[non_exhaustive]
    Readiness {
        /// The checked binding.
        key: KeyName,
        /// The module the checked binding belongs to, so two keyed modules of one type that bind
        /// one key (`StoreModule<Sqlite> @ Primary` and `@ Replica`) read apart.
        module: ModuleName,
        /// How many attempts started, the last one included.
        attempts: u32,
        /// How the last attempt ended; `TimedOut { limit: Item }` when the bound on the whole check
        /// expired; `Errored` holding a `Permanent` [`RuntimeShutDown`](crate::RuntimeShutDown)
        /// when the runtime refused a backoff or a bound. An attempt that panics, or whose error
        /// carries a [`Permanent`], ends the check at once with no further attempt.
        reason: FailureReason,
    },
    /// An `OnModuleInit` or `OnApplicationBootstrap` hook failed, panicked or timed out. The walk
    /// stops there: no later init hook runs, and no bootstrap hook after a failed init hook.
    #[non_exhaustive]
    Hook {
        /// Which hook failed.
        hook: HookKind,
        /// The binding the hook belongs to, or, for a module's own hook, the module's type and
        /// qualifier written as a key.
        key: KeyName,
        /// How the hook ended.
        reason: FailureReason,
    },
    /// Under `TraceMode::On`, the root module's `dyn TraceSource` could not be read for a reason
    /// other than its construction: it is bound per execution, or contributed as a collection. A
    /// source whose construction fails is `Construct`, and one the root module sees from two
    /// sources is refused by `wire()` as `WiringError::Ambiguous`.
    #[non_exhaustive]
    TraceSource {
        /// The module the lookup ran in, the root.
        module: ModuleName,
        /// What the lookup answered.
        error: LookupError,
    },
}

/// The connect failure, then each failure its teardown recorded: a `ShutdownFailure::Hook` of
/// `OnModuleDestroy`, `Errored` for a closure hook whose read failed or a bound the `Timer`
/// refused, `Panicked`, `TimedOut` under its own bound or `shutdown_timeout`, or `Skipped` once
/// `shutdown_timeout` had expired.
fn write_connect(f: &mut fmt::Formatter<'_>, error: &ConnectError, teardown: &[ShutdownFailure]) -> fmt::Result {
    fmt::Display::fmt(error, f)?;
    write_teardown(f, "the destroy hooks run for what had started", teardown)
}

/// What a failed `bind`'s clean-up is called in its report.
const LISTEN_TEARDOWN: &str = "closing the servers already bound and the destroy hooks run for what had started";

/// `teardown` under a heading naming the clean-up that recorded it, `what`; nothing when empty.
pub(crate) fn write_teardown(f: &mut fmt::Formatter<'_>, what: &str, teardown: &[ShutdownFailure]) -> fmt::Result {
    if teardown.is_empty() {
        return Ok(());
    }
    let count = teardown.len();
    let noun = if count == 1 { "failure" } else { "failures" };
    write!(f, "\n  {what} recorded {count} {noun}")?;
    let full = TypeName::colliding(teardown.iter().flat_map(ShutdownFailure::type_names));
    for failure in teardown {
        write!(f, "\n  × {}", failure.text(&full))?;
    }
    Ok(())
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::Construct { key, module, reason } => {
                write!(f, "failed to construct `{key}` in {module}: {reason}")
            }
            ConnectError::Readiness { key, module, attempts, reason } => {
                let noun = if *attempts == 1 { "attempt" } else { "attempts" };
                write!(f, "readiness check of `{key}` in {module} failed after {attempts} {noun}: {reason}")
            }
            ConnectError::Hook { hook, key, reason } => write!(f, "`{hook}` hook of `{key}` failed: {reason}"),
            ConnectError::TraceSource { module, error } => write!(f, "the trace source in {module} could not be read: {error}"),
        }
    }
}

impl Error for ConnectError {}

/// Why a hook, a construction, a readiness check or a transport's `close` did not complete. One
/// enum for every place one can fail, so a timeout reads the same on an init hook, a destroy
/// hook, a constructor, a check and a `close`.
#[non_exhaustive]
#[derive(Debug)]
pub enum FailureReason {
    /// Panicked: the payload, converted to a message and redacted.
    Panicked(Redacted),
    /// Ran past its bound and was dropped mid-run.
    #[non_exhaustive]
    TimedOut {
        /// The configured duration of the limit that fired.
        after: Duration,
        /// Which limit fired.
        limit: Limit,
    },
    /// Never started: `shutdown_timeout` had expired. Shutdown hooks only.
    Skipped,
    /// Returned `Err`: a construction, an init or bootstrap hook, the last attempt of a
    /// readiness check, or a transport's `close`. Also a shutdown hook written as a closure, one of
    /// whose parameters could not be read, and a bound the `Timer` refused, its runtime
    /// shut down, holding a `Permanent` [`RuntimeShutDown`](crate::RuntimeShutDown).
    Errored(Redacted),
}

const _: () = assert!(size_of::<FailureReason>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for FailureReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FailureReason::Panicked(message) => write!(f, "panicked: {message}"),
            FailureReason::TimedOut { after, limit } => {
                let which = match limit {
                    Limit::Item => "its own bound",
                    Limit::Attempt => "the attempt bound",
                    Limit::Default => "the app default",
                    Limit::ShutdownCap => "`shutdown_timeout`",
                };
                write!(f, "timed out after {after:?} ({which})")
            }
            FailureReason::Skipped => f.write_str("skipped: `shutdown_timeout` had expired"),
            FailureReason::Errored(error) => fmt::Display::fmt(error, f),
        }
    }
}

/// Which limit a [`FailureReason::TimedOut`] hit. `Display` on the reason names it.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// An explicit bound on the whole item: a trait const's `After(..)`, such as
    /// `CONSTRUCT_TIMEOUT`, or `.timeout(..)` on a binding handle.
    Item,
    /// An explicit `.attempt_timeout(..)` on a readiness check.
    Attempt,
    /// The app default for this kind of item: `hook_timeout` for a hook and for a transport's
    /// `close` when no cap is set, `construct_timeout` for a construction and for one attempt of
    /// a readiness check.
    Default,
    /// `shutdown_timeout` cutting a hook or a transport's `close` mid-run.
    ShutdownCap,
}

/// The outcome of a shutdown that finished with no failure, answered by `App::serve` and by every
/// `close` caller. One shutdown runs per app, and every caller receives the same outcome.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub struct Shutdown {
    /// The trigger that started the shutdown: the signal `serve` was given, the first `close`
    /// call's, or the one a transport's `serve` ending raised. A later trigger is ignored.
    pub signal: Signal,
    /// Executions still alive at the drain's end, which `drain_timeout` sets unless
    /// `shutdown_timeout` expires first; their cancellation fired and they were abandoned.
    pub abandoned: usize,
    /// Terminal executions, the cleanups a transport opens during the drain with
    /// `Execution::open_terminal`, refused once the drain had ended or abandoned at its end.
    pub terminal_skipped: usize,
}

/// A shutdown that recorded at least one failure: a hook, a transport's `close` or `serve`, or
/// the app dropped before its servers closed. The `Err` of `App::serve` and of every `close`
/// call; each receiver gets a clone, the failures shared behind the `Arc`.
///
/// `Display` writes the signal, each failure, and the abandoned counts. It applies the wiring
/// report's naming rule across every failure: two different types printing alike anywhere in the
/// report, a key's type or qualifier or a transport, print with their full paths. A
/// [`ShutdownFailure`] displayed on its own applies the rule to its own names. `Debug` writes the
/// same text.
#[non_exhaustive]
#[derive(Clone)]
pub struct ShutdownError {
    /// The outcome, as [`Shutdown`] reports a shutdown with no failure.
    pub report: Shutdown,
    /// Every failure, in the order the shutdown's steps recorded them; a serve end that started
    /// the shutdown comes first.
    pub failures: Arc<[ShutdownFailure]>,
}

const _: () = assert!(size_of::<ShutdownError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for ShutdownError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.failures.len();
        let noun = if count == 1 { "failure" } else { "failures" };
        write!(f, "shutdown on `{}` finished with {count} {noun}", self.report.signal)?;
        let full = TypeName::colliding(self.failures.iter().flat_map(ShutdownFailure::type_names));
        for failure in self.failures.iter() {
            write!(f, "\n  × {}", failure.text(&full))?;
        }
        let abandoned = self.report.abandoned;
        if abandoned > 0 {
            let noun = if abandoned == 1 { "execution" } else { "executions" };
            write!(f, "\n  {abandoned} {noun} abandoned at the drain's end")?;
        }
        let skipped = self.report.terminal_skipped;
        if skipped > 0 {
            let noun = if skipped == 1 { "terminal execution" } else { "terminal executions" };
            write!(f, "\n  {skipped} {noun} refused or abandoned")?;
        }
        Ok(())
    }
}

impl fmt::Debug for ShutdownError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Error for ShutdownError {}

/// One failure a shutdown recorded, in [`ShutdownError::failures`], or in the `teardown` of a
/// failed `connect` or `listen`.
#[non_exhaustive]
#[derive(Debug)]
pub enum ShutdownFailure {
    /// A shutdown hook, `OnModuleDestroy`, `BeforeApplicationShutdown` or
    /// `OnApplicationShutdown`, panicked, timed out, was skipped or could not run to its end.
    #[non_exhaustive]
    Hook {
        /// Which hook.
        hook: HookKind,
        /// The binding the hook belongs to, or, for a module's own hook, the module's type and
        /// qualifier written as a key.
        key: KeyName,
        /// How it ended. A shutdown hook returns `()`, so `Errored` is never its own error: a
        /// closure hook's dependency read failed, or the `Timer` refused the hook's bound, its
        /// runtime shut down, and the reason holds a `Permanent` `RuntimeShutDown`.
        reason: Box<FailureReason>,
    },
    /// A transport's `close` failed.
    #[non_exhaustive]
    Close {
        /// The transport's marker type.
        transport: TypeName,
        /// `Errored` for the transport's own error, `Panicked` for a panic in its `close`, and
        /// `TimedOut` for a `close` exceeding its bound: `limit: ShutdownCap` with the cap's
        /// duration when `shutdown_timeout` bounded it, `limit: Default` with `hook_timeout`
        /// otherwise. A bound the `Timer` refused is `Errored` holding a `Permanent`
        /// `RuntimeShutDown`. Never `Skipped`: every `close` starts.
        reason: FailureReason,
    },
    /// The `App` value dropped before its shutdown's close step ended, with no `close` holding a
    /// claim on the servers, and the drop released them without their `close`. The `close`
    /// answering it ran none of the shutdown's steps: no hook runs once the app has dropped this
    /// way, and the report counts no execution.
    Dropped,
    /// The transport's `serve` ended before any other trigger arrived, and that end started this
    /// shutdown. It is the first failure listed; the steps that follow add theirs.
    #[non_exhaustive]
    Serve {
        /// The transport's marker type.
        transport: TypeName,
        /// How its `serve` ended.
        end: ServeEnd,
    },
}

const _: () = assert!(size_of::<ShutdownFailure>() < 128, "clippy's `result_large_err` fires at 128 bytes");

/// How a transport's `serve` ended while the app was still running, on [`ShutdownFailure::Serve`].
#[non_exhaustive]
#[derive(Debug)]
pub enum ServeEnd {
    /// Returned `Err`: the transport's own error, redacted.
    Errored(Redacted),
    /// Panicked while polled: the payload as a message, redacted. The future is dropped and not
    /// polled again.
    Panicked(Redacted),
    /// Returned `Ok` before the shutdown began, so nothing served that transport any more.
    Returned,
}

impl ShutdownFailure {
    /// Every type name this failure prints, for the report's collision check.
    fn type_names(&self) -> Vec<TypeName> {
        match self {
            ShutdownFailure::Hook { key, .. } => key.key().type_names().collect(),
            ShutdownFailure::Close { transport, .. } => vec![*transport],
            ShutdownFailure::Dropped => Vec::new(),
            ShutdownFailure::Serve { transport, .. } => vec![*transport],
        }
    }

    /// The failure, each type name in `full` written with its full path.
    fn text(&self, full: &HashSet<TypeName>) -> String {
        match self {
            ShutdownFailure::Hook { hook, key, reason } => format!("`{hook}` hook of `{}`: {reason}", key.text_in(full)),
            ShutdownFailure::Close { transport, reason } => {
                format!("transport `{}` failed to close: {reason}", transport.written(full))
            }
            ShutdownFailure::Dropped => "the app was dropped before its shutdown closed its servers: they were released \
                                         without their `close`, and no shutdown hook runs after the drop"
                .to_owned(),
            ShutdownFailure::Serve { transport, end: ServeEnd::Errored(reason) } => {
                format!("transport `{}` failed while serving: {reason}", transport.written(full))
            }
            ShutdownFailure::Serve { transport, end: ServeEnd::Panicked(message) } => {
                format!("transport `{}` panicked while serving: {message}", transport.written(full))
            }
            ShutdownFailure::Serve { transport, end: ServeEnd::Returned } => {
                format!("transport `{}` stopped serving while the app was running", transport.written(full))
            }
        }
    }
}

impl fmt::Display for ShutdownFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text(&TypeName::colliding(self.type_names())))
    }
}

/// The refusal of new work by an application that is shutting down. `execute` and
/// `Execution::open` answer it once the drain has begun; `Execution::open_terminal` once the drain
/// has ended; `load` carries it in [`LoadError::Closed`] from the shutdown's first step on, while
/// the before-shutdown hooks run. Constructed by the core alone.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Closed;

const _: () = assert!(size_of::<Closed>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl Closed {
    pub(crate) const fn new() -> Self {
        Closed
    }
}

impl fmt::Display for Closed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the application is shutting down")
    }
}

impl Error for Closed {}

/// Why `AppHandle::load` did not return a `ModuleRef` for a module loaded after startup. A load
/// that fails leaves the app as it found it: a later load of the same module wires again from the
/// start. `Display` writes the report and `Debug` the same text.
#[non_exhaustive]
pub enum LoadError {
    /// The app's shutdown has begun.
    Closed(Closed),
    /// Wiring the module against the running app's graph failed, every error collected. Also a
    /// second load of a module already loaded whose settings differ
    /// ([`WiringError::DifferingSettings`](crate::WiringError::DifferingSettings)), or of a
    /// `#[module(identity = type)]` module with fields
    /// ([`WiringError::RegisteredTwice`](crate::WiringError::RegisteredTwice)).
    Wiring(WiringErrors),
    /// A construction, readiness check, init hook or bootstrap hook of the module failed. The
    /// destroy hooks ran for what it had initialized, as on [`StartupError::Connect`], and the
    /// singletons it built were dropped.
    #[non_exhaustive]
    Connect {
        /// The failure that ended the module's connect walk.
        error: Box<ConnectError>,
        /// Each failure the destroy hooks recorded; empty when none failed.
        teardown: Vec<ShutdownFailure>,
    },
    /// The module brings something the running graph cannot take.
    Refused(LoadRefusal),
}

const _: () = assert!(size_of::<LoadError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Closed(closed) => write!(f, "cannot load a module: {closed}"),
            LoadError::Wiring(e) => fmt::Display::fmt(e, f),
            LoadError::Connect { error, teardown } => write_connect(f, error, teardown),
            LoadError::Refused(refusal) => fmt::Display::fmt(refusal, f),
        }
    }
}

impl fmt::Debug for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Transparent, like `StartupError`.
impl Error for LoadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            LoadError::Closed(_) | LoadError::Refused(_) => None,
            LoadError::Wiring(e) => e.source(),
            LoadError::Connect { error, .. } => error.source(),
        }
    }
}

/// What a module loaded after startup may not bring, because the running graph has been handed
/// out: transports have bound their routes and read their metadata, and bindings may already have
/// read every collection. Each variant names the module, the loaded one or one it imports, that
/// brings it.
#[non_exhaustive]
#[derive(Debug)]
pub enum LoadRefusal {
    /// The module declares controllers, and routes are already bound.
    #[non_exhaustive]
    Controllers {
        /// The module declaring them.
        module: ModuleName,
    },
    /// The module writes module metadata (`m.meta::<K>()`), such as middleware, which transports
    /// read when they bind.
    #[non_exhaustive]
    Middleware {
        /// The module writing it.
        module: ModuleName,
    },
    /// A contribution to a collection the running graph already holds or reads, through a
    /// binding, a hook, a readiness check, a handler or a transport's role collection; a
    /// collection the loaded modules introduce is accepted.
    #[non_exhaustive]
    Contribution {
        /// The contributing module.
        module: ModuleName,
        /// The collection's key.
        key: KeyName,
    },
    /// A global export: the set of global exports is fixed when the app wires.
    #[non_exhaustive]
    GlobalExport {
        /// The exporting module.
        module: ModuleName,
        /// The exported key.
        key: KeyName,
    },
    /// An execution input: inputs belong to transports, and each handler's input check ran when
    /// the app wired.
    #[non_exhaustive]
    Input {
        /// The declaring module.
        module: ModuleName,
        /// The input's key.
        key: KeyName,
    },
}

const _: () = assert!(size_of::<LoadRefusal>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for LoadRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadRefusal::Controllers { module } => {
                write!(f, "cannot load {module}: it declares controllers, and routes are already bound")
            }
            LoadRefusal::Middleware { module } => write!(
                f,
                "cannot load {module}: it writes module metadata such as middleware, which transports read when they bind"
            ),
            LoadRefusal::Contribution { module, key } => write!(
                f,
                "cannot load {module}: it contributes to `{key}`, a collection it does not introduce, which bindings already read"
            ),
            LoadRefusal::GlobalExport { module, key } => {
                write!(f, "cannot load {module}: it exports `{key}` globally, and global exports are fixed at wiring")
            }
            LoadRefusal::Input { module, key } => write!(
                f,
                "cannot load {module}: it declares the execution input `{key}`; inputs belong to transports, and the per-handler input check ran at wiring"
            ),
        }
    }
}

/// Why a lookup at run time found no value: `get` on an app, a `ModuleRef` or an execution,
/// `Resolver::by_key`, `app.module::<M>()`, and a constructor's own reads, which a
/// [`ConstructError`] carries.
///
/// `wire()` checks every declared injection point before anything runs, so most of these reach
/// code that looks a key up by hand: through a `ModuleRef`, an `ExecutionRef`, or an erased
/// [`Key`](crate::Key). An `Option<Dep<T>>` read answers `None` for `NotFound` and propagates
/// every other variant.
#[non_exhaustive]
#[derive(Debug)]
pub enum LookupError {
    /// Nothing answers the key: a binding the module cannot see, an extension or an input the
    /// execution does not hold, or a module the app does not register.
    #[non_exhaustive]
    NotFound {
        /// The key looked up.
        key: KeyName,
        /// What was looked for.
        kind: LookupKind,
    },
    /// A singleton the connect walk has not built yet, read while `connect` runs.
    #[non_exhaustive]
    NotReady {
        /// The singleton.
        key: KeyName,
    },
    /// An erased `Key` asked for a `T` it does not hold.
    #[non_exhaustive]
    WrongType {
        /// The key looked up.
        key: KeyName,
        /// The full `type_name` of the `T` asked for.
        requested: &'static str,
    },
    /// A single binding read as a collection, or a collection read as a single binding.
    #[non_exhaustive]
    WrongKind {
        /// The key looked up.
        key: KeyName,
        /// The kind the read asked for.
        expected: BindingKind,
        /// The kind the key is bound as.
        found: BindingKind,
    },
    /// A per-execution binding, an extension or an input read where no execution is open, such
    /// as through `App::get` or a `ModuleRef` obtained outside an execution.
    #[non_exhaustive]
    ExecutionRequired {
        /// The key looked up.
        key: KeyName,
    },
    /// A read through an execution that has ended, its `Execution` dropped: from a subtask's
    /// `ExecutionRef`, or from a build that began before the end.
    #[non_exhaustive]
    ExecutionEnded {
        /// The key looked up.
        key: KeyName,
    },
    /// A runtime lookup of a key two visible exports answer: `ModuleRef::get`, `get` in an
    /// execution opened on a module other than the root, or `by_key`. `Option<S>` propagates it.
    #[non_exhaustive]
    Ambiguous {
        /// The key looked up.
        key: KeyName,
        /// The exporting modules.
        sources: Vec<ModuleName>,
    },
    /// `app.module::<M>()` over several instances of `M`, keyed or configured apart; name one
    /// with `module_keyed::<M, Q>()` or `module_of(&config)`.
    #[non_exhaustive]
    AmbiguousModule {
        /// `M`'s full type name.
        module: &'static str,
        /// Every registered instance of `M`.
        candidates: Vec<ModuleName>,
    },
    /// A construction the lookup ran, of the key or of a binding it reads, failed, panicked or
    /// timed out. A failed execution-scoped build is cached for its execution: every reader in it
    /// receives this failure, each sharing one original error. A pattern binds `reason` and
    /// matches `*reason`: stable Rust has no pattern through a `Box`.
    #[non_exhaustive]
    Construct {
        /// The binding whose build failed.
        key: KeyName,
        /// How it ended.
        reason: Box<FailureReason>,
    },
    /// A singleton looked up once the shutdown has begun destroying singletons.
    #[non_exhaustive]
    Closed {
        /// The singleton.
        key: KeyName,
    },
    /// A read of the execution-scoped or transient binding `key` while `key` is itself being
    /// built further up the same reads, reached through a `ModuleRef` or an `ExecutionRef` read
    /// at construction, which `wire()` cannot follow. Without the refusal an execution-scoped
    /// `key` would wait on its own build and a transient one would recurse until the stack ran
    /// out.
    #[non_exhaustive]
    Reentrant {
        /// The binding read during its own construction.
        key: KeyName,
        /// The construction that read it, boxed so a lookup's error stays the size of its other
        /// variants.
        reader: Box<KeyName>,
    },
}

const _: () = assert!(size_of::<LookupError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for LookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LookupError::NotFound { key, kind } => match kind {
                LookupKind::Binding => write!(f, "no binding for `{key}` is visible from this module"),
                LookupKind::Extension => write!(f, "the extension `{key}` was not written in this execution"),
                LookupKind::Input => write!(f, "the execution input `{key}` was not seeded in this execution"),
                LookupKind::Module => write!(f, "no module `{key}` is registered"),
            },
            LookupError::NotReady { key } => write!(f, "`{key}` is a singleton the connect walk has not built yet"),
            LookupError::WrongType { key, requested } => {
                write!(f, "`{key}` does not hold a `{}`", short_type_name(requested))
            }
            LookupError::WrongKind { key, expected, found } => {
                write!(f, "`{key}` is {}, read as {}", kind_text(*found), kind_text(*expected))
            }
            LookupError::ExecutionRequired { key } => write!(f, "`{key}` needs an execution, and none is open here"),
            LookupError::ExecutionEnded { key } => write!(f, "`{key}` was read through an execution that has ended"),
            LookupError::Ambiguous { key, sources } => {
                write!(f, "`{key}` is ambiguous between ")?;
                write_list(f, sources)
            }
            LookupError::AmbiguousModule { module, candidates } => {
                write!(f, "`{}` is ambiguous between ", short_type_name(module))?;
                write_list(f, candidates)
            }
            LookupError::Construct { key, reason } => write!(f, "building `{key}` inside the call failed: {reason}"),
            LookupError::Closed { key } => {
                write!(f, "`{key}` is a singleton, and the application has begun destroying its singletons")
            }
            LookupError::Reentrant { key, reader } => write!(
                f,
                "`{reader}` read `{key}` while `{key}` was being built: a `ModuleRef` or `ExecutionRef` read during `{key}`'s construction led back to it"
            ),
        }
    }
}

impl Error for LookupError {}

impl LookupError {
    /// The same error with every outside original behind a shared pointer, so
    /// [`share`](Self::share) can hand a copy to each reader of one cached failure: an execution
    /// caches a failed execution-scoped build, and every reader of it receives the error.
    pub(crate) fn into_shared(self) -> LookupError {
        match self {
            LookupError::Construct { key, reason } => LookupError::Construct { key, reason: Box::new(reason.into_shared()) },
            other => other,
        }
    }

    /// A copy for another reader of the failure [`into_shared`](Self::into_shared) prepared, its
    /// outside original the same one.
    pub(crate) fn share(&self) -> LookupError {
        match self {
            LookupError::NotFound { key, kind } => LookupError::NotFound { key: *key, kind: *kind },
            LookupError::NotReady { key } => LookupError::NotReady { key: *key },
            LookupError::WrongType { key, requested } => LookupError::WrongType { key: *key, requested },
            LookupError::WrongKind { key, expected, found } => LookupError::WrongKind { key: *key, expected: *expected, found: *found },
            LookupError::ExecutionRequired { key } => LookupError::ExecutionRequired { key: *key },
            LookupError::ExecutionEnded { key } => LookupError::ExecutionEnded { key: *key },
            LookupError::Ambiguous { key, sources } => LookupError::Ambiguous { key: *key, sources: sources.clone() },
            LookupError::AmbiguousModule { module, candidates } => {
                LookupError::AmbiguousModule { module, candidates: candidates.clone() }
            }
            LookupError::Construct { key, reason } => LookupError::Construct { key: *key, reason: Box::new(reason.share()) },
            LookupError::Closed { key } => LookupError::Closed { key: *key },
            LookupError::Reentrant { key, reader } => LookupError::Reentrant { key: *key, reader: reader.clone() },
        }
    }
}

impl FailureReason {
    fn into_shared(self) -> FailureReason {
        match self {
            FailureReason::Panicked(message) => FailureReason::Panicked(message.into_shared()),
            FailureReason::Errored(error) => FailureReason::Errored(error.into_shared()),
            other => other,
        }
    }

    /// A `Redacted` not made shareable first is copied as its text alone: the original stays with
    /// the error it came from.
    fn share(&self) -> FailureReason {
        let copy = |redacted: &Redacted| {
            redacted.share().unwrap_or_else(|| {
                let text = redacted.to_string();
                Redacted::from_parts(text.clone().into(), text)
            })
        };
        match self {
            FailureReason::Panicked(message) => FailureReason::Panicked(copy(message)),
            FailureReason::TimedOut { after, limit } => FailureReason::TimedOut { after: *after, limit: *limit },
            FailureReason::Skipped => FailureReason::Skipped,
            FailureReason::Errored(error) => FailureReason::Errored(copy(error)),
        }
    }
}

fn write_list(f: &mut fmt::Formatter<'_>, names: &[ModuleName]) -> fmt::Result {
    let colliding = colliding_names(names);
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        if colliding.contains(name) {
            write!(f, "{name:#}")?;
        } else {
            write!(f, "{name}")?;
        }
    }
    Ok(())
}

fn kind_text(kind: BindingKind) -> &'static str {
    match kind {
        BindingKind::Single => "a single binding",
        BindingKind::Collection => "a collection",
    }
}

/// What a [`LookupError::NotFound`] did not find.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LookupKind {
    /// A binding visible from the module the lookup ran in.
    Binding,
    /// An extension (`Ext<T>`) the execution was not given.
    Extension,
    /// An execution input the transport did not seed in this execution.
    Input,
    /// `app.module::<M>()` with no module of type `M` registered.
    Module,
}

/// A guard's `Ok(false)`, as the error handlers see it: [`dispatch`](crate::dispatch) offers it
/// to the handler's error handlers as the call's error. Unclaimed, the transport renders its
/// forbidden status.
#[non_exhaustive]
#[derive(Clone, Copy, Debug)]
pub struct GuardRejected {
    /// The refusing guard's full `type_name`. `Display` prints it with each path cut to its last
    /// segment, as [`TypeName`] does, and `{:#}` prints it whole; a closure guard reads as the
    /// item enclosing it, `main::{{closure}}`.
    pub guard: &'static str,
}

const _: () = assert!(size_of::<GuardRejected>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl GuardRejected {
    pub(crate) fn new(guard: &'static str) -> Self {
        GuardRejected { guard }
    }
}

impl fmt::Display for GuardRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if f.alternate() {
            write!(f, "guard `{}` refused the call", self.guard)
        } else {
            write!(f, "guard `{}` refused the call", short_type_name(self.guard))
        }
    }
}

impl Error for GuardRejected {}

/// A panic in the pipeline, caught by [`dispatch`](crate::dispatch) and offered to the error
/// handlers as the call's error. Unclaimed, the transport renders its internal-error status.
/// [`is_panic`] recognises it, and a panic in a build the call ran, which arrives as
/// [`LookupError::Construct`] instead.
#[non_exhaustive]
#[derive(Debug)]
pub struct PanicRecovered {
    /// The stage that panicked.
    pub stage: DispatchStage,
    /// The payload, converted to a message.
    pub message: Redacted,
}

const _: () = assert!(size_of::<PanicRecovered>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl PanicRecovered {
    pub(crate) fn new(stage: DispatchStage, message: Redacted) -> Self {
        PanicRecovered { stage, message }
    }
}

impl fmt::Display for PanicRecovered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the {} panicked: {}", self.stage, self.message)
    }
}

impl Error for PanicRecovered {}

/// Which stage of a call panicked, on [`PanicRecovered::stage`].
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DispatchStage {
    /// A guard, in `can_activate` or in the closure that builds it. A panic constructing a guard
    /// the container builds arrives as [`LookupError::Construct`] instead.
    Guard,
    /// An interceptor, while it ran or in the closure that builds it, as for a guard.
    Interceptor,
    /// The handler.
    Handler,
    /// An error handler. Its panic is offered to the error handlers after it.
    ErrorHandler,
    /// A transport's pre-dispatch stage: a middleware or a tower layer, caught by the transport
    /// through [`AppHandle::catch_panic`](crate::AppHandle::catch_panic).
    PreDispatch,
}

impl fmt::Display for DispatchStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DispatchStage::Guard => "guard",
            DispatchStage::Interceptor => "interceptor",
            DispatchStage::Handler => "handler",
            DispatchStage::ErrorHandler => "error handler",
            DispatchStage::PreDispatch => "pre-dispatch stage",
        })
    }
}

/// The error an error handler returns, as `Err(EndStream.into())`, to end a streaming reply
/// cleanly after an item failed, as if the stream had returned `None`. It is read on the late path
/// alone, [`dispatch_late`](crate::dispatch_late), which runs once the reply has begun streaming;
/// anywhere else it is an ordinary error. A handler written for both paths tells them apart with
/// `cx.exec().is_late()`.
///
/// An `Ok` from a handler on the late path is ignored rather than read as a clean end: an `Ok`
/// written for the pre-stream case is a failure rendering, and ending the stream cleanly on it
/// would tell the client the stream completed when it failed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EndStream;

const _: () = assert!(size_of::<EndStream>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl fmt::Display for EndStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the stream ends here")
    }
}

impl Error for EndStream {}

/// Marks a failure that retrying this start, with this configuration on this runtime, cannot mend:
/// bad credentials, an unknown database, a runtime the integration does not support, a migration
/// that failed, a runtime that has shut down ([`RuntimeShutDown`](crate::RuntimeShutDown)). A
/// process restart brings a new runtime, which is a different start. A readiness attempt whose
/// error is one ends the check at once, with no further attempt and no backoff, as
/// `ConnectError::Readiness { reason: Errored(..) }`; [`is_permanent`] finds one in a
/// `StartupError`, so `main` can tell a start that retrying cannot mend from one it might.
///
/// An integration wraps its own error, `Err(Permanent::new(e).into())`, wherever it returns a
/// `BoxError`. `source()` is the wrapped error, so a search by type down the chain finds it as it
/// would the bare error. `Display` writes `permanent failure` and none of the wrapped error's
/// text, so a reporter printing every link of the chain prints that text once; formatted alone
/// with `{}`, the marker shows the label only. The core's reports leave the label out and read as
/// the wrapped error.
///
/// ```
/// use std::error::Error as _;
///
/// use ulo::{BoxError, Permanent};
///
/// fn open(url: &str) -> Result<(), BoxError> {
///     if !url.starts_with("postgres://") {
///         // A restart reads the same URL, so retrying cannot mend it.
///         return Err(Permanent::new(format!("`{url}` is not a postgres URL")).into());
///     }
///     Ok(())
/// }
///
/// let error = open("mysql://db").unwrap_err();
/// assert!(error.is::<Permanent>());
/// assert_eq!(error.to_string(), "permanent failure");
/// let cause = error.source().expect("the marker's source is the wrapped error");
/// assert_eq!(cause.to_string(), "`mysql://db` is not a postgres URL");
/// ```
#[non_exhaustive]
pub struct Permanent(BoxError);

const _: () = assert!(size_of::<Permanent>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl Permanent {
    /// Marks `error` as permanent: a `String`, a `&str`, or any `Error + Send + Sync`.
    pub fn new(error: impl Into<BoxError>) -> Permanent {
        Permanent(error.into())
    }
}

impl fmt::Debug for Permanent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Permanent").field(&self.0).finish()
    }
}

/// The label alone: the wrapped error's text is its `source()`'s, and writing it here too would
/// print it twice in a report that prints every link.
impl fmt::Display for Permanent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("permanent failure")
    }
}

/// The wrapped error, so a search by type down `source()` reaches it.
impl Error for Permanent {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&*self.0)
    }
}

/// A hand-written [`Construct`](crate::Construct) read a key its
/// [`dependencies`](crate::Construct::dependencies) does not declare.
///
/// The wiring pass learns what a binding reads from the declaration alone, so an undeclared read
/// escapes the missing-binding, cycle and scope checks. The first construction refuses it, in
/// every build profile, as a [`Permanent`] failure: the declaration cannot mend itself on a retry.
/// It arrives as the construction's error, a `ConnectError::Construct` at `connect` or a
/// `LookupError::Construct` inside a call. Generated `Construct` impls declare what they read.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct UndeclaredRead {
    reader: TypeName,
    read: UndeclaredWhat,
}

const _: () = assert!(size_of::<UndeclaredRead>() < 128, "clippy's `result_large_err` fires at 128 bytes");

#[derive(Clone, Copy, Debug)]
pub(crate) enum UndeclaredWhat {
    Key(KeyName),
    Extension(TypeName),
    Execution,
}

impl UndeclaredRead {
    pub(crate) fn new(reader: TypeName, read: UndeclaredWhat) -> Self {
        UndeclaredRead { reader, read }
    }

    /// The type whose `construct` made the read.
    pub fn reader(&self) -> TypeName {
        self.reader
    }

    /// The key read, `None` for an extension or the execution.
    pub fn key(&self) -> Option<KeyName> {
        match self.read {
            UndeclaredWhat::Key(key) => Some(key),
            _ => None,
        }
    }

    /// The extension type read, `None` for a key or the execution.
    pub fn extension(&self) -> Option<TypeName> {
        match self.read {
            UndeclaredWhat::Extension(ext) => Some(ext),
            _ => None,
        }
    }
}

impl fmt::Display for UndeclaredRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reader = self.reader;
        match self.read {
            UndeclaredWhat::Key(key) => write!(
                f,
                "`{reader}` reads `{key}` in `construct` but its `dependencies` does not declare it; \
                 add it there (`d.field::<..>(..)` or `d.param::<..>(..)`) so wiring can check it, \
                 or read it through a `ModuleRef` after construction"
            ),
            UndeclaredWhat::Extension(ext) => write!(
                f,
                "`{reader}` reads the execution extension `{ext}` in `construct` but its `dependencies` does not declare it; \
                 add `d.field::<Ext<{ext}>>(..)` so wiring knows it needs an execution"
            ),
            UndeclaredWhat::Execution => write!(
                f,
                "`{reader}` reads the execution in `construct` but its `dependencies` does not declare it; \
                 add `d.field::<ExecutionRef>(..)` so wiring knows it needs an execution"
            ),
        }
    }
}

impl Error for UndeclaredRead {}

/// Whether retrying this start, with this configuration on this runtime, cannot succeed: the
/// failure carries a [`Permanent`], or it is a misconfiguration by its phase. A process restart
/// brings a new runtime, which is a different start.
///
/// - `Wiring` is always permanent: the graph and the values registered into it are fixed by the
///   code and its configuration, which a restart reads again unchanged.
/// - `Connect`, `Configure` and `Bind` are permanent when a `Permanent` is found under them: in a
///   construction's or a hook's error, in the last attempt of a readiness check, in a server's
///   `prepare` failure or a transport's bind error, and down any error's `source()` chain, inside a
///   [`Redacted`] too. A route table or a controller `listen()` refuses is `Configure` with no
///   `Permanent` under it, so it reads as retryable. `Bind` carrying the core's [`RuntimeMissing`]
///   is permanent as well, and so is `Connect` holding [`ConnectError::TraceSource`], whose lookup
///   the graph decides. `Connect` is read through its `error` alone: a destroy hook's failure in
///   its `teardown` says nothing about whether the start can succeed.
///
/// Anything else is retryable: a readiness check or a construction that timed out, a dependency
/// that answered with an error carrying no `Permanent`, a port already taken.
pub fn is_permanent(error: &StartupError) -> bool {
    startup_permanent(error, 0)
}

fn startup_permanent(error: &StartupError, depth: usize) -> bool {
    match error {
        StartupError::Wiring(_) => true,
        StartupError::Connect { error, .. } => connect_permanent(error, depth),
        StartupError::Configure(errors) => errors.iter().any(|e| redacted_permanent(&e.source, depth + 1)),
        StartupError::Bind { source, .. } => {
            source.downcast_ref::<RuntimeMissing>().is_some() || redacted_permanent(source, depth + 1)
        }
    }
}

/// Whether a readiness attempt's error carries a [`Permanent`], read before the attempt's error is
/// redacted.
pub(crate) fn construct_permanent(error: &ConstructError) -> bool {
    match error {
        ConstructError::Failed(inner) => permanent_in(&**inner, 1),
        ConstructError::Dependency(lookup) => lookup_permanent(lookup, 1),
    }
}

fn permanent_in(error: &(dyn Error + 'static), depth: usize) -> bool {
    if depth >= MAX_DEPTH {
        return false;
    }
    if error.downcast_ref::<Permanent>().is_some() {
        return true;
    }
    if let Some(redacted) = error.downcast_ref::<Redacted>() {
        return redacted_permanent(redacted, depth + 1);
    }
    if let Some(found) = recognized_permanent(error, depth) {
        return found;
    }
    error.source().is_some_and(|cause| permanent_in(cause, depth + 1))
}

/// A `Redacted` answers `None` for `source()`, so its original is walked instead: the core's own
/// types by their structure, and any other error down its own chain.
fn redacted_permanent(redacted: &Redacted, depth: usize) -> bool {
    depth < MAX_DEPTH && permanent_in(redacted.original(), depth)
}

/// `Some` for the core's types that hold their failures in fields `source()` does not reach.
fn recognized_permanent(error: &(dyn Error + 'static), depth: usize) -> Option<bool> {
    if let Some(lookup) = error.downcast_ref::<LookupError>() {
        return Some(lookup_permanent(lookup, depth));
    }
    if let Some(construct) = error.downcast_ref::<ConstructError>() {
        return Some(match construct {
            ConstructError::Dependency(lookup) => lookup_permanent(lookup, depth),
            ConstructError::Failed(inner) => permanent_in(&**inner, depth + 1),
        });
    }
    if let Some(connect) = error.downcast_ref::<ConnectError>() {
        return Some(connect_permanent(connect, depth));
    }
    if let Some(load) = error.downcast_ref::<LoadError>() {
        return Some(matches!(load, LoadError::Connect { error, .. } if connect_permanent(error, depth)));
    }
    if let Some(startup) = error.downcast_ref::<StartupError>() {
        return Some(startup_permanent(startup, depth));
    }
    if error.downcast_ref::<PrepareError>().is_some_and(PrepareError::is_permanent) {
        return Some(true);
    }
    None
}

fn lookup_permanent(error: &LookupError, depth: usize) -> bool {
    match error {
        LookupError::Construct { reason, .. } => reason_permanent(reason, depth),
        _ => false,
    }
}

fn connect_permanent(error: &ConnectError, depth: usize) -> bool {
    match error {
        ConnectError::Construct { reason, .. }
        | ConnectError::Readiness { reason, .. }
        | ConnectError::Hook { reason, .. } => reason_permanent(reason, depth),
        // The lookup's answer is fixed by the graph, as a wiring fault's is.
        ConnectError::TraceSource { .. } => true,
    }
}

fn reason_permanent(reason: &FailureReason, depth: usize) -> bool {
    match reason {
        FailureReason::Errored(redacted) => redacted_permanent(redacted, depth + 1),
        FailureReason::Panicked(_) | FailureReason::TimedOut { .. } | FailureReason::Skipped => false,
    }
}

/// Whether `error` holds a panic the core caught, whichever shape it arrived in. An error handler
/// that answers every panic alike tests this instead of matching each shape.
///
/// Inside a call a panic arrives as:
/// - [`PanicRecovered`], from a guard, an interceptor, the handler or an error handler;
/// - [`LookupError::Construct`] with `reason: Panicked`, from a build the container ran for the
///   call: an enhancer, the controller or one of their dependencies.
///
/// It is also found in:
/// - a [`ConnectError`] whose reason is `Panicked`, bare or as the `error` of
///   `LoadError::Connect` or `StartupError::Connect`, their `teardown` not read: how a handler
///   calling `load` meets a lazily loaded module's panic;
/// - a [`PreparePanicked`] in an entry of `StartupError::Configure` or of the
///   [`ConfigureErrors`] it holds: how `listen()` reports a server's panicking `prepare`;
/// - the panic's message in the `source` of `StartupError::Bind`, its `teardown` not read: how
///   `listen()` reports a server's panicking `bind`;
/// - a [`ShutdownError`] with a failure that holds one: a [`ServeEnd::Panicked`], how `serve()`
///   reports a transport that panicked, a hook or `close` whose reason is `Panicked`, or a serve
///   end, hook or `close` whose error holds a panic;
/// - a panic's own message, the [`Redacted`] a [`TaskEnd::Panicked`](crate::TaskEnd::Panicked)
///   holds, so an error keeping a task's panic as its `source()` is found: how a link answers a
///   call whose connect task panicked.
///
/// The walk follows a constructor or a `try_` factory that returned a dependency's `LookupError`
/// as its own `Err`, and any error's `source()` chain, to 32 levels. Inside a [`Redacted`] it
/// continues from [`Redacted::original`] down the original's own chain, as [`is_permanent`] reads
/// a `Permanent`, so a panic a user's error type wrapped before it was redacted is found. The
/// answer is a boolean: no text of the original reaches the caller.
///
/// ```
/// use ulo::{BoxError, is_panic};
///
/// /// The HTTP status an error handler answers with when it claims `error`.
/// fn status(error: &BoxError) -> u16 {
///     if is_panic(error) { 500 } else { 400 }
/// }
///
/// assert_eq!(status(&BoxError::from("bad input")), 400);
/// ```
pub fn is_panic(error: &BoxError) -> bool {
    panic_in(&**error, 0)
}

/// Bounded, in case a `source()` chain loops back on itself.
const MAX_DEPTH: usize = 32;

fn panic_in(error: &(dyn Error + 'static), depth: usize) -> bool {
    if depth >= MAX_DEPTH {
        return false;
    }
    match recognized(error, depth) {
        Some(found) => found,
        None => error.source().is_some_and(|cause| panic_in(cause, depth + 1)),
    }
}

/// A `Redacted` answers `None` for `source()`, so its original is walked instead, as
/// [`redacted_permanent`] walks it: the core's own types by their structure, and any other error
/// down its own chain.
fn redacted_panicked(redacted: &Redacted, depth: usize) -> bool {
    depth < MAX_DEPTH && panic_in(redacted.original(), depth)
}

/// A transport crate's reader of the `Redacted` an error of its own holds where `source()` does
/// not hand it out, `None` for any other error. The walk follows what it returns as it follows a
/// `Redacted` it meets directly.
pub(crate) type Held = for<'a> fn(&'a (dyn Error + 'static)) -> Option<&'a Redacted>;

/// The first `E` on `error`'s chain: the error itself, then each `source()`, and for a
/// [`Redacted`] its original and that original's own chain, since `Redacted::source` answers
/// `None`. The core's own types are read by their structure, as `is_panic` and `is_permanent`
/// read them, because their `source()` is transparent or `None` and skips the error they hold:
/// a constructor's error inside a `LookupError` or a `ConnectError`, a server's `prepare` error
/// in `StartupError::Configure`, a transport's error in `Bind` or in a `ShutdownError`. A
/// `Panicked` reason is a message, not an error, and a connect failure's `teardown` is not read.
/// A `Redacted` that `held` returns is followed as one met directly. The bound is theirs.
pub(crate) fn find_in<'e, E: Error + 'static>(error: &'e (dyn Error + 'static), held: Held, depth: usize) -> Option<&'e E> {
    if depth >= MAX_DEPTH {
        return None;
    }
    if let Some(found) = error.downcast_ref::<E>() {
        return Some(found);
    }
    if let Some(redacted) = held(error) {
        return find_redacted(redacted, held, depth + 1);
    }
    match find_recognized(error, held, depth) {
        Some(found) => found,
        None => error.source().and_then(|cause| find_in(cause, held, depth + 1)),
    }
}

/// `Some` for the types whose held errors `source()` does not reach, holding what their fields
/// yield; `None` for any other type, whose `source()` is walked.
fn find_recognized<'e, E: Error + 'static>(error: &'e (dyn Error + 'static), held: Held, depth: usize) -> Option<Option<&'e E>> {
    if let Some(redacted) = error.downcast_ref::<Redacted>() {
        return Some(find_redacted(redacted, held, depth + 1));
    }
    if let Some(lookup) = error.downcast_ref::<LookupError>() {
        return Some(find_lookup(lookup, held, depth));
    }
    if let Some(construct) = error.downcast_ref::<ConstructError>() {
        return Some(match construct {
            ConstructError::Dependency(lookup) => find_lookup(lookup, held, depth),
            ConstructError::Failed(inner) => find_in(&**inner, held, depth + 1),
        });
    }
    if let Some(connect) = error.downcast_ref::<ConnectError>() {
        return Some(find_connect(connect, held, depth));
    }
    if let Some(LoadError::Connect { error, .. }) = error.downcast_ref::<LoadError>() {
        return Some(find_connect(error, held, depth));
    }
    if let Some(startup) = error.downcast_ref::<StartupError>() {
        return match startup {
            StartupError::Connect { error, .. } => Some(find_connect(error, held, depth)),
            StartupError::Configure(errors) => Some(find_configure(errors, held, depth)),
            StartupError::Bind { source, .. } => Some(find_redacted(source, held, depth + 1)),
            StartupError::Wiring(_) => None,
        };
    }
    if let Some(errors) = error.downcast_ref::<ConfigureErrors>() {
        return Some(find_configure(errors, held, depth));
    }
    if let Some(shutdown) = error.downcast_ref::<ShutdownError>() {
        return Some(shutdown.failures.iter().find_map(|failure| match failure {
            ShutdownFailure::Hook { reason, .. } => find_reason(reason, held, depth),
            ShutdownFailure::Close { reason, .. } => find_reason(reason, held, depth),
            ShutdownFailure::Serve { end: ServeEnd::Errored(redacted), .. } => find_redacted(redacted, held, depth + 1),
            _ => None,
        }));
    }
    None
}

fn find_redacted<E: Error + 'static>(redacted: &Redacted, held: Held, depth: usize) -> Option<&E> {
    find_in(redacted.original(), held, depth)
}

fn find_configure<E: Error + 'static>(errors: &ConfigureErrors, held: Held, depth: usize) -> Option<&E> {
    errors.iter().find_map(|entry| find_redacted(&entry.source, held, depth + 1))
}

fn find_lookup<E: Error + 'static>(error: &LookupError, held: Held, depth: usize) -> Option<&E> {
    match error {
        LookupError::Construct { reason, .. } => find_reason(reason, held, depth),
        _ => None,
    }
}

fn find_connect<E: Error + 'static>(error: &ConnectError, held: Held, depth: usize) -> Option<&E> {
    match error {
        ConnectError::Construct { reason, .. }
        | ConnectError::Readiness { reason, .. }
        | ConnectError::Hook { reason, .. } => find_reason(reason, held, depth),
        ConnectError::TraceSource { error, .. } => find_lookup(error, held, depth),
    }
}

fn find_reason<E: Error + 'static>(reason: &FailureReason, held: Held, depth: usize) -> Option<&E> {
    match reason {
        FailureReason::Errored(redacted) => find_redacted(redacted, held, depth + 1),
        _ => None,
    }
}

/// `Some` when `error` is one of the core's types that can carry a panic, holding whether it
/// does; `None` for any other type.
fn recognized(error: &(dyn Error + 'static), depth: usize) -> Option<bool> {
    if error.is::<PanicRecovered>() || error.is::<PreparePanicked>() || error.is::<PanicMessage>() {
        return Some(true);
    }
    if let Some(lookup) = error.downcast_ref::<LookupError>() {
        return Some(lookup_panicked(lookup, depth));
    }
    if let Some(construct) = error.downcast_ref::<ConstructError>() {
        return Some(match construct {
            ConstructError::Dependency(lookup) => lookup_panicked(lookup, depth),
            ConstructError::Failed(inner) => panic_in(&**inner, depth + 1),
        });
    }
    if let Some(connect) = error.downcast_ref::<ConnectError>() {
        return Some(connect_panicked(connect, depth));
    }
    if let Some(load) = error.downcast_ref::<LoadError>() {
        return Some(matches!(load, LoadError::Connect { error, .. } if connect_panicked(error, depth)));
    }
    if let Some(startup) = error.downcast_ref::<StartupError>() {
        return Some(match startup {
            StartupError::Connect { error, .. } => connect_panicked(error, depth),
            StartupError::Configure(errors) => configure_panicked(errors, depth),
            StartupError::Bind { source, .. } => redacted_panicked(source, depth + 1),
            StartupError::Wiring(_) => false,
        });
    }
    if let Some(errors) = error.downcast_ref::<ConfigureErrors>() {
        return Some(configure_panicked(errors, depth));
    }
    if let Some(redacted) = error.downcast_ref::<Redacted>() {
        return Some(redacted_panicked(redacted, depth + 1));
    }
    if let Some(shutdown) = error.downcast_ref::<ShutdownError>() {
        return Some(shutdown.failures.iter().any(|failure| shutdown_failure_panicked(failure, depth)));
    }
    None
}

fn shutdown_failure_panicked(failure: &ShutdownFailure, depth: usize) -> bool {
    match failure {
        ShutdownFailure::Hook { reason, .. } => reason_panicked(reason, depth),
        ShutdownFailure::Close { reason, .. } => reason_panicked(reason, depth),
        ShutdownFailure::Serve { end, .. } => match end {
            ServeEnd::Panicked(_) => true,
            ServeEnd::Errored(redacted) => redacted_panicked(redacted, depth + 1),
            ServeEnd::Returned => false,
        },
        ShutdownFailure::Dropped => false,
    }
}

/// Each entry's `source` is a `Redacted`, which `ConfigureError::source()` does not hand out:
/// `Display` already writes its text, so a chain reporter would print it twice. The entries are
/// walked here instead.
fn configure_panicked(errors: &ConfigureErrors, depth: usize) -> bool {
    errors.iter().any(|entry| redacted_panicked(&entry.source, depth + 1))
}

fn lookup_panicked(error: &LookupError, depth: usize) -> bool {
    match error {
        LookupError::Construct { reason, .. } => reason_panicked(reason, depth),
        _ => false,
    }
}

fn connect_panicked(error: &ConnectError, depth: usize) -> bool {
    match error {
        ConnectError::Construct { reason, .. }
        | ConnectError::Readiness { reason, .. }
        | ConnectError::Hook { reason, .. } => reason_panicked(reason, depth),
        ConnectError::TraceSource { error, .. } => lookup_panicked(error, depth),
    }
}

fn reason_panicked(reason: &FailureReason, depth: usize) -> bool {
    match reason {
        FailureReason::Panicked(_) => true,
        FailureReason::Errored(redacted) => redacted_panicked(redacted, depth + 1),
        FailureReason::TimedOut { .. } | FailureReason::Skipped => false,
    }
}

#[cfg(test)]
mod shutdown_panics {
    use super::*;

    /// A panic the core caught, inside an error a transport returned.
    fn errored_with_a_panic() -> Redacted {
        let panic = PanicRecovered { stage: DispatchStage::Handler, message: Redacted::from_parts(Box::new(fmt::Error), "boom".into()) };
        Redacted::from_parts(Box::new(panic), "wrapped".into())
    }

    fn holds_a_panic(failure: ShutdownFailure) -> bool {
        let error = ShutdownError {
            report: Shutdown { signal: Signal::new("test"), abandoned: 0, terminal_skipped: 0 },
            failures: Arc::from(vec![failure]),
        };
        crate::is_panic(&(Box::new(error) as BoxError))
    }

    #[test]
    fn a_serve_end_and_a_close_whose_error_holds_a_panic_answer_alike() {
        let close = ShutdownFailure::Close { transport: TypeName::of::<()>(), reason: FailureReason::Errored(errored_with_a_panic()) };
        let serve = ShutdownFailure::Serve { transport: TypeName::of::<()>(), end: ServeEnd::Errored(errored_with_a_panic()) };
        assert_eq!((holds_a_panic(close), holds_a_panic(serve)), (true, true));
    }
}

#[cfg(test)]
mod wrapped_before_redaction {
    use super::*;
    use crate::key::Key;

    /// A user's error keeping `0` as its `source()`, redacted after it wrapped the core's error.
    #[derive(Debug)]
    struct Wrapping(BoxError);

    impl fmt::Display for Wrapping {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("the pool refused")
        }
    }

    impl Error for Wrapping {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&*self.0)
        }
    }

    fn panic() -> BoxError {
        Box::new(PanicRecovered { stage: DispatchStage::Handler, message: Redacted::from_parts(Box::new(fmt::Error), "boom".into()) })
    }

    /// `inner` under `levels` user wrappers, redacted, as a hook's `Errored` reason of a failed start.
    fn start(inner: BoxError, levels: usize) -> StartupError {
        let wrapped = (0..levels).fold(inner, |inner, _| Box::new(Wrapping(inner)) as BoxError);
        let reason = FailureReason::Errored(Redacted::from_parts(wrapped, "the pool refused".into()));
        let key = Key::of::<u8, ()>().name(BindingKind::Single);
        StartupError::Connect { error: Box::new(ConnectError::Hook { hook: HookKind::OnModuleInit, key, reason }), teardown: Vec::new() }
    }

    fn is_panic_of(error: StartupError) -> bool {
        crate::is_panic(&(Box::new(error) as BoxError))
    }

    /// A panic and a `Permanent` a user's error wrapped before redaction are both found, through
    /// one wrapper and through thirty; a wrapper holding neither answers `false` to both.
    /// Planted break: `redacted_panicked` reading the original by type alone, which misses the
    /// wrapped panic while `is_permanent` still finds the wrapped `Permanent`.
    #[test]
    fn a_panic_wrapped_before_redaction_is_found_as_a_permanent_is() {
        for levels in [1, 30] {
            assert!(is_panic_of(start(panic(), levels)), "a panic under {levels} wrappers");
            assert!(is_permanent(&start(Box::new(Permanent::new(fmt::Error)), levels)), "a `Permanent` under {levels} wrappers");
            assert!(!is_panic_of(start(Box::new(fmt::Error), levels)), "no panic under {levels} wrappers");
            assert!(!is_permanent(&start(Box::new(fmt::Error), levels)), "no `Permanent` under {levels} wrappers");
        }
    }

    /// The two predicates share the depth bound: past it neither finds what it looks for.
    #[test]
    fn past_the_depth_bound_neither_predicate_finds_its_error() {
        assert!(!is_panic_of(start(panic(), MAX_DEPTH)));
        assert!(!is_permanent(&start(Box::new(Permanent::new(fmt::Error)), MAX_DEPTH)));
    }

    fn found_under(levels: usize, redact: bool) -> bool {
        let inner: BoxError = Box::new(Permanent::new(fmt::Error));
        let wrapped = (0..levels).fold(inner, |inner, _| Box::new(Wrapping(inner)) as BoxError);
        let root: BoxError = if redact { Box::new(Redacted::from_parts(wrapped, "text".into())) } else { wrapped };
        crate::__private::find_error::<Permanent>(&root, |_| None).is_some()
    }

    /// `find_error` reads what `is_permanent` reads: a `Permanent` behind the core's own types,
    /// whose `source()` skips it, is found wherever `is_permanent` finds it.
    /// Planted break: `find_recognized` answering `None` for every type fails this test and the
    /// one below.
    #[test]
    fn find_reads_the_core_types_as_is_permanent_does() {
        let permanent = || Box::new(Permanent::new(fmt::Error)) as BoxError;
        let startup = start(permanent(), 1);
        assert!(is_permanent(&startup));
        let startup: BoxError = Box::new(startup);
        let lookup: BoxError = Box::new(LookupError::Construct {
            key: Key::of::<u8, ()>().name(BindingKind::Single),
            reason: Box::new(FailureReason::Errored(Redacted::from_parts(permanent(), "text".into()))),
        });
        let failed: BoxError = Box::new(ConstructError::Failed(permanent()));
        for (name, error) in [("startup", &startup), ("lookup", &lookup), ("construct", &failed)] {
            assert!(crate::__private::find_error::<Permanent>(error, |_| None).is_some(), "{name}");
        }
    }

    /// `find_error` reads a `Redacted`'s original, which `source()` does not reach, and shares the
    /// bound: the target at depth 31 is found and at depth 32 is not, with and without a `Redacted`
    /// at the root. Planted break: `find_in` following `source()` alone, which fails the redacted
    /// cases; a bound other than `MAX_DEPTH` fails the edge.
    #[test]
    fn find_walks_a_redacted_original_to_the_same_bound() {
        assert!(found_under(0, true));
        assert!(found_under(1, true));
        assert!(found_under(MAX_DEPTH - 2, true), "the redaction takes one level");
        assert!(!found_under(MAX_DEPTH - 1, true));
        assert!(found_under(MAX_DEPTH - 1, false));
        assert!(!found_under(MAX_DEPTH, false));
    }
}

#[cfg(test)]
mod task_panics {
    use super::*;
    use crate::redact::{SecretRegistry, redact_panic};

    /// An error keeping `0` as its `source()`, as a link keeps its connect task's panic.
    #[derive(Debug)]
    struct Kept(Redacted);

    impl fmt::Display for Kept {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("the connect ended")
        }
    }

    impl Error for Kept {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    /// A panic's message, redacted as `TaskEnd::Panicked` holds it, is a panic under the error
    /// that keeps it, and a `Redacted` error of the same text is not.
    #[test]
    fn a_task_s_panic_kept_as_a_source_is_a_panic() {
        let panicked = redact_panic(&SecretRegistry::default(), Box::new("boom"));
        let errored = Redacted::from_parts(Box::new(fmt::Error), "boom".into());
        let held = |redacted| crate::is_panic(&(Box::new(Kept(redacted)) as BoxError));
        assert_eq!((held(panicked), held(errored)), (true, false));
    }
}
