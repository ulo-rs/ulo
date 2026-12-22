use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};

use ulo::{Bound, Dep, Module, ModuleDef, ModuleIdentity, ModuleSettings, Runtime, Signal, TaskEnd, TaskHandle};
use ulo_grpc::{GrpcHealth, ServingStatus};
use ulo_health::Readiness;

use crate::interval;

/// The module writing the overall `grpc.health.v1` status `""` from [`Readiness`]:
/// `NOT_SERVING` at `Stopping` and whenever a readiness check is down, `SERVING` otherwise.
///
/// Its init hook starts a task on the app's runtime that evaluates readiness at once and every
/// [`interval`](Self::interval) after, writing `""` through `Dep<GrpcHealth>`. Until that first
/// evaluation answers, `""` reads `SERVING`. The gRPC server writes `""` only at the drain, so
/// nothing it does at `bind` overwrites the bridge's writes.
///
/// It imports [`GrpcHealth::module`] itself, so the gRPC server and the bridge share one reporter
/// whether or not the application imports it too; two imports are one module. `Readiness` comes
/// from [`ulo_health::HealthModule`], which the application imports; without it `wire()` fails on
/// the missing `Readiness`.
///
/// An app runs one bridge: `HealthGrpc` imported from several modules is one module, and two
/// imports whose intervals differ fail `wire()` (see [`interval`](Self::interval)).
///
/// `""` turns `NOT_SERVING` in the bridge's before-shutdown hook, which runs at `Stopping`, before
/// the drain's GOAWAY, so a client polling health stops sending first. Without the bridge `""`
/// stays `SERVING` until the drain unless the application writes it. The server's own drain write
/// is a floor under it: with the hook skipped by a spent shutdown cap, `""` still reads
/// `NOT_SERVING` once the drain begins.
///
/// ```
/// use std::time::Duration;
/// use ulo::{Bound, ModuleDef};
/// use ulo_health_grpc::HealthGrpc;
///
/// fn register(m: &mut ModuleDef<'_>) {
///     m.import(ulo_health::HealthModule::new());
///     m.import(HealthGrpc::new().interval(Bound::After(Duration::from_secs(2))));
/// }
/// # let _ = register;
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HealthGrpc {
    pub(crate) interval: Bound,
}

impl HealthGrpc {
    /// The bridge re-evaluating readiness every 5 seconds.
    pub fn new() -> Self {
        HealthGrpc { interval: Bound::Default }
    }

    /// How often readiness is re-evaluated, since gRPC's `Check` reads a stored status and not a
    /// fresh evaluation: `Bound::Default` is 5 seconds, measured on the app's timer from the end of
    /// one evaluation, and `Bound::Unbounded` evaluates once at startup, leaving `""` to the
    /// before-shutdown hook's `NOT_SERVING` after it.
    /// `Bound::After(Duration::ZERO)` fails `wire()` with [`ZeroInterval`](crate::ZeroInterval).
    /// Two imports of the bridge whose intervals differ fail `wire()` with
    /// [`WiringError::DifferingSettings`](ulo::WiringError::DifferingSettings) naming both import
    /// sites; `Bound::Default` and `Bound::After(Duration::from_secs(5))` are one interval.
    pub fn interval(mut self, interval: Bound) -> Self {
        self.interval = interval;
        self
    }
}

impl Default for HealthGrpc {
    fn default() -> Self {
        HealthGrpc::new()
    }
}

/// One bridge per app: `""` has one writer, so two imports are one module and a second interval
/// is a setting `wire()` compares rather than a second bridge.
impl Module for HealthGrpc {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn settings(&self) -> ModuleSettings {
        ModuleSettings::new().with("interval", interval::period(self.interval))
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(GrpcHealth::module());
        if let Err(zero) = interval::validate(self.interval) {
            // Recorded for `wire()` to report beside every other wiring error; nothing else of the
            // bridge is registered.
            m.try_value::<Bridge, _>(Err(zero));
            return;
        }
        let interval = self.interval;
        m.singleton(move |readiness: Dep<Readiness>, health: Dep<GrpcHealth>, runtime: Dep<dyn Runtime>| async move {
            Bridge {
                readiness: (*readiness).clone(),
                health: (*health).clone(),
                runtime: runtime.into_arc(),
                interval,
                task: Mutex::new(None),
            }
        });
        m.on_init(|bridge: Dep<Bridge>| async move {
            bridge.start();
            Ok::<(), Infallible>(())
        });
        m.before_shutdown(|_signal: Signal, bridge: Dep<Bridge>| async move { bridge.stop().await });
    }
}

/// The bridge's state: what the task writes through and the task itself. It keeps no status of its
/// own; `GrpcHealth`'s stored copy is the one record per name.
pub(crate) struct Bridge {
    readiness: Readiness,
    health: GrpcHealth,
    runtime: Arc<dyn Runtime>,
    interval: Bound,
    /// Filled by the init hook, emptied by the before-shutdown hook.
    task: Mutex<Option<TaskHandle>>,
}

impl Bridge {
    /// Starts the re-evaluation task, which makes the first write.
    ///
    /// The server never writes `""` at `bind`, so the task's writes, begun in the init hook, are
    /// not overwritten when the app listens. The first evaluation runs on the task rather than in
    /// the hook: a check that never answers would otherwise fail `connect` on the hook's bound,
    /// and until the task writes, `""` holds `SERVING`, the reporter's start and what the server
    /// reports without the bridge.
    fn start(&self) {
        let reevaluation = interval::reevaluate(
            Arc::clone(&self.runtime),
            self.readiness.clone(),
            self.health.clone(),
            self.interval,
        );
        let task = ulo::Spawn::spawn(&*self.runtime, Box::pin(reevaluation));
        if let Some(earlier) = self.task.lock().unwrap_or_else(PoisonError::into_inner).replace(task) {
            earlier.abort();
        }
    }

    /// Ends the task, then writes `NOT_SERVING`.
    ///
    /// The task is awaited to its end before the write: an evaluation that began before
    /// `Stopping` can answer up, and its write after this one would undo it.
    async fn stop(&self) {
        let task = self.task.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(task) = task {
            task.abort();
            if let TaskEnd::Panicked(message) = task.await {
                tracing::warn!(%message, "the gRPC health re-evaluation task panicked, and the overall status stopped following readiness there");
            }
        }
        self.health.set_named("", ServingStatus::NotServing).await;
    }
}

/// An app whose `connect` fails after the init hook, or that is dropped without a shutdown, runs
/// no before-shutdown hook; dropping its singletons ends the task here.
impl Drop for Bridge {
    fn drop(&mut self) {
        if let Some(task) = self.task.get_mut().unwrap_or_else(PoisonError::into_inner).take() {
            task.abort();
        }
    }
}
