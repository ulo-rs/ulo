//! `grpc.health.v1` over tonic-health, and the reporter an application sets statuses through.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Mutex;
use tonic::server::NamedService;
use tonic_health::ServingStatus;
use tonic_health::pb::health_server::HealthServer;
use tonic_health::server::{HealthReporter, HealthService};
use ulo::DynamicModule;

/// The `grpc.health.v1` statuses the gRPC server serves, and the handle an application sets them
/// through. Every clone shares one set of statuses.
///
/// Import [`GrpcHealth::module`] and inject `Dep<GrpcHealth>`: the server finds the same value
/// when it prepares and serves its statuses. Without the import the server keeps one of its own,
/// which nothing else can reach, and `grpc.health.v1` still answers.
///
/// ```
/// use ulo::ModuleDef;
/// use ulo_grpc::{GrpcHealth, ServingStatus};
///
/// fn register(m: &mut ModuleDef<'_>) {
///     m.import(GrpcHealth::module());
/// }
///
/// // Called by a component holding `Dep<GrpcHealth>` once the app serves.
/// async fn database_lost(health: &GrpcHealth) {
///     health.set_named("users.v1.UserService", ServingStatus::NotServing).await;
/// }
/// # let _ = (register, database_lost);
/// ```
///
/// Who writes what:
/// - The overall status `""` reads SERVING from the start. The server writes nothing to it at
///   `bind`, and NOT_SERVING when the drain begins.
/// - Each service a handler's method path names, `users.v1.UserService`, is written SERVING when
///   the server binds and NOT_SERVING when the drain begins. Until `bind` it has no status.
/// - The application writes any name, those two included, through [`set`](Self::set) and
///   [`set_named`](Self::set_named). The last write to a name wins, so a write before `bind` to a
///   service the server knows is overwritten by the server's SERVING.
///
/// Each write compares with the last status written for the name and reaches tonic-health's
/// reporter only when it changes it, so a `Watch` subscriber receives one message per change, as
/// `grpc.health.v1` specifies; tonic-health on its own sends one on every write. The comparison
/// and the write hold one lock, so two writers to one name do not interleave.
///
/// tonic-health answers a `Watch` on a name nothing has written with `NOT_FOUND` and ends the
/// call, where `grpc.health.v1` streams `SERVICE_UNKNOWN` and keeps it open; its
/// [`ServingStatus`] has no `SERVICE_UNKNOWN`. Kubernetes' gRPC probe sends `Check`, which
/// tonic-health answers as the specification does, `NOT_FOUND` for a name nothing has written.
/// The health service runs no scoped [`PreDispatch`](crate::PreDispatch) entry.
#[derive(Clone)]
pub struct GrpcHealth {
    reporter: HealthReporter,
    written: Arc<Mutex<HashMap<String, ServingStatus>>>,
    /// Set by `delegate_overall`; read only by `set_by_server`, for `""`.
    delegated: Arc<AtomicBool>,
}

impl GrpcHealth {
    pub(crate) fn new() -> Self {
        GrpcHealth {
            reporter: HealthReporter::new(),
            written: Arc::new(Mutex::new(HashMap::from([(String::new(), ServingStatus::Serving)]))),
            delegated: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The global module binding one `GrpcHealth`, which the gRPC server serves through
    /// `grpc.health.v1`. Importing it twice, or from several modules, binds one value.
    pub fn module() -> DynamicModule {
        DynamicModule::new::<GrpcHealth, ()>((), |m| {
            m.value(GrpcHealth::new());
            m.export::<GrpcHealth>();
            m.global();
        })
        .label("GrpcHealth")
    }

    /// Records the caller as the one writer of the overall status `""`, through
    /// [`set_named`](Self::set_named). It changes nothing the server writes: the server's `bind`
    /// writes only the services its handlers' paths name, not `""`, and the drain writes `""`
    /// `NOT_SERVING` either way. A write to `""` before `listen()` stands until the drain with or
    /// without this call. The drain's write is a floor: whatever the caller wrote, `""` reads
    /// `NOT_SERVING` once the drain begins, so a caller that never writes it, or whose own write
    /// was skipped by a spent shutdown cap, still stops a client polling health before the GOAWAY.
    ///
    /// `ulo-health-grpc`'s bridge calls it from its init hook. Calling it twice is calling it once.
    pub fn delegate_overall(&self) {
        self.delegated.store(true, Ordering::Release);
    }

    /// Sets the status of the service `S` names by its
    /// [`NamedService::NAME`], `S` being a tonic server type.
    /// `ulo-build` writes no server, so a service answered by handlers is set by name, through
    /// [`set_named`](Self::set_named). Unchanged, it sends nothing.
    pub async fn set<S: NamedService>(&self, status: ServingStatus) {
        self.write(S::NAME, status).await;
    }

    /// Sets the status of the service named `name`, its fully qualified proto name
    /// `users.v1.UserService`, or of the overall status `""`. Unchanged, it sends nothing. A name
    /// no handler answers is served as written.
    pub async fn set_named(&self, name: &str, status: ServingStatus) {
        self.write(name, status).await;
    }

    /// The status last written for `name`, `""` for the overall status, whoever wrote it; `None`
    /// for a name nothing has written, and SERVING for `""` before any write. This is the copy
    /// every write compares with, so it is what `Check` answers for the name, and a test or a
    /// supervisor can read what the drain left without a client whose connection the shutdown may
    /// close first.
    pub async fn status(&self, name: &str) -> Option<ServingStatus> {
        self.written.lock().await.get(name).copied()
    }

    /// A write the server makes at `bind`, which leaves `""` alone once
    /// [`delegate_overall`](Self::delegate_overall) has run. The server passes the service names of
    /// its handler paths, which are `""` only for a marker `PATH` beginning `//`.
    pub(crate) async fn set_by_server(&self, name: &str, status: ServingStatus) {
        if name.is_empty() && self.delegated.load(Ordering::Acquire) {
            return;
        }
        self.write(name, status).await;
    }

    /// The drain's `NOT_SERVING` for `name`, `""` included whether or not it was delegated.
    pub(crate) async fn set_at_drain(&self, name: &str) {
        self.write(name, ServingStatus::NotServing).await;
    }

    /// The lock is held across the reporter's write, so a second writer to the name reads the copy
    /// only once the first write has reached the reporter.
    async fn write(&self, name: &str, status: ServingStatus) {
        let mut written = self.written.lock().await;
        if written.get(name) == Some(&status) {
            return;
        }
        self.reporter.set_service_status(name, status).await;
        written.insert(name.to_owned(), status);
    }

    /// `grpc.health.v1.Health` answering this reporter's statuses.
    pub(crate) fn service(&self) -> HealthServer<HealthService> {
        HealthServer::new(HealthService::from_health_reporter(self.reporter.clone()))
    }
}
