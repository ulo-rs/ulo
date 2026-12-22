use std::error::Error;
use std::fmt;

use crate::config::ConfigRef;
use crate::problems::{Problems, write_report};

/// Why a configuration read failed: every [`Problem`](crate::Problem) found, under one header.
///
/// [`Section::value`](crate::Section::value) answers it, and
/// [`Section::register`](crate::Section::register) and [`ConfigModule`](crate::ConfigModule) record
/// it through `try_value`, so [`AppBuilder::wire`](ulo::AppBuilder::wire) reports it.
/// `ConfigModule`'s `connect` hook fails with it under
/// [`deny_unread`](crate::ConfigModule::deny_unread).
///
/// The header is `configuration is invalid` for a read of the whole tree, ``section `database` is
/// invalid`` for a section read at `database`, and `configuration holds keys nothing reads` for the
/// unread-key refusal, followed by the count. Its `Display` carries every problem, one per line
/// with its path and origin, under that header. A wiring report holds the error as a
/// [`Redacted`](ulo::Redacted), whose text is the redacted `Display` and whose `source()` is
/// `None`, so every problem is in the `Display` and none only in a source. The structured list
/// stays reachable through
/// [`Redacted::downcast_ref::<ConfigError>()`](ulo::Redacted::downcast_ref).
///
/// A failed source fails every section read from its configuration. In a wiring report the first
/// section to register carries it, and its `Display` ends the first of each failed source's
/// problems with the sections blocked, ``(blocked: `database`, `http`)``; every other section's
/// error holds one problem naming the failed source, then its own. [`problems`](Self::problems)
/// answers the list without that suffix.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConfigError {
    pub(crate) header: String,
    pub(crate) problems: Problems,
    /// Set on the one section's error that carries the failed sources: it prints the sections the
    /// configuration was read as, which are all known only once the app has wired.
    pub(crate) blocked: ConfigRef,
}

const _: () = assert!(size_of::<ConfigError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl ConfigError {
    /// Every problem, in the order the report prints them.
    pub fn problems(&self) -> &Problems {
        &self.problems
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(config) = &self.blocked.0 else { return write_report(f, &self.header, &self.problems) };
        let blocked = format!(" (blocked: {})", config.section_names().join(", "));
        let mut problems = self.problems.clone();
        let mut at = 0;
        for failure in &config.loaded.failures {
            if let Some(first) = problems.list.get_mut(at) {
                first.message.push_str(&blocked);
            }
            at += failure.problems.len();
        }
        write_report(f, &self.header, &problems)
    }
}

impl Error for ConfigError {}
