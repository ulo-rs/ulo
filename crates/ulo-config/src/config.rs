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
    /// Whether a `Defaults` source was added. Nothing reads it: a typed read is bounded by
    /// `DeserializeOwned` alone, so it cannot call `Default`, and the type's `#[serde(default)]`
    /// supplies what is missing.
    #[allow(dead_code)]
    pub(crate) defaults: bool,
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
    /// recorded in the value, and every section read of the result reports that failure, so it
    /// reaches [`AppBuilder::wire`](ulo::AppBuilder::wire) through each module that reads one.
    /// Reads files and the process environment synchronously, so it runs in `main` and not inside a
    /// runtime worker.
    pub fn load(self) -> Config {
        let mut tree = Tree::empty();
        let mut failures = Vec::new();
        let mut defaults = false;
        for source in &self.sources {
            let layer = source.read();
            tree.overlay(layer.tree);
            failures.extend(layer.failures);
            defaults |= layer.defaults;
        }
        Config { loaded: Arc::new(Loaded { tree, failures, defaults, consumed: Mutex::new(BTreeSet::new()) }) }
    }
}
