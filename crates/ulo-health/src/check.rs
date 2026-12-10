//! [`Check`], the trait a module contributes, and what it answers.

use std::fmt;

use ulo::{Bound, BoxError, BoxFuture};

/// A named question the app answers about one dependency.
///
/// A module contributes one with `m.contribute::<dyn Check>()`, and a keyed module's contribution
/// keeps its key, so two keyed databases contribute two checks. A check that does not answer within
/// its [`bound`](Self::bound) is down, never up, and no result is kept between runs.
///
/// ```
/// use std::sync::Arc;
/// use std::sync::atomic::{AtomicUsize, Ordering};
/// use std::time::Duration;
/// use ulo::{Bound, BoxFuture, Module, ModuleDef, ModuleIdentity};
/// use ulo_health::{Check, Health, HealthModule};
///
/// /// Down while more than 1000 jobs wait.
/// struct QueueDepth {
///     waiting: Arc<AtomicUsize>,
/// }
///
/// impl Check for QueueDepth {
///     fn name(&self) -> &str {
///         "queue"
///     }
///
///     fn check(&self) -> BoxFuture<'_, Health> {
///         Box::pin(async move {
///             match self.waiting.load(Ordering::Relaxed) {
///                 0..=1000 => Health::Up,
///                 n => Health::down(format!("{n} jobs waiting")),
///             }
///         })
///     }
///
///     fn bound(&self) -> Bound {
///         Bound::After(Duration::from_millis(500))
///     }
/// }
///
/// struct QueueModule;
///
/// impl Module for QueueModule {
///     fn identity(&self) -> ModuleIdentity {
///         ModuleIdentity::of_type::<Self>()
///     }
///
///     fn register(&self, m: &mut ModuleDef<'_>) {
///         m.import(HealthModule::new());
///         m.contribute::<dyn Check>().value(Arc::new(QueueDepth { waiting: Arc::new(AtomicUsize::new(0)) }));
///     }
/// }
/// ```
pub trait Check: Send + Sync + 'static {
    /// The name the report and the `checks` object print.
    fn name(&self) -> &str;

    /// One evaluation, run by each probe that reads the check. The health module races it against
    /// the bound and reads a panic as down, so the future need not time itself.
    fn check(&self) -> BoxFuture<'_, Health>;

    /// How long one evaluation may take before it counts as down. `Bound::Default` is 2 s;
    /// `Bound::After(Duration::ZERO)` is refused at `connect` with [`ZeroBound`](crate::ZeroBound),
    /// where the health module first reads the collection; `Bound::Unbounded` is the opt-out.
    fn bound(&self) -> Bound {
        Bound::Default
    }

    /// The probe the check belongs to, `Probe::Readiness` by default. Integrations never
    /// contribute to liveness; an application writes `Probe::Liveness` only for a check it declares
    /// itself, since a failing liveness probe restarts the pod.
    fn probe(&self) -> Probe {
        Probe::Readiness
    }
}

/// What a check answers.
pub enum Health {
    /// The dependency answers.
    Up,
    /// Down, with a reason. The health body redacts the reason through the app before showing it;
    /// `Debug` has no app to redact with, so it prints no reason.
    Down(BoxError),
}

impl fmt::Debug for Health {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Health::Up => f.write_str("Up"),
            Health::Down(_) => f.write_str("Down(..)"),
        }
    }
}

impl Health {
    /// `Down` with `reason`: an error, a `String` or a `&str`.
    pub fn down(reason: impl Into<BoxError>) -> Self {
        Health::Down(reason.into())
    }

    /// Whether this is `Up`.
    pub fn is_up(&self) -> bool {
        matches!(self, Health::Up)
    }
}

/// The probe a check belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Probe {
    /// Whether the app should receive traffic; a failure takes the pod out of the endpoints.
    Readiness,
    /// Whether the process is alive; a failure restarts the pod.
    Liveness,
}

#[cfg(test)]
mod tests {
    use crate::run::{CheckResult, Report};

    use super::{Health, Probe};

    const PLANTED: &str = "postgres://svc:hunter2-sentinel@db/app";

    #[test]
    fn debug_prints_no_down_reason() {
        let health = Health::down(PLANTED);
        let result = CheckResult { name: String::from("db"), probe: Probe::Readiness, health: Health::down(PLANTED) };
        let report = Report { results: vec![result] };
        let shown = format!("{health:?} {report:?} {report:#?}");
        assert!(shown.contains("Down"), "{shown}");
        assert!(!shown.contains("hunter2-sentinel"), "{shown}");
    }
}
