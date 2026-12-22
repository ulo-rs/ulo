use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use crate::source::{Source, SourceFailure};
use crate::tree::{Origin, Tree};

/// Every source's values merged into one tree, each value carrying its [`Origin`], as
/// [`ConfigBuilder::load`] read them.
///
/// Build one in `main` with [`Config::builder`], then read it with [`Section::read`] or import a
/// [`ConfigModule`] over it. A `Config` is a cheap handle: clone it into every module that reads a
/// section. The clones share one record of which keys a section has read, which
/// `ConfigModule` reports from at `connect`. It holds the values of every source, secrets
/// included, and its `Debug` prints none of them.
///
/// [`Section::read`]: crate::Section::read
/// [`ConfigModule`]: crate::ConfigModule
#[derive(Clone)]
pub struct Config {
    pub(crate) loaded: Arc<Loaded>,
}

pub(crate) struct Loaded {
    pub(crate) tree: Tree,
    pub(crate) failures: Vec<SourceFailure>,
    /// Whether a source was the whole process environment with no prefix.
    pub(crate) unprefixed_process: bool,
    /// The path of every section read from this configuration, for the report of a failed source.
    sections: Mutex<BTreeSet<String>>,
    /// The section whose registration reports the failed sources in full.
    reporter: Mutex<Option<String>>,
    /// The paths of the leaves a section read consumed, shared by every clone of the `Config`.
    consumed: Mutex<BTreeSet<String>>,
}

impl Config {
    /// An empty builder; add sources with [`ConfigBuilder::source`] in the order they layer, then
    /// [`ConfigBuilder::load`].
    pub fn builder() -> ConfigBuilder {
        ConfigBuilder { sources: Vec::new() }
    }

    pub(crate) fn mark_consumed(&self, paths: BTreeSet<String>) {
        let mut consumed = self.loaded.consumed.lock().unwrap_or_else(PoisonError::into_inner);
        consumed.extend(paths);
    }

    pub(crate) fn note_section(&self, path: &str) {
        self.loaded.sections.lock().unwrap_or_else(PoisonError::into_inner).insert(path.to_owned());
    }

    /// The sections read so far, as a report names them.
    pub(crate) fn section_names(&self) -> Vec<String> {
        let sections = self.loaded.sections.lock().unwrap_or_else(PoisonError::into_inner);
        sections.iter().map(|path| if path.is_empty() { String::from("the whole configuration") } else { format!("`{path}`") }).collect()
    }

    /// Whether the section at `path` is the one whose registration reports the failed sources in
    /// full: the first to ask, and the same section again on a later `wire()` of the same value.
    pub(crate) fn reports_failures(&self, path: &str) -> bool {
        let mut reporter = self.loaded.reporter.lock().unwrap_or_else(PoisonError::into_inner);
        reporter.get_or_insert_with(|| path.to_owned()) == path
    }

    /// Each source that failed to load, as a report names it.
    pub(crate) fn failed_sources(&self) -> Vec<String> {
        self.loaded.failures.iter().map(|failure| format!("`{}`", failure.source)).collect()
    }

    /// How many problems at the head of every section's report come from the failed sources.
    pub(crate) fn source_problems(&self) -> usize {
        self.loaded.failures.iter().map(|failure| failure.problems.len()).sum()
    }

    /// Every leaf supplied by a source that no section read has consumed so far.
    pub(crate) fn unread(&self) -> Vec<(String, Origin)> {
        let consumed = self.loaded.consumed.lock().unwrap_or_else(PoisonError::into_inner);
        self.loaded
            .tree
            .leaves()
            .into_iter()
            .filter(|(path, _)| !consumed.contains(path))
            .map(|(path, node)| (path, node.origin.clone()))
            .collect()
    }
}

/// A configuration kept inside a value that must stay comparable and hashable by what it reports:
/// a section or an error that names the sections its configuration was read as when it is
/// printed. It takes no part in equality or hashing.
#[derive(Clone, Default)]
pub(crate) struct ConfigRef(pub(crate) Option<Config>);

impl PartialEq for ConfigRef {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ConfigRef {}

impl std::hash::Hash for ConfigRef {
    fn hash<H: std::hash::Hasher>(&self, _: &mut H) {}
}

impl fmt::Debug for ConfigRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConfigRef")
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config").finish_non_exhaustive()
    }
}

/// Collects sources in the order they layer; built by [`Config::builder`].
pub struct ConfigBuilder {
    sources: Vec<Box<dyn Source>>,
}

impl ConfigBuilder {
    /// Adds a source that overrides every source added before it.
    ///
    /// A value from this source replaces the value at the same path in an earlier one, and tables
    /// merge key by key, so a later source that sets `http.port` keeps an earlier `http.host`. A
    /// table replaces a scalar at its path, and a scalar a table. An array is a value like any
    /// other: a later array replaces an earlier one whole.
    pub fn source(mut self, source: impl Source + 'static) -> Self {
        self.sources.push(Box::new(source));
        self
    }

    /// Reads every source in the order added and merges them.
    ///
    /// Never fails: a source that is missing (unless `.optional()`), unreadable or malformed is
    /// recorded in the value, and every section read of the result fails with that failure
    /// ([`Section::value`](crate::Section::value)), since a section cannot know which keys the
    /// failed source would have supplied. [`AppBuilder::wire`](ulo::AppBuilder::wire) reports
    /// its problems once: the first section to register carries them, naming every section read
    /// from the configuration, and each other section names the failed source and reports its own
    /// problems.
    ///
    /// Reads files and the process environment synchronously, so it runs in `main` and not inside a
    /// runtime worker.
    pub fn load(self) -> Config {
        let mut tree = Tree::empty();
        let mut failures = Vec::new();
        let mut unprefixed_process = false;
        for source in &self.sources {
            let layer = source.read();
            tree.overlay(layer.tree);
            failures.extend(layer.failures);
            unprefixed_process |= layer.unprefixed_process;
        }
        Config {
            loaded: Arc::new(Loaded {
                tree,
                failures,
                unprefixed_process,
                sections: Mutex::new(BTreeSet::new()),
                reporter: Mutex::new(None),
                consumed: Mutex::new(BTreeSet::new()),
            }),
        }
    }
}
