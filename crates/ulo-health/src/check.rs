use std::fmt;

use ulo::{Bound, BoxError, BoxFuture};

/// A named question the app answers about one dependency.
///
/// A module contributes one with `m.contribute::<dyn Check>()`, and a keyed module's contribution
/// keeps its key, so two keyed databases contribute two checks. A check that does not answer within
/// its [`bound`](Self::bound) is down, never up, and no result is kept between runs.
pub trait Check: Send + Sync + 'static {
    /// The name the report and the `checks` object print.
    fn name(&self) -> &str;

    /// One evaluation, run by each probe that reads the check. The health module races it against
    /// the bound and reads a panic as down, so the future need not time itself.
    fn check(&self) -> BoxFuture<'_, Health>;

    /// `Bound::Default` is 2 s; `Bound::After(Duration::ZERO)` is refused at `connect`, where the
    /// health module first reads the collection; `Bound::Unbounded` is the opt-out.
    fn bound(&self) -> Bound {
        Bound::Default
    }

    /// Integrations never contribute to liveness; an application writes `Probe::Liveness` only for
    /// a check it declares itself.
    fn probe(&self) -> Probe {
        Probe::Readiness
    }
}

/// What a check answers.
pub enum Health {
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
    pub fn down(reason: impl Into<BoxError>) -> Self {
        Health::Down(reason.into())
    }

    pub fn is_up(&self) -> bool {
        matches!(self, Health::Up)
    }
}

/// The probe a check belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Probe {
    Readiness,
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
