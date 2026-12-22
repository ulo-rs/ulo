//! Executions: one call, or one standalone job.
//!
//! An execution is the unit execution-scoped instances live in, the drain waits for, and
//! cancellation reaches. The transport holds the [`Execution`] for a call and `execute` holds it
//! for a standalone one; everything else holds an [`ExecutionRef`], directly or inside a
//! transport's `Cx`. Options for a new one are an [`ExecOptions`]. Three events are distinct:
//! - **Draining** is the notice: it resolves as the drain begins, after the
//!   before-shutdown stage and a moment before the servers stop accepting. No execution opens
//!   from then on, so a request arriving in that moment is refused as the drain refuses one (503
//!   with `Connection: close` on HTTP), not served.
//! - **Cancellation** fires while handles are alive: for a call when the client disconnects or
//!   its deadline passes, for a standalone execution at its deadline, and for either at the end
//!   of the drain. Completion of `execute` does not fire it. Each fires with a [`CancelReason`]
//!   that a transport reads back to pick its rendering.
//! - **End of execution** is when the [`Execution`] drops: the per-execution cache is released
//!   and execution-scoped instances drop then, whatever [`ExecutionRef`]s remain, so an instance
//!   holding one is no cycle. A transport holds the `Execution` until the reply is written, a
//!   streaming body included, so a streaming reply keeps its instances exactly as long as it
//!   runs. An `ExecutionRef` kept past the end still answers what the execution recorded, and
//!   its `get` answers `LookupError::ExecutionEnded`.

pub(crate) mod cache;
pub(crate) mod extensions;
pub(crate) mod notify;
pub(crate) mod trace;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use crate::app::shared::{AppShared, LiveSlot};
use crate::dependency::Dep;
use crate::error::{Closed, LookupError};
use crate::key::{BindingKind, Key};
use crate::execution::cache::OnceCells;
use crate::execution::extensions::{Extensions, Seeded};
use crate::execution::notify::{Cancelled, Draining, Notify};
use crate::execution::trace::{TraceContext, TraceMode};
use crate::graph::ModuleId;
use crate::module::handle::ModuleRef;
use crate::resolver::{Building, Purpose, Resolver};
use crate::transport::handler::HandlerInfo;
use crate::transport::server::DrainToken;

/// One execution, as its holder owns it. Not `Clone`: anything else takes a
/// [`handle`](Self::handle). Dropping it ends the execution: the execution-scoped instances
/// drop, the drain stops waiting for it, and every handle's `get` answers
/// `LookupError::ExecutionEnded`. Dropping it fires no cancellation.
///
/// A transport opens one per call with [`open`](Self::open), seeds the call's inputs, and holds
/// it until the reply is written. Standalone code uses
/// [`App::execute`](crate::App), [`AppHandle::execute`](crate::AppHandle::execute) or
/// `ModuleRef::execute`, which open one, lend it to a closure and drop it when the closure ends.
///
/// `Execution: Send + Sync`, and so is the `Resolver` read through it, which is what lets every
/// read's future be `Send`. A panic in an execution-scoped instance's `Drop` is caught and the
/// other instances still drop; the first such panic is logged at `warn`.
pub struct Execution {
    pub(crate) shared: Arc<ExecShared>,
    /// Declared after `shared` and dropped after the cache is released, so the drain sees the end
    /// once the execution-scoped instances are gone.
    pub(crate) _live: LiveSlot,
}

/// A cheap-clone handle to an execution, taken with [`Execution::handle`] or injected into an
/// execution-scoped or transient service as an `ExecutionRef` field. It has the methods of
/// [`Execution`] except `open`, `open_terminal`, `seed`, `route_to` and `set_trace`: a guard or a
/// subtask cannot seed an input the wiring pass never saw, and only the holder decides the
/// module and the execution's own trace context. It adds [`ExecutionRef::report_stream_end`].
///
/// A handle does not keep the execution open. Kept past the end, it answers what the execution
/// recorded, its deadline, cancellation, extensions and trace among them, and its `get` answers
/// `LookupError::ExecutionEnded` rather than building an instance for an execution that is over.
#[derive(Clone)]
pub struct ExecutionRef {
    pub(crate) shared: Arc<ExecShared>,
    /// The construction that read this handle, for a handle read at construction: see
    /// `Resolver::building`.
    pub(crate) building: Option<Arc<Building>>,
}

/// Options for a new execution, handed to `execute` or [`Execution::open`]. Each setter keeps the
/// others, so they compose in any order; [`ExecOptions::new`] sets none.
///
/// ```
/// use std::time::{Duration, Instant};
/// use ulo::ExecOptions;
///
/// let opts = ExecOptions::new()
///     .deadline(Instant::now() + Duration::from_secs(5))
///     .span(tracing::info_span!("nightly-report"));
/// ```
#[derive(Clone, Debug, Default)]
pub struct ExecOptions {
    pub(crate) deadline: Option<Instant>,
    pub(crate) trace: Option<TraceContext>,
    pub(crate) span: Option<tracing::Span>,
}

impl ExecOptions {
    /// No deadline, no inbound trace context, no span.
    pub fn new() -> Self {
        ExecOptions::default()
    }

    /// Cancellation fires with [`CancelReason::Deadline`] when `at` passes, read on the app's
    /// `Timer`. A standalone `execute` fires it itself, at once for a deadline already past and
    /// never on an app without a `Timer`; for an execution a transport opens, the transport
    /// enforces it. The closure or handler keeps running: cancellation is a signal, and the
    /// deadline is answered by [`Execution::deadline`] for code that bounds its own waits.
    pub fn deadline(self, at: Instant) -> Self {
        ExecOptions { deadline: Some(at), ..self }
    }

    /// The execution's inbound trace context, marked `Received` whatever it carried: a transport
    /// passes the context it extracted from the call, a standalone `execute` one it was handed.
    /// `Execution::trace()` answers it until a `TraceSource`'s answer replaces it. Dropped under
    /// `TraceMode::Off`.
    pub fn trace(self, ctx: TraceContext) -> Self {
        ExecOptions { trace: Some(ctx.received()), ..self }
    }

    /// A span its caller created and has not entered, to trace the execution in: with a
    /// `TraceSource` bound, the execution calls `TraceSource::start` with it and the inbound
    /// context as it opens, and records the answer through `Execution::set_trace`. A standalone
    /// `execute` then runs the closure inside the span; [`Execution::open`] leaves entering it to
    /// its caller, who keeps a clone. Without a source, or under `TraceMode::Off`, nothing is
    /// started, and `execute` enters the span alone. A transport traces a call through
    /// `ulo_transport::span::call`, which starts the source itself, and passes no span here.
    pub fn span(self, span: tracing::Span) -> Self {
        ExecOptions { span: Some(span), ..self }
    }
}

/// Why an execution was cancelled, read with [`Execution::cancel_reason`]. Written once, beside
/// the cancellation signal: the first `cancel_with` decides it, and a cancelled execution always
/// has one. A transport reads it to choose what it renders, if anything, for a cancelled call.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CancelReason {
    /// The backend observed the peer close the connection or reset the stream: a dropped response
    /// body, a closed connection, and on HTTP an h2 `RST_STREAM`. The server dropping an unread
    /// request body is not one. On RPC, a link that lost the caller: its connection closed. It
    /// is the caller's side only, never the server's own failure to send (`ReplyFailed`). gRPC
    /// never reports it: see `ClientCancelled`.
    Disconnected,
    /// A WebSocket or RPC `cancel` frame, or a gRPC caller abandoning its call. On gRPC that is
    /// every abandonment, a lost connection as well as an `RST_STREAM`: hyper drops the call's
    /// future the same way for both and reports neither the reset's code nor the connection's
    /// end to the service, so a gRPC execution reads this where HTTP would read `Disconnected`.
    ClientCancelled,
    /// A passed `grpc-timeout`, RPC `deadline-ms` header, configured route timeout, or a
    /// standalone execution's deadline. A transport renders `Timeout` for it.
    Deadline,
    /// The core's end of the drain.
    Drain,
    /// `cancel()` by whoever holds the execution.
    Explicit,
    /// The server's own side failed to send the call's answer, with nothing saying the caller
    /// left: on RPC, a broker link whose reply publish failed, or a link already closed. A
    /// transport answers nothing for it, since the path the answer takes is what failed.
    ReplyFailed,
}

/// How a reply stream ended, as `Execution::on_stream_end` callbacks receive it.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamOutcome {
    /// The stream returned `None` and the transport finished writing it.
    Completed,
    /// Dropped before that, with the execution's cancellation reason if it was cancelled. `None`
    /// when the stream was cut off without a cancellation: ended on an error item, or dropped by
    /// a transport that recorded no reason.
    CutOff(Option<CancelReason>),
}

type StreamEndFn = Box<dyn FnOnce(StreamOutcome) + Send>;

/// The state every handle to one execution shares.
pub(crate) struct ExecShared {
    pub(crate) app: Arc<AppShared>,
    /// The module the execution opened in: the dispatching controller's, the root for
    /// `App::execute`, `AppHandle::execute` and a transport that routes later, `M` for
    /// `ModuleRef::execute`.
    pub(crate) module: ModuleId,
    /// Set once by `Execution::route_to`; from then on it is the visibility every new resolver
    /// takes. A resolver built before keeps the module it was built with.
    pub(crate) routed: OnceLock<ModuleId>,
    pub(crate) cache: OnceCells,
    pub(crate) extensions: Extensions,
    pub(crate) inputs: Seeded,
    pub(crate) cancel: Arc<Notify>,
    /// Written once, before `cancel` fires, so a listener woken by the fire reads it.
    pub(crate) cancel_reason: OnceLock<CancelReason>,
    pub(crate) deadline: Option<Instant>,
    /// What `ExecOptions::trace` seeded, `Received`; `None` under `TraceMode::Off`.
    pub(crate) trace_inbound: Option<TraceContext>,
    /// Set once by `Execution::set_trace`, `Originated`; from then on what `trace()` answers.
    pub(crate) trace_own: OnceLock<TraceContext>,
    /// Set by `dispatch` before the first guard runs.
    pub(crate) handler: OnceLock<Arc<HandlerInfo>>,
    /// Set by `dispatch_late`: the error handlers now running see an error after the reply began.
    pub(crate) late: AtomicBool,
    pub(crate) stream_end: Mutex<StreamEnd>,
    /// Opened with `open_terminal`; counted in `Shutdown::terminal_skipped` when abandoned.
    pub(crate) terminal: bool,
    /// Set as the `Execution` drops, before the cache is released.
    pub(crate) ended: AtomicBool,
    /// Set by the transport immediately before the answer's final write: an execution still alive
    /// at the drain's end with it set is cancelled and not counted abandoned.
    pub(crate) committed: AtomicBool,
    /// The construction chain of the `ModuleRef` the execution was opened through; every resolver
    /// the execution hands out starts from it (`Resolver::building`).
    pub(crate) opened_by: Option<Arc<Building>>,
}

/// The reply stream's end: the outcome once reported, and the callbacks waiting for it.
#[derive(Default)]
pub(crate) struct StreamEnd {
    pub(crate) outcome: Option<StreamOutcome>,
    pub(crate) callbacks: Vec<StreamEndFn>,
}

impl Execution {
    /// Opens an execution resolving with `module`'s visibility. Refused from Draining on with
    /// `Closed`. For transports and standalone code alike. Carries the construction `module` was
    /// read for, as [`ModuleRef::execute`] does. A span in `opts` is handed to the app's
    /// `TraceSource`, as [`ExecOptions::span`] describes, before `open` returns.
    pub fn open(module: &ModuleRef, mut opts: ExecOptions) -> Result<Execution, Closed> {
        let span = opts.span.take();
        let exec = module.app.open(module.module, opts, false, module.building.clone())?;
        if let Some(span) = &span {
            module.app.start_trace(&exec, span);
        }
        Ok(exec)
    }

    /// Opens a connection's cleanup during the drain: allowed in Draining, counted in the drain
    /// and bounded by `drain_timeout` like any other execution. The token, handed to
    /// `Server::drain`, proves a transport opens it; the phase check decides whether it may, so a
    /// token used after the drain has ended gets `Closed`. A terminal execution refused, or still
    /// uncommitted when the drain ends, counts in `Shutdown::terminal_skipped`.
    /// A span in `opts` is handed to the `TraceSource` as [`open`](Self::open) hands it.
    pub fn open_terminal(token: &DrainToken, module: &ModuleRef, mut opts: ExecOptions) -> Result<Execution, Closed> {
        let _ = token;
        let span = opts.span.take();
        let exec = module.app.open(module.module, opts, true, module.building.clone())?;
        if let Some(span) = &span {
            module.app.start_trace(&exec, span);
        }
        Ok(exec)
    }

    /// Seeds an execution input, read as `Dep<T>` through the input's key by every resolver of
    /// this execution. A second seed of the same type replaces the first. Inputs are
    /// `Send + Sync`, like everything the execution holds.
    pub fn seed<T: Send + Sync + 'static>(&self, input: T) {
        self.shared.inputs.insert(input);
    }

    /// Switches the execution to `module`'s visibility. For a transport whose pre-dispatch stage
    /// runs before the route is known: it opens at the root, runs the unscoped entries, matches
    /// the route, then routes here before `dispatch`.
    ///
    /// Extensions written before the switch survive it. A resolver created before it keeps the
    /// root module, and a key that names a different binding under `module` is a second instance
    /// in the one execution, since instances sit in the cache under their binding.
    ///
    /// Takes effect once: a later call, or a `module` of another app, changes nothing.
    pub fn route_to(&self, module: &ModuleRef) {
        if Arc::ptr_eq(&module.app, &self.shared.app) {
            let _ = self.shared.routed.set(module.module);
        }
    }

    /// Records the execution's own trace context, a `TraceSource`'s answer, marked `Originated`:
    /// from then on [`trace`](Self::trace) answers it, and a client called `.within` this
    /// execution writes it out as a context originated here.
    ///
    /// For whoever holds the execution, before `dispatch`: `ulo_transport::span::call` calls it
    /// between creating the call's span and entering it, and a standalone `execute` given a span
    /// does. Takes effect once; a later call, a call once `dispatch` has begun, or a call under
    /// `TraceMode::Off` changes nothing, so a guard or a handler never sees the context change.
    pub fn set_trace(&self, ctx: TraceContext) {
        self.shared.set_trace(ctx);
    }

    /// A cheap clone, for a guard, a reply stream or a spawned subtask. It does not keep the
    /// execution open: a subtask that should finish within the execution is awaited by its holder.
    pub fn handle(&self) -> ExecutionRef {
        ExecutionRef { shared: Arc::clone(&self.shared), building: None }
    }

    /// Marks the answer committed, for the transport to call immediately before its final write:
    /// an execution still alive when the drain ends is cancelled whether committed or not, and
    /// counts in `Shutdown::abandoned` only when not. The execution stays usable while
    /// the write proceeds; a write that then fails is a lost write, not an abandoned call.
    pub fn commit(&self) {
        self.shared.committed.store(true, Ordering::Release);
    }

    /// The execution's typed bag, shared with every handle.
    pub fn extensions(&self) -> &Extensions {
        &self.shared.extensions
    }

    /// Resolves once cancellation fires, borrowing the execution; see [`Cancelled`].
    /// [`ExecutionRef::cancelled`] answers one that borrows nothing.
    pub fn cancelled(&self) -> Cancelled<'_> {
        self.shared.cancelled()
    }

    /// Whether cancellation has fired.
    pub fn is_cancelled(&self) -> bool {
        self.shared.cancel.is_fired()
    }

    /// Resolves as the drain begins, a moment before the servers stop accepting; it does not
    /// resolve through the before-shutdown stage. No execution opens from then on: a request
    /// arriving in that moment is refused, not served.
    pub fn draining(&self) -> Draining<'_> {
        self.shared.draining()
    }

    /// Whether the drain has begun; [`draining`](Self::draining) has resolved.
    pub fn is_draining(&self) -> bool {
        self.shared.is_draining()
    }

    /// The deadline [`ExecOptions::deadline`] set; `None` with none.
    pub fn deadline(&self) -> Option<Instant> {
        self.shared.deadline
    }

    /// The execution's trace context: its own once `set_trace` recorded one, the inbound one
    /// `ExecOptions::trace` seeded before that, and `None` when neither exists. A client called
    /// `.within` this execution forwards it, as it forwards the deadline.
    pub fn trace(&self) -> Option<&TraceContext> {
        self.shared.trace()
    }

    /// Fires cancellation with [`CancelReason::Explicit`] unless a reason is already written.
    /// Idempotent.
    pub fn cancel(&self) {
        self.shared.cancel_with(CancelReason::Explicit);
    }

    /// Fires cancellation with `reason`: the transport calls it when the client disconnects, sends
    /// a cancel frame or the deadline passes. The first reason written stays.
    pub fn cancel_with(&self, reason: CancelReason) {
        self.shared.cancel_with(reason);
    }

    /// The reason cancellation fired with; `None` while it has not.
    pub fn cancel_reason(&self) -> Option<CancelReason> {
        self.shared.cancel_reason.get().copied()
    }

    /// Registers `f` to run once, synchronously, when the reply stream finishes, with how it
    /// ended. Runtime-free and callable from an interceptor, which returns the reply before the
    /// stream is consumed. Registered after the end, `f` runs at once with the recorded outcome.
    /// A reply that never streams never runs it. A panic in `f` is caught and dropped wherever it
    /// runs; the callbacks after it still run.
    ///
    /// It reports the reply as written; a stream discarded before the response is sent is
    /// not a reply and reports nothing. The first report an execution receives is the one kept.
    pub fn on_stream_end(&self, f: impl FnOnce(StreamOutcome) + Send + 'static) {
        self.shared.on_stream_end(Box::new(f));
    }

    /// The handler `dispatch` is running for this execution; `None` before `dispatch` and in a
    /// standalone execution.
    pub fn handler(&self) -> Option<&HandlerInfo> {
        self.shared.handler.get().map(|info| &**info)
    }

    /// True while the error handlers run on the late path: the error arrived after the reply
    /// began streaming, so no status can change.
    pub fn is_late(&self) -> bool {
        self.shared.late.load(Ordering::Acquire)
    }

    /// `T` with this execution's module visibility, built in this execution if it is
    /// execution-scoped.
    pub async fn get<T: ?Sized + Send + Sync + 'static>(&self) -> Result<Dep<T>, LookupError> {
        self.resolver().dep::<T>().await
    }

    /// The resolver a transport reads through, for `Resolver::entries` and
    /// `FromContainer::from_container`.
    pub fn resolver(&self) -> Resolver<'_> {
        self.shared.resolver()
    }
}

impl ExecutionRef {
    /// A clone, for code written against both [`Execution::handle`] and this type.
    pub fn handle(&self) -> ExecutionRef {
        self.clone()
    }

    /// [`Execution::commit`], for a transport writing the answer through a handle.
    pub fn commit(&self) {
        self.shared.committed.store(true, Ordering::Release);
    }

    /// The execution's typed bag, readable past the execution's end.
    pub fn extensions(&self) -> &Extensions {
        &self.shared.extensions
    }

    /// Resolves once cancellation fires; see [`Cancelled`]. Owned, unlike
    /// [`Execution::cancelled`]: the future borrows nothing from the handle, so a stream built from
    /// a handle the handler took by value can carry it.
    pub fn cancelled(&self) -> Cancelled<'static> {
        Cancelled::new(self.shared.cancel.listen_owned())
    }

    /// Whether cancellation has fired.
    pub fn is_cancelled(&self) -> bool {
        self.shared.cancel.is_fired()
    }

    /// Resolves as the drain begins; see [`Draining`]. Owned, like [`cancelled`](Self::cancelled):
    /// `stream.take_until(exec.draining())` ends a reply stream at the drain.
    pub fn draining(&self) -> Draining<'static> {
        Draining::new(self.shared.app.draining.listen_owned())
    }

    /// Whether the drain has begun.
    pub fn is_draining(&self) -> bool {
        self.shared.is_draining()
    }

    /// The deadline [`ExecOptions::deadline`] set; `None` with none.
    pub fn deadline(&self) -> Option<Instant> {
        self.shared.deadline
    }

    /// See [`Execution::trace`].
    pub fn trace(&self) -> Option<&TraceContext> {
        self.shared.trace()
    }

    /// [`Execution::cancel`]: fires with [`CancelReason::Explicit`] unless a reason is already
    /// written. Idempotent.
    pub fn cancel(&self) {
        self.shared.cancel_with(CancelReason::Explicit);
    }

    /// See [`Execution::cancel_with`]. On a handle as well, since a disconnect is noticed in a
    /// task holding a clone.
    pub fn cancel_with(&self, reason: CancelReason) {
        self.shared.cancel_with(reason);
    }

    /// The reason cancellation fired with; `None` while it has not.
    pub fn cancel_reason(&self) -> Option<CancelReason> {
        self.shared.cancel_reason.get().copied()
    }

    /// See [`Execution::on_stream_end`].
    pub fn on_stream_end(&self, f: impl FnOnce(StreamOutcome) + Send + 'static) {
        self.shared.on_stream_end(Box::new(f));
    }

    /// Records how the reply stream ended and runs every `on_stream_end` callback once, in the
    /// order registered. For `ulo_transport::Tracked`, which wraps every streaming answer and
    /// reports from its `Drop`; a later report changes nothing. A callback's panic is caught, so
    /// the report never panics.
    pub fn report_stream_end(&self, outcome: StreamOutcome) {
        self.shared.report_stream_end(outcome);
    }

    /// See [`Execution::handler`].
    pub fn handler(&self) -> Option<&HandlerInfo> {
        self.shared.handler.get().map(|info| &**info)
    }

    /// See [`Execution::is_late`].
    pub fn is_late(&self) -> bool {
        self.shared.late.load(Ordering::Acquire)
    }

    /// As [`Execution::get`], while the execution lasts; once it has ended,
    /// `LookupError::ExecutionEnded` naming `T`, whatever `T`'s scope.
    pub async fn get<T: ?Sized + Send + Sync + 'static>(&self) -> Result<Dep<T>, LookupError> {
        if self.shared.ended.load(Ordering::Acquire) {
            return Err(LookupError::ExecutionEnded { key: Key::of::<T, ()>().name(BindingKind::Single) });
        }
        self.resolver().dep::<T>().await
    }

    /// The resolver a transport reads through. Once the execution has ended, every read through
    /// it answers `LookupError::ExecutionEnded`, as [`get`](Self::get) does.
    pub fn resolver(&self) -> Resolver<'_> {
        let resolver = self.shared.resolver();
        // A handle read at construction carries a chain that starts from the execution's own.
        match &self.building {
            Some(_) => resolver.within(self.building.clone()),
            None => resolver,
        }
    }
}

impl Drop for Execution {
    fn drop(&mut self) {
        self.shared.ended.store(true, Ordering::Release);
        self.shared.cache.release(&self.shared.app.config.redactor);
    }
}

impl ExecShared {
    /// The visibility a new resolver takes: the routed module once `route_to` ran, the module the
    /// execution opened in until then.
    pub(crate) fn module(&self) -> ModuleId {
        self.routed.get().copied().unwrap_or(self.module)
    }

    pub(crate) fn resolver(self: &Arc<Self>) -> Resolver<'_> {
        Resolver::new(&self.app, self.module(), Some(self), Purpose::Lookup).within(self.opened_by.clone())
    }

    pub(crate) fn trace(&self) -> Option<&TraceContext> {
        self.trace_own.get().or(self.trace_inbound.as_ref())
    }

    /// `dispatch` sets `handler` before the first guard runs, which is where the holder's window
    /// closes.
    pub(crate) fn set_trace(&self, ctx: TraceContext) {
        if self.app.config.trace == TraceMode::Off || self.handler.get().is_some() {
            return;
        }
        let _ = self.trace_own.set(ctx.originated());
    }

    pub(crate) fn cancelled(&self) -> Cancelled<'_> {
        Cancelled::new(self.cancel.listen())
    }

    pub(crate) fn draining(&self) -> Draining<'_> {
        Draining::new(self.app.draining.listen())
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.app.draining.is_fired()
    }

    /// The reason first, then the fire: a listener woken by the fire always reads a reason.
    pub(crate) fn cancel_with(&self, reason: CancelReason) {
        let _ = self.cancel_reason.set(reason);
        self.cancel.fire();
    }

    pub(crate) fn on_stream_end(&self, f: StreamEndFn) {
        let mut end = self.stream_end.lock().unwrap_or_else(PoisonError::into_inner);
        match end.outcome {
            Some(outcome) => {
                drop(end);
                run_stream_end(f, outcome);
            }
            None => end.callbacks.push(f),
        }
    }

    /// The callbacks run outside the lock: one may register another.
    pub(crate) fn report_stream_end(&self, outcome: StreamOutcome) {
        let callbacks = {
            let mut end = self.stream_end.lock().unwrap_or_else(PoisonError::into_inner);
            if end.outcome.is_some() {
                return;
            }
            end.outcome = Some(outcome);
            std::mem::take(&mut end.callbacks)
        };
        for callback in callbacks {
            run_stream_end(callback, outcome);
        }
    }
}

/// Runs one `on_stream_end` callback, dropping its panic. `Tracked` reports from its `Drop`, where
/// a panic during an unwind aborts the process and any other panic skips the callbacks after it.
/// The panic hook has already reported the panic by the time it is caught.
fn run_stream_end(callback: StreamEndFn, outcome: StreamOutcome) {
    let _ = catch_unwind(AssertUnwindSafe(move || callback(outcome)));
}
