//! [`AppHandle`], the shared view of a connected app, and [`Phase`], where the app is in its
//! life.

use std::borrow::Cow;
use std::future::Future;
use std::panic::Location;
use std::sync::Arc;
use std::time::Duration;

use crate::app::load;
use crate::app::shared::AppShared;
use crate::binding::Qualifier;
use crate::dependency::Dep;
use crate::error::{Closed, DispatchStage, LoadError, LookupError, RuntimeMissing, Shutdown, ShutdownError};
use crate::execution::notify::Draining;
use crate::execution::trace::{TraceMode, TraceSource};
use crate::execution::{ExecOptions, Execution};
use crate::lifecycle::phase::Phase as Stage;
use crate::lifecycle::shutdown;
use crate::module::Module;
use crate::module::handle::ModuleRef;
use crate::redact::{Redacted, redact, redact_as, scrub_text};
use crate::runtime::Runtime;
use crate::signal::Signal;
use crate::timer::{BoxError, Timer};
use crate::transport::Transport;
use crate::transport::controller::MountedHandler;
use crate::transport::handler::HandlerInfo;
use crate::transport::pipeline::caught;
use crate::transport::server::mounted_parts;

/// A `Clone + Send + Sync` view of the app's shared state, available from `Connected` on.
///
/// `serve(self)` consumes only the `Bound` typestate, so a handle taken before `serve` keeps
/// working while the app serves. A background loop holding one reads [`draining`](Self::draining)
/// to stop pulling work when the transports stop accepting, and runs each unit of work through
/// [`execute`](Self::execute) so the drain waits for it: the drain tracks executions, not tasks.
///
/// A handle is a view, not an owner: keep the `App`, or the future serving it, alive for as long
/// as the app serves. A handle kept past the `App` value's drop holds the app's shared state. A
/// [`close`](Self::close) called before the drop keeps the servers and closes them; with none
/// called the drop released them, [`phase`](Self::phase) reads [`Phase::Closed`],
/// [`draining`](Self::draining) has resolved, and a `close` called later answers
/// [`ShutdownFailure::Dropped`](crate::ShutdownFailure::Dropped). See [`App`](crate::App).
///
/// Taken with `handle()` on a connected or bound app, and handed to every server's `prepare`.
///
/// ```
/// use ulo::{AppHandle, ExecOptions};
///
/// /// Pulls work until the drain begins; each unit is an execution the drain waits for.
/// async fn worker(app: AppHandle) {
///     while !app.is_draining() {
///         let ran = app.execute(ExecOptions::new(), async |_exec| { /* one unit of work */ }).await;
///         if ran.is_err() {
///             break; // `Closed`: the drain began between the check and the call.
///         }
///     }
/// }
/// ```
#[derive(Clone)]
pub struct AppHandle {
    pub(crate) shared: Arc<AppShared>,
}

impl AppHandle {
    /// `T` with the root module's visibility, outside any execution; see
    /// [`App::get`](crate::App::get).
    pub async fn get<T: ?Sized + Send + Sync + 'static>(&self) -> Result<Dep<T>, LookupError> {
        self.shared.get_root::<T>().await
    }

    /// The one module of type `M`; see [`App::module`](crate::App::module).
    pub fn module<M: 'static>(&self) -> Result<ModuleRef, LookupError> {
        self.shared.find_module::<M>(None)
    }

    /// The instance of `M` imported as `.keyed::<Q>()`; see
    /// [`App::module_keyed`](crate::App::module_keyed).
    pub fn module_keyed<M: 'static, Q: 'static>(&self) -> Result<ModuleRef, LookupError> {
        self.shared.find_module::<M>(Some(Qualifier::of::<Q>()))
    }

    /// The module whose identity is `config`'s; see [`App::module_of`](crate::App::module_of). Unlike
    /// [`load`](Self::load), it never wires or builds anything.
    pub fn module_of<M: Module>(&self, config: &M) -> Result<ModuleRef, LookupError> {
        self.shared.module_of(config)
    }

    /// A standalone execution with the root module's visibility; see [`App::execute`](crate::App::execute).
    /// A stream built from the execution is consumed inside the closure: it ends when `execute`
    /// returns.
    pub async fn execute<F, R>(&self, opts: ExecOptions, f: F) -> Result<R, Closed>
    where
        F: AsyncFnOnce(&Execution) -> R,
    {
        let root = self.shared.graph().root;
        self.shared.execute(root, opts, None, f).await
    }

    /// Wires `module` against the frozen graph, every error collected, then connects it through
    /// its own readiness checks and init hooks. Loading an equal identity twice returns the
    /// existing handle, or `LoadError::Wiring` holding `WiringError::DifferingSettings` when the
    /// settings differ, its second site naming this call. A `#[module(identity = type)]` module
    /// with fields is the exception: its fields are not compared, so two loads of it cannot be
    /// told equal, and a second load answers `LoadError::Wiring` holding
    /// `WiringError::RegisteredTwice` in place of the existing handle.
    ///
    /// Loads run one at a time. A loaded module's singletons are built and its init and bootstrap
    /// hooks run before the future answers; its before-shutdown, destroy and shutdown hooks run at
    /// the app's shutdown, ahead of the base graph's, latest load first. Nothing the base graph
    /// already holds sees the new module's bindings.
    ///
    /// Await the future to its end, or spawn it. Dropped while the module connects, it undoes
    /// nothing: the module stays in the graph partly connected, a later load of the same module
    /// answers its handle as if it had loaded, a singleton not yet built reads as
    /// `LookupError::NotReady`, and its init and bootstrap hooks that had not completed do not run
    /// again. Its shutdown hooks still run, at the app's shutdown, on the singletons it had built.
    ///
    /// A shutdown does not wait for a load under way. The load goes on beside it and can answer `Ok`
    /// on an app already closed, with none of the shutdown hooks run on what it built after their
    /// step had passed.
    ///
    /// # Errors
    ///
    /// - `LoadError::Closed` from the before-shutdown stage on.
    /// - `LoadError::Refused` for what a running graph cannot take: a controller, module metadata
    ///   such as middleware, a global export, an execution input, or a contribution to a
    ///   collection the running graph already holds or reads.
    /// - `LoadError::Wiring` with every wiring error found in what the load brought, and for the
    ///   second loads above.
    /// - `LoadError::Connect` for a construction, readiness check, init hook or bootstrap hook
    ///   that failed. The destroy hooks of what the load had initialized run, the graph is put back
    ///   and the singletons it built drop, so a later load of the same module starts again.
    #[track_caller]
    pub fn load(&self, module: impl Module) -> impl Future<Output = Result<ModuleRef, LoadError>> {
        let at = Location::caller();
        async move { load::load(&self.shared, Box::new(module), at).await }
    }

    /// Shuts the app down and answers the outcome: one of shutdown's three triggers, beside
    /// `serve`'s signal and a transport's `serve` ending, and it ends `serve`. A `close` during a
    /// running shutdown starts nothing: it waits for the same shutdown, ignores its own signal and
    /// returns the same outcome.
    ///
    /// The call claims the app's servers and the returned future's first poll triggers the
    /// shutdown. The future holds what the shutdown needs and borrows nothing from the handle, so
    /// it can be spawned. Await it, or spawn it, where it is made: the claim it holds keeps the
    /// servers and the app's shared state, so one stored in state the app owns, a singleton among
    /// it, holds the app from inside the app, and no drop reaches either.
    ///
    /// A `close` called before the `App` value drops keeps the servers, polled before the drop or
    /// after it: its drain and close step reach every one, each server's `close` runs, and the
    /// shutdown's hooks run. Dropped before its close step, polled or not, with the `App` value
    /// gone and no other `close` holding a claim, it releases them unclosed as it drops, their
    /// drops running on the thread dropping it, and the phase reads `Closed` and `draining()`
    /// resolves from then on. A `close` called once a drop has released them, the
    /// close step not ended, answers `Err` carrying
    /// [`ShutdownFailure::Dropped`](crate::ShutdownFailure::Dropped) and runs no hook, whatever
    /// other `close` is held beside it. See
    /// [`App`](crate::App).
    ///
    /// Dropped after its first poll while the `App` value lives, the shutdown stops where it stood
    /// and the next `close` or `serve` resumes it. What had completed does not run again: a hook,
    /// a transport's `drain` or a transport's `close` the drop cut before it completed runs again,
    /// from its start, in the resumed shutdown, and what it records there is in the outcome. The
    /// resumed drain keeps the window's end the first runner fixed, and waits for the transports'
    /// `drain`s it enters again as for live executions; the resumed close step bounds each `close`
    /// it runs again from what is left of the cap, or by `hook_timeout` from its own start.
    pub fn close(&self, signal: Signal) -> impl Future<Output = Result<Shutdown, ShutdownError>> + Send + use<> {
        shutdown::close(&self.shared, signal)
    }

    /// Resolves as the drain begins; the same notice as an execution's `draining()`, resolving at
    /// the same moment. It also resolves when the `App` value's drop, or the last `close` claim's,
    /// releases the servers before a shutdown closed them.
    pub fn draining(&self) -> Draining<'_> {
        Draining::new(self.shared.draining.listen())
    }

    /// Whether [`draining`](Self::draining) has resolved.
    pub fn is_draining(&self) -> bool {
        self.shared.draining.is_fired()
    }

    /// The drain window `AppBuilder::drain_timeout` set, ten seconds unset; zero on an app without
    /// a `Timer`, which abandons live executions at once. A transport whose host server drains on
    /// its own clock passes this to it, so the window is set in one place.
    pub fn drain_timeout(&self) -> Duration {
        self.shared.config.drain()
    }

    /// The app's `Timer`, the object `Dep<dyn Timer>` resolves to; `None` on an app built with
    /// neither a `Timer` nor a `Runtime`. For code holding an `AppHandle` rather than a `Dep`: a
    /// link, which `Link::prepare` hands one, or a host embedding the app.
    pub fn timer(&self) -> Option<&Arc<dyn Timer>> {
        self.shared.config.timer.as_ref()
    }

    /// The `dyn TraceSource` the root module saw at `connect`, resolved once after every singleton
    /// was built; `None` with none bound, under `TraceMode::Off`, and before `connect` has
    /// finished. Read with no await, which is what lets
    /// `ulo_transport::span::call`, a synchronous function, call it.
    pub fn trace_source(&self) -> Option<&Arc<dyn TraceSource>> {
        self.shared.trace_source.get()
    }

    /// The mode `AppBuilder::trace` set, `TraceMode::On` unset. A transport reads it to skip
    /// extracting a context under `Off`; `Execution::open` drops one it is handed in any case.
    pub fn trace_mode(&self) -> TraceMode {
        self.shared.config.trace
    }

    /// The app's `Runtime`, the object `Dep<dyn Runtime>` resolves to; `None` on an app built
    /// without one. The app's runtime is the core's wrapper around the one given, which spawns on
    /// it and redacts a spawned task's panic with the app's secrets; it is not that object, so
    /// nothing reaches the given runtime's own type through it, a downcast included. Its clock is
    /// [`timer`](Self::timer)'s: the same object, unless a `.timer(..)` was given, in either
    /// order with `.runtime(..)`, when this times with that timer's clock.
    pub fn runtime(&self) -> Option<&Arc<dyn Runtime>> {
        self.shared.config.runtime.as_ref()
    }

    /// Where the app is in its life, for a health or readiness endpoint: from `Draining` on the
    /// app refuses new work, the moment `is_draining()` turns true. `Closed` once a shutdown
    /// has run its last step, and once a drop released the servers before a shutdown closed them.
    pub fn phase(&self) -> Phase {
        match self.shared.phase.get() {
            Stage::Wired | Stage::Connecting | Stage::Running => Phase::Running,
            Stage::Stopping => Phase::Stopping,
            Stage::Draining => Phase::Draining,
            Stage::Destroying => Phase::Destroying,
            Stage::Closed => Phase::Closed,
        }
    }

    /// Runs the graph's own redaction over `err`: every `Secret` registered with this app is
    /// replaced, and userinfo is stripped from anything shaped like a URL. For code
    /// outside the core that stores an outside error where it may be printed, such as a typed
    /// header's decode error in `ExtractError::Malformed`. Its text is the error's own, so an
    /// error quoting input the caller sent goes through [`redact_as`](Self::redact_as).
    pub fn redact(&self, err: BoxError) -> Redacted {
        redact(&self.shared.graph().secrets, err)
    }

    /// An outside error kept under a text written for it: `text`, scrubbed as
    /// [`redact`](Self::redact) scrubs, is what the `Redacted` prints, and `err` is reached through
    /// [`Redacted::original`] and [`Redacted::downcast_ref`] alone. For an error whose own text
    /// quotes input the caller sent, such as a decoder's: `ulo_transport::decode_json` keeps
    /// serde_json's error under a message built from the failure's structure.
    pub fn redact_as(&self, err: BoxError, text: String) -> Redacted {
        redact_as(&self.shared.graph().secrets, err, text)
    }

    /// The same redaction over a text: every registered `Secret` replaced by `[redacted]`, and the
    /// userinfo of anything shaped like a URL. For text that leaves the app as written, such as the
    /// message of an error a transport sends to the caller. A secret is matched when it is at
    /// least four characters long, counted in `char`s; a shorter one is never matched, since it
    /// would replace ordinary words. The text comes back borrowed when nothing in it was replaced.
    ///
    /// The scan is one pass over the text, testing at each position only the secrets that start
    /// with its byte, longest first, so a secret holding another is replaced whole.
    pub fn redact_text<'t>(&self, text: &'t str) -> Cow<'t, str> {
        scrub_text(&self.shared.graph().secrets, text)
    }

    /// Every mounted handler, of every transport, with its transport key, route or pattern and
    /// metadata, in the order the controllers mounted them: for a routes dump, an API document or
    /// an admin endpoint. [`App::handlers`](crate::App::handlers) reads the same list before
    /// `connect`.
    pub fn handlers(&self) -> Vec<Arc<HandlerInfo>> {
        handler_infos(&self.shared)
    }

    /// The mounted handlers of transport `T`, with their modules, enhancer tiers and handler
    /// values, as a `Server<Transport = T>` receives them through `Mounted`. For code holding
    /// an `AppHandle` alone: the upgrade handler on the HTTP server's port finds a same-port
    /// gateway's handlers through it.
    ///
    /// Refused as `listen()` refuses a transport on an app with no `Runtime`, since a handler's
    /// call runs on it and needs the clock its deadlines run on.
    pub fn mounted<T: Transport>(&self) -> Result<Vec<MountedHandler<T>>, RuntimeMissing> {
        mounted_parts::<T>(self).map(|(handlers, _)| handlers)
    }

    /// The root module, whose visibility a lookup naming no module uses. A transport opens an
    /// execution here when the route is not known yet, and routes it with `Execution::route_to`.
    pub fn root(&self) -> ModuleRef {
        self.shared.root()
    }

    /// Polls `fut` and turns a panic in it into `PanicRecovered { stage, .. }`, its message
    /// redacted, as `dispatch` does for its own stages. For a transport's pre-dispatch stage, whose
    /// entries run outside `dispatch` and still reach the error handlers on a panic.
    pub async fn catch_panic<R, F>(&self, stage: DispatchStage, fut: F) -> Result<R, BoxError>
    where
        F: Future<Output = Result<R, BoxError>>,
    {
        let graph = self.shared.graph();
        caught(stage, &graph.secrets, fut).await
    }
}

/// The app's phase as [`AppHandle::phase`] reports it. An `AppHandle` exists from `Connected` on,
/// so the phases before it read as `Running`. Ordered: a later phase compares greater, and the
/// app never moves back.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Phase {
    /// Serving, or connected and not yet serving.
    Running,
    /// The before-shutdown stage: traffic is normal and `is_draining()` is false.
    Stopping,
    /// From stop-accepting to the drain's end: new executions are refused.
    Draining,
    /// From the first destroy hook on: singleton lookups answer `LookupError::Closed`.
    Destroying,
    /// The shutdown has run its last step, or a drop released the servers before a shutdown
    /// closed them.
    Closed,
}

/// The `HandlerInfo` of every handler in `shared`'s graph, in mount order.
pub(crate) fn handler_infos(shared: &AppShared) -> Vec<Arc<HandlerInfo>> {
    shared.graph().handlers.iter().map(|handler| Arc::clone(&handler.info)).collect()
}
