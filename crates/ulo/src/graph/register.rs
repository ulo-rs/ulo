//! The registration walk: calls `Module::register` once per identity, follows imports in the
//! order written, and computes collection order. It records what step 1 reports and cannot see
//! once the registry is frozen: self-imports, a second registration whose settings differ, and
//! test replacements.

use std::any::TypeId;
use std::collections::HashMap;
use std::panic::Location;

use crate::binding::Qualifier;
use crate::error::wiring::{DifferingSetting, ModuleSite, WiringError};
use crate::graph::{Graph, ModuleId, boundary_key, order};
use crate::key::Key;
use crate::module::def::{ModuleDef, ModuleNode};
use crate::module::{Module, ModuleIdentity, ModuleName, ModuleSettings, Repeat};
use crate::testing::{Replacement, TestPlan};

/// Every module reached from a root, before freezing.
pub(crate) struct Registry {
    /// In first-reached order; `post_order` maps them to collection order.
    pub(crate) nodes: Vec<ModuleNode>,
    pub(crate) by_identity: HashMap<ModuleIdentity, usize>,
    /// Per node, its imports as node indices, in the order written. For a lazy registration an
    /// import of an already-frozen identity is `Import::Existing`.
    pub(crate) imports: Vec<Vec<Import>>,
    /// Depth-first post-order over imports from the root: collection order.
    pub(crate) post_order: Vec<usize>,
    /// Each module that imports an identity equal to its own, once per such import.
    pub(crate) self_imports: Vec<usize>,
    /// The modules a test's `replace_module` swapped out, each with what it would have exported.
    pub(crate) replaced: Vec<Replaced>,
    /// Each later registration of an identity already claimed whose settings differ from the
    /// claiming one's.
    pub(crate) differing: Vec<Differing>,
    /// Each repeated setting name a later registration of a claimed identity wrote and the
    /// claiming one did not, with the module it registers as: the later registration's settings
    /// are compared and then dropped, so its repeats are reported from here.
    pub(crate) repeats: Vec<(Import, Repeat)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Import {
    New(usize),
    Existing(ModuleId),
}

/// Where a registration was reached: the root of a walk, `Root` for the app's and `Load` for a
/// lazily loaded module with the `load` call, or an import written in a module.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Site {
    Root,
    Load { at: &'static Location<'static> },
    Import { importer: Import, at: &'static Location<'static> },
}

/// A second registration of `module` with settings other than the first's, or of a module whose
/// fields are not its identity.
pub(crate) struct Differing {
    pub(crate) module: Import,
    pub(crate) first: Site,
    pub(crate) second: Site,
    /// The module is `#[module(identity = type)]` with fields, so any second registration is
    /// refused and `settings` is empty.
    pub(crate) unshared: bool,
    /// Each differing setting as `(name, first value, second value)`.
    pub(crate) settings: Vec<(&'static str, Option<String>, Option<String>)>,
}

impl Differing {
    /// `None` when the settings agree and the module may be registered twice. `first` belongs to
    /// the registration holding the identity.
    pub(crate) fn of(
        module: Import,
        first: (&ModuleSettings, Site),
        second: (&ModuleSettings, Site),
    ) -> Option<Differing> {
        if first.0.unshared() || second.0.unshared() {
            return Some(Differing { module, first: first.1, second: second.1, unshared: true, settings: Vec::new() });
        }
        let settings = first.0.differences(second.0);
        (!settings.is_empty()).then_some(Differing { module, first: first.1, second: second.1, unshared: false, settings })
    }

    /// The report entry. `names` are the registry's by node, and `base` holds the modules an
    /// `Import::Existing` names and the secrets the printed values are redacted with.
    pub(crate) fn into_error(self, names: &[ModuleName], base: &Graph) -> WiringError {
        let name = |import: Import| match import {
            Import::New(node) => names[node].clone(),
            Import::Existing(id) => base.module(id).name.clone(),
        };
        let site = |site: Site| match site {
            Site::Root => ModuleSite::Root,
            Site::Load { at } => ModuleSite::Load { at },
            Site::Import { importer, at } => ModuleSite::Import { importer: name(importer), at },
        };
        if self.unshared {
            return WiringError::RegisteredTwice { module: name(self.module), first: site(self.first), second: site(self.second) };
        }
        WiringError::DifferingSettings {
            module: name(self.module),
            first: site(self.first),
            second: site(self.second),
            settings: self
                .settings
                .into_iter()
                .map(|(setting, first, second)| DifferingSetting::new(setting, first, second, &base.secrets))
                .collect(),
        }
    }
}

/// Records each repeat of `later`, a later registration of `module`, that `claimed`, the
/// registration holding the identity, does not carry and no earlier registration recorded: a
/// repeat the claiming registration carries is reported with its module.
pub(crate) fn later_repeats(
    repeats: &mut Vec<(Import, Repeat)>,
    module: Import,
    claimed: &ModuleSettings,
    later: &ModuleSettings,
) {
    for repeat in later.repeats() {
        if !claimed.repeats().contains(repeat) && !repeats.contains(&(module, *repeat)) {
            repeats.push((module, *repeat));
        }
    }
}

pub(crate) struct Replaced {
    pub(crate) original: ModuleIdentity,
    /// The original's export keys as its importers would have seen them.
    pub(crate) exports: Vec<Key>,
    /// The node the replacement registered as.
    pub(crate) replacement: usize,
}

impl Registry {
    /// Every node's diagnostic name. A module's instance number counts the earlier modules of
    /// its type and qualifier in collection order, the frozen graph's first.
    pub(crate) fn names(&self, base: Option<&Graph>) -> Vec<ModuleName> {
        let mut counts: HashMap<(TypeId, Option<Qualifier>), usize> = HashMap::new();
        for module in base.into_iter().flat_map(|base| &base.modules) {
            *counts.entry((module.identity.type_id(), module.identity.qualifier())).or_insert(0) += 1;
        }
        let mut names: Vec<Option<ModuleName>> = vec![None; self.nodes.len()];
        for &node in &self.post_order {
            let identity = &self.nodes[node].identity;
            let count = counts.entry((identity.type_id(), identity.qualifier())).or_insert(0);
            names[node] = Some(ModuleName::of(identity, *count));
            *count += 1;
        }
        names
            .into_iter()
            .zip(&self.nodes)
            .map(|(name, node)| name.unwrap_or_else(|| ModuleName::of(&node.identity, 0)))
            .collect()
    }
}

/// Registers `root` and everything it imports. Two imports of an equal identity are one module
/// and `register` runs once for it; a later one whose settings differ is recorded in
/// `differing`. A `TestPlan`'s `replace_module` swaps a module by identity before its `register`
/// runs.
pub(crate) fn register_all(root: Box<dyn Module>, plan: Option<&TestPlan>) -> Registry {
    let mut walk = Walk::new(None, plan);
    walk.reach(&*root, Site::Root);
    walk.finish()
}

/// Registers a lazily loaded module against a frozen graph. An import whose identity the graph
/// already holds links to it and is not registered again, its settings compared with the frozen
/// module's.
pub(crate) fn register_lazy(base: &Graph, module: Box<dyn Module>, at: &'static Location<'static>) -> Registry {
    let mut walk = Walk::new(Some(base), None);
    walk.reach(&*module, Site::Load { at });
    walk.finish()
}

struct Walk<'a> {
    registry: Registry,
    base: Option<&'a Graph>,
    plan: Option<&'a TestPlan>,
    /// The nodes on the import path being walked, root first: the last one is the importer, and
    /// the nearest keyed one is what a newly registered module inherits.
    path: Vec<usize>,
}

impl<'a> Walk<'a> {
    fn new(base: Option<&'a Graph>, plan: Option<&'a TestPlan>) -> Self {
        Walk {
            registry: Registry {
                nodes: Vec::new(),
                by_identity: HashMap::new(),
                imports: Vec::new(),
                post_order: Vec::new(),
                self_imports: Vec::new(),
                replaced: Vec::new(),
                differing: Vec::new(),
                repeats: Vec::new(),
            },
            base,
            plan,
            path: Vec::new(),
        }
    }

    fn finish(self) -> Registry {
        let mut registry = self.registry;
        registry.post_order = order::collection_order(&registry);
        registry
    }

    fn reach(&mut self, module: &dyn Module, site: Site) -> Import {
        let identity = module.identity();
        if let Some((base, &existing)) = self.base.and_then(|base| Some((base, base.by_identity.get(&identity)?))) {
            let frozen = base.module(existing);
            let found = Import::Existing(existing);
            let settings = module.settings();
            self.registry.differing.extend(Differing::of(found, (&frozen.settings, frozen.site), (&settings, site)));
            later_repeats(&mut self.registry.repeats, found, &frozen.settings, &settings);
            return found;
        }
        let plan = self.plan;
        if let Some(replacement) = plan.and_then(|plan| plan.replacements.iter().find(|r| r.original == identity)) {
            return self.replace(module, identity, replacement, site);
        }
        self.enter(identity, module, site)
    }

    /// Registers `replacement` where `original` was imported. The original's `register` runs
    /// once, into a node that is then dropped, only to learn what it exported: the replacement
    /// must export a superset, or freezing reports `ReplacementMissingExports`.
    fn replace(&mut self, original: &dyn Module, identity: ModuleIdentity, replacement: &'a Replacement, site: Site) -> Import {
        let import = self.enter(replacement.replacement.identity(), &*replacement.replacement, site);
        if let Import::New(node) = import
            && !self.registry.replaced.iter().any(|r| r.original == identity)
        {
            let mut scratch = ModuleNode::new(identity.clone());
            original.register(&mut ModuleDef::new(&mut scratch));
            let exports = scratch.exports.iter().map(|export| boundary_key(scratch.keyed, export.key)).collect();
            self.registry.replaced.push(Replaced { original: identity, exports, replacement: node });
        }
        import
    }

    fn enter(&mut self, identity: ModuleIdentity, module: &dyn Module, site: Site) -> Import {
        if let Some(&node) = self.registry.by_identity.get(&identity) {
            let found = Import::New(node);
            // A module importing itself is one mistake, reported as the self-import: the settings
            // it would differ in are not compared. An import closing a cycle through other
            // modules links to the module like any later import of an identity, settings compared.
            if self.path.last() == Some(&node) {
                self.registry.self_imports.push(node);
                return found;
            }
            let claimed = &self.registry.nodes[node];
            let settings = module.settings();
            self.registry.differing.extend(Differing::of(found, (&claimed.settings, claimed.site), (&settings, site)));
            later_repeats(&mut self.registry.repeats, found, &claimed.settings, &settings);
            return found;
        }

        // The identity is claimed before the imports are followed, so an import closing a cycle,
        // a module importing itself among them, meets the node already claimed instead of
        // registering again.
        let index = self.registry.nodes.len();
        let mut node = ModuleNode::new(identity.clone());
        node.settings = module.settings();
        node.site = site;
        // Every module on the path has registered and been pushed already, its `keyed` set, so the
        // nearest keyed one is known here. A module in an import cycle reads the path the walk
        // reached it by first, as a module two importers share does (`ModuleDef::qualifier`).
        node.inherited_keyed = self.path.iter().rev().find_map(|&ancestor| self.registry.nodes[ancestor].keyed);
        module.register(&mut ModuleDef::new(&mut node));
        let imports = std::mem::take(&mut node.imports);
        self.registry.nodes.push(node);
        self.registry.by_identity.insert(identity, index);
        self.registry.imports.push(Vec::new());

        self.path.push(index);
        for import in imports {
            let reached = self.reach(&*import.module, Site::Import { importer: Import::New(index), at: import.at });
            self.registry.imports[index].push(reached);
        }
        self.path.pop();
        Import::New(index)
    }
}
