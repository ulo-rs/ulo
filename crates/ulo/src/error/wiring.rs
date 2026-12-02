use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::panic::Location;

use crate::graph::visibility::two_versions;
use crate::hooks::HookKind;
use crate::key::{BindingKind, Key, KeyName, role_spelling};
use crate::module::{ModuleName, colliding_names};
use crate::redact::{Redacted, SecretRegistry, scrub};
use crate::runtime::Runtime;
use crate::scope::ScopeKind;
use crate::timer::Timer;
use crate::type_name::{TypeName, short_type_name};

/// Every failure `wire()` found, one entry each, in the order the six steps of §10.1 found
/// them. `Display` writes the full report:
///
/// ```text
/// error: wiring failed with 2 errors
///
///   × missing dependency `dyn Mailer`
///     ├─ needed by UserService (param `mailer`) in UsersModule
///     └─ help: import a module that exports `dyn Mailer`, or provide it in UsersModule
///
///   × scope violation: singleton `ReportService` depends on per-execution data
///     └─ ReportService → AuditContext (execution) → Ext<CurrentUser>
///        help: declare ReportService #[injectable(execution)], or inject a factory
/// ```
///
/// Type names are cut to their last path segment. Where the report would print two different
/// types alike, `a::Config` and `b::Config`, whether as a key's type, as its qualifier or as a
/// transport, it prints those types with their full paths, and the rest of each key short; two different
/// modules printing alike, `billing::Module` and `users::Module`, print with their full paths. Which
/// names an entry stores as values and which it carries in rendered text follows
/// [`TypeName`](crate::TypeName)'s rule. A [`WiringError`] displayed on its own applies the same
/// rule to the keys, transports and modules it names.
///
/// `Debug` writes the same report, so `main` returning `Box<dyn Error>` prints it.
pub struct WiringErrors {
    errors: Vec<WiringError>,
}

const _: () = assert!(size_of::<WiringErrors>() < 128, "clippy's `result_large_err` fires at 128 bytes");

impl WiringErrors {
    pub(crate) fn new(errors: Vec<WiringError>) -> Self {
        WiringErrors { errors }
    }

    pub fn iter(&self) -> std::slice::Iter<'_, WiringError> {
        self.errors.iter()
    }

    pub fn len(&self) -> usize {
        self.errors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.errors.is_empty()
    }
}

impl<'a> IntoIterator for &'a WiringErrors {
    type Item = &'a WiringError;
    type IntoIter = std::slice::Iter<'a, WiringError>;

    fn into_iter(self) -> Self::IntoIter {
        self.errors.iter()
    }
}

impl fmt::Display for WiringErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.errors.len();
        let noun = if count == 1 { "error" } else { "errors" };
        write!(f, "error: wiring failed with {count} {noun}")?;
        let full = Collisions {
            types: TypeName::colliding(self.errors.iter().flat_map(WiringError::type_names)),
            modules: colliding_names(self.errors.iter().flat_map(|error| error.module_names())),
        };
        for error in &self.errors {
            let text = Rendered { error, full: &full }.to_string();
            let mut lines = text.lines();
            if let Some(first) = lines.next() {
                write!(f, "\n\n  × {first}")?;
            }
            for line in lines {
                write!(f, "\n    {line}")?;
            }
        }
        Ok(())
    }
}

impl fmt::Debug for WiringErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Error for WiringErrors {}

/// One wiring failure. `at` is the source location of the registration call that declared the
/// offending item, captured with `#[track_caller]`.
#[non_exhaustive]
#[derive(Debug)]
pub enum WiringError {
    /// Step 1: a module importing an identity equal to its own, `path` the module's name twice,
    /// importer then import. That import's settings are not compared, so a self-import with other
    /// settings is this entry alone. Modules importing one another through other modules are
    /// accepted: an import decides what a module sees, and a cycle that blocks construction is a
    /// dependency cycle, [`Cycle`](WiringError::Cycle).
    #[non_exhaustive]
    ImportCycle { path: Vec<ModuleName> },
    /// Step 1: a re-export of a key the module cannot see.
    #[non_exhaustive]
    ReexportNotVisible { module: ModuleName, key: KeyName, at: &'static Location<'static> },
    /// Step 1: a re-export of a key the module sees from several sources.
    #[non_exhaustive]
    ReexportAmbiguous { module: ModuleName, key: KeyName, sources: Vec<ModuleName>, at: &'static Location<'static> },
    /// Step 1: an execution input declared inside a keyed module.
    #[non_exhaustive]
    KeyedInput { module: ModuleName, key: KeyName, at: &'static Location<'static> },
    /// Step 1: a keyed module keyed again, `m.keyed::<Inner>().keyed::<Outer>()`. The module's
    /// identity carries `outer` and its exports `inner`, so the two disagree for every module
    /// written this way. `module` is the module as its identity names it.
    #[non_exhaustive]
    NestedKeyed { module: ModuleName, outer: TypeName, inner: TypeName },
    /// Step 1: a second registration of an identity already registered, whose
    /// [`Module::settings`](crate::Module::settings) differ from the first's. The two are one
    /// module and only the first registers, so the second's settings would go unused. `first`
    /// is the registration holding the identity, `second` the later one; `settings` holds each
    /// setting that differs, in the order the first wrote them. Also answered by `load` for a
    /// module whose identity the graph holds.
    #[non_exhaustive]
    DifferingSettings { module: ModuleName, first: ModuleSite, second: ModuleSite, settings: Vec<DifferingSetting> },
    /// Step 1: a second registration of a module declared `#[module(identity = type)]` that has
    /// fields. Its fields are not its identity, so two registrations of its type would be one
    /// module with the second's fields unused; it is registered once. `first` is the
    /// registration holding the identity, `second` the later one. Also answered by `load`.
    #[non_exhaustive]
    RegisteredTwice { module: ModuleName, first: ModuleSite, second: ModuleSite },
    /// Step 1: a setting name written twice in one module's
    /// [`Module::settings`](crate::Module::settings). `first` is the
    /// [`ModuleSettings::with`](crate::ModuleSettings::with) call that recorded it and `second`
    /// the repeat, so a module appending its settings to an adapter's or an exporter's names the
    /// adapter's or exporter's line beside its own.
    #[non_exhaustive]
    DuplicateSetting { setting: &'static str, module: ModuleName, first: &'static Location<'static>, second: &'static Location<'static> },
    /// Step 1: `export::<T>()` of a key the module does not bind. `imported` when the module sees
    /// the key through an import, which leaves through `reexport`; `near` is a key the module
    /// binds that is spelled the same up to a trailing `+ Send + Sync`, or by its last path
    /// segment.
    #[non_exhaustive]
    ExportNotBound { module: ModuleName, key: KeyName, imported: bool, near: Option<KeyName>, at: &'static Location<'static> },

    /// Step 2: a second single binding for a key in one module, naming both source locations.
    #[non_exhaustive]
    DuplicateBinding { key: KeyName, module: ModuleName, first: &'static Location<'static>, second: &'static Location<'static> },
    /// Step 2: `provide` and `contribute` under one key.
    #[non_exhaustive]
    KindMix { key: KeyName, module: ModuleName, single: &'static Location<'static>, collection: &'static Location<'static> },
    /// Step 2: an alias whose target nothing visible binds.
    #[non_exhaustive]
    DanglingAlias { alias: KeyName, target: KeyName, module: ModuleName, at: &'static Location<'static> },
    /// Step 2: a controller registered as a provider, where its handlers would never mount. The
    /// type is known to be a controller in two ways, and an entry is reported once whichever
    /// holds:
    /// - the graph registers it as a controller too, with `ModuleDef::controller` in any module:
    ///   `controller_at` names that module and registration, and the provider registration is
    ///   any of them, `provide`, a factory (`with`, `singleton`, `provide_with` and the rest), a
    ///   value or a contribution;
    /// - its `Construct::dependencies` marks it ([`Dependencies::mark`](crate::Dependencies::mark)),
    ///   as the impl `#[injectable]` and `#[controller]` write does for a `Controller`, and it is
    ///   registered through `provide`, `provide_with`, `try_provide_with` or `Contribute::provide`:
    ///   `controller_at` is `None`.
    ///
    /// Neither sees a type the graph never registers as a controller when it is bound by a value,
    /// a factory closure or a `Construct` impl that does not mark it; a contribution by value,
    /// already an `Arc` of the collection's type; or a generic type whose `Controller` impl covers
    /// some instantiations only, which the macro's probe cannot read where the type is generic.
    /// `key` is the binding's key, a contribution's the collection's.
    #[non_exhaustive]
    ControllerProvided {
        key: KeyName,
        controller: TypeName,
        module: ModuleName,
        at: &'static Location<'static>,
        controller_at: Option<(ModuleName, &'static Location<'static>)>,
    },
    /// Step 2: the `Err` a `try_value` recorded, redacted: `ModuleDef::try_value`, or
    /// `Contribute::try_value`, whose `key` is the collection's.
    #[non_exhaustive]
    ValueFailed { module: ModuleName, key: KeyName, error: Redacted, at: &'static Location<'static> },
    /// Step 2: a qualified contribution under a role key, `key` the qualified collection. A
    /// transport reads only the role key's unqualified collection.
    #[non_exhaustive]
    QualifiedRoleContribution { key: KeyName, module: ModuleName, at: &'static Location<'static> },
    /// Step 2: a single binding under a role key, through its primary key, an `also_as` key or an
    /// alias. A transport reads enhancers only from the role key's collection. `key` is the
    /// binding's key that names the role key, qualified as the binding is, and `at` the call that
    /// registered the binding.
    #[non_exhaustive]
    SingleRoleBinding { key: KeyName, module: ModuleName, at: &'static Location<'static> },
    /// Step 2: two `.ready(..)` checks on one binding.
    #[non_exhaustive]
    DuplicateReadiness { key: KeyName, module: ModuleName, first: &'static Location<'static>, second: &'static Location<'static> },
    /// Step 2: an execution input a transport declares through `Transport::inputs` that has a
    /// second source. `first` is a transport's declaration; `second` is a module's
    /// `input::<T>().seeded_by::<Tr>()` naming another seeder, a later transport's declaration,
    /// or a single binding.
    #[non_exhaustive]
    InputConflict { key: KeyName, first: InputOrigin, second: InputOrigin },
    /// Step 2, tests: an override that matches no binding. `keyed` names a keyed module whose
    /// qualifier the override's key carries and which binds the key unqualified, as a keyed
    /// module's bindings are: `.in_module_keyed::<M, Q>()` reaches that binding as written.
    #[non_exhaustive]
    OverrideUnmatched { key: KeyName, keyed: Option<ModuleName>, at: &'static Location<'static> },
    /// Step 2, tests: an override that matches several bindings, listing every match; scope it
    /// with `.in_module::<M>()` or replace all with `.everywhere()`.
    #[non_exhaustive]
    OverrideAmbiguous { key: KeyName, matches: Vec<ModuleName>, at: &'static Location<'static> },
    /// Step 2, tests: `.in_module::<M>()` over several instances of `M`; name one with
    /// `.in_module_keyed::<M, Q>()` or `.in_module_of(&config)`.
    #[non_exhaustive]
    OverrideModuleAmbiguous { module: &'static str, candidates: Vec<ModuleName>, at: &'static Location<'static> },
    /// Step 2, tests: an override that would change a key's kind; `override_many` replaces a
    /// whole collection.
    #[non_exhaustive]
    OverrideKind { key: KeyName, expected: BindingKind, found: BindingKind, at: &'static Location<'static> },
    /// Step 2, tests: `override_value::<dyn Timer>`. Hint: "set it with `TestApp::timer(..)`".
    #[non_exhaustive]
    TimerOverride { at: &'static Location<'static> },
    /// Step 2, tests: `override_value::<dyn Runtime>`. Hint: "set it with `TestApp::runtime(..)`".
    #[non_exhaustive]
    RuntimeOverride { at: &'static Location<'static> },
    /// Step 2, tests: a `replace_module` replacement that does not export a superset of the
    /// original's keys.
    #[non_exhaustive]
    ReplacementMissingExports { original: ModuleName, replacement: ModuleName, missing: Vec<KeyName> },
    /// Step 2, tests: a `replace_module` whose original no module imports, the same stale mock an
    /// override that matches nothing is.
    #[non_exhaustive]
    ReplacementUnmatched { original: ModuleName, at: &'static Location<'static> },
    /// Step 2, tests: a second `replace_module` of an original already replaced, naming both
    /// calls. Wiring applies the first.
    #[non_exhaustive]
    DuplicateReplacement { original: ModuleName, first: &'static Location<'static>, second: &'static Location<'static> },
    /// Step 2: a controller's `.at(prefix)` that none of its handlers reads, every one belonging
    /// to a transport whose `Transport::READS_PREFIX` is `false`, an RPC pattern or a gRPC method
    /// path. `transports` lists those transports, each once, empty for a controller that mounts
    /// no handler; `at` is the `.at(..)` call.
    #[non_exhaustive]
    UnreadPrefix { controller: KeyName, module: ModuleName, prefix: String, transports: Vec<TypeName>, at: &'static Location<'static> },

    /// Step 3: an injection point whose key the module cannot see. `consumer` names what reads
    /// it, as in ``UserService (param `mailer`)``. `near` is a visible key spelled the same up to
    /// a trailing `+ Send + Sync`, or by its last path segment, with the module exporting it.
    #[non_exhaustive]
    Missing { key: KeyName, consumer: String, module: ModuleName, near: Option<(KeyName, ModuleName)> },
    /// Step 3: an injection point whose key the module sees from several sources, naming each.
    #[non_exhaustive]
    Ambiguous { key: KeyName, consumer: String, module: ModuleName, sources: Vec<(ModuleName, &'static Location<'static>)> },
    /// Step 3: a binding that is not a controller reads a controller's key, through its
    /// construction, a hook, its readiness check or an alias. A controller is the edge of the
    /// application, reached by its transport alone. `consumer` names the reader as `Missing`
    /// does; `module` is the reader's module, and `controller_module` the controller's.
    #[non_exhaustive]
    ControllerRead { controller: KeyName, consumer: String, module: ModuleName, controller_module: ModuleName },

    /// Step 4: the full path, as in `A → B → C → A`, each step with its module.
    #[non_exhaustive]
    Cycle { path: Vec<(KeyName, ModuleName)> },

    /// Step 5: a binding that cannot run in an execution depends on per-execution data. `path`
    /// is the dependency path that introduces it, each step as printed. `by_closure` when a
    /// factory closure builds the binding rather than a `Construct` type, so its scope is
    /// written where the closure is registered, not on an `#[injectable]`. `controller` when the
    /// binding is a controller, whose scope is written on its `#[controller]`.
    #[non_exhaustive]
    ScopeViolation { binding: KeyName, declared: ScopeKind, by_closure: bool, controller: bool, module: ModuleName, path: Vec<String> },
    /// Step 5: hooks on an `Auto` binding the scope pass inferred per-execution, a contribution
    /// declared by closure included.
    #[non_exhaustive]
    HooksOnPerExecution { binding: KeyName, module: ModuleName },
    /// Step 5: an enhancer a handler declares by closure in an explicit singleton scope, which
    /// reads per-execution data. `closure` names it, as in ``method-level guard #2 of
    /// UsersController::get``, and the report writes the module that registers the handler's
    /// controller and the handler's `transport` after it, as in `in UsersModule (Http)`; `role` is
    /// `guard`, `interceptor` or `error handler`; `path` runs from the injection point to the read
    /// of execution data.
    #[non_exhaustive]
    ClosureScopeViolation {
        closure: String,
        module: ModuleName,
        transport: TypeName,
        role: &'static str,
        path: Vec<String>,
        at: &'static Location<'static>,
    },
    /// Step 5: a hook, readiness, module-hook or metadata closure that reads `Ext`,
    /// `ExecutionRef`, an execution input or a per-execution key, where no execution exists.
    /// `closure` names it, as in ``readiness check of `PgPool` in DbModule``; `path` runs from the
    /// injection point to the read of execution data. A metadata value has no `at`.
    #[non_exhaustive]
    ClosureNeedsExecution { closure: String, path: Vec<String>, at: Option<&'static Location<'static>> },
    /// Step 5: a non-optional input read on a path from a handler whose transport does not seed
    /// it. `steps` holds the steps after the handler, each binding between it and the read and
    /// then the injection point; the report writes the handler and its `transport` ahead of them.
    /// `module` registers the handler's controller.
    #[non_exhaustive]
    InputNotSeeded { handler: String, module: ModuleName, transport: TypeName, input: KeyName, seeder: TypeName, steps: Vec<String> },

    /// Step 6: an explicit bound with no `Timer`. `item` names the bounded item, as in
    /// ``readiness `.attempt_timeout` of `PgPool` ``.
    #[non_exhaustive]
    BoundWithoutTimer { item: String, at: &'static Location<'static> },
    /// Step 6: a readiness `.backoff(..)` on an app with no `Timer`, which cannot wait between
    /// attempts. `binding` is the checked binding as printed, and `at` the last `.backoff(..)`
    /// call.
    #[non_exhaustive]
    BackoffWithoutTimer { binding: String, at: &'static Location<'static> },
    /// Step 6: a builder knob set on an app with no `Timer`.
    #[non_exhaustive]
    KnobWithoutTimer { knob: &'static str },
    /// Step 6: a bound of `After(Duration::ZERO)` on a construction, a readiness check, one of its
    /// attempts or a hook, which would time the item out before it starts. Refused whatever the
    /// app's clock, and reported instead of `BoundWithoutTimer` on an app with none. `binding` is
    /// the binding the item belongs to, `None` for a module's own hook; `at` is the call that wrote
    /// the bound, or the registration that brought the type in for a trait const. Hint:
    /// `.unbounded()`.
    #[non_exhaustive]
    ZeroBound { item: BoundItem, binding: Option<KeyName>, module: ModuleName, at: &'static Location<'static> },
    /// Step 6: `construct_timeout` or `hook_timeout` set to `Duration::ZERO`, which would end
    /// every item left at `Default` before it starts. `knob` is the builder method's name and
    /// `at` the call that set it. Hint: `.unbounded()` on the items.
    #[non_exhaustive]
    ZeroDefault { knob: &'static str, at: &'static Location<'static> },
    // Last: a variant added before others changes their discriminants, which cargo-semver-checks
    // reports as a break.
    /// Step 3: an injection point whose key the module cannot see, read as a key a module the
    /// application imports binds ([`Requirement::dep_imported`](crate::Requirement::dep_imported)):
    /// `import` is that module as the application writes the import, such as
    /// `ulo_ws::WsModule::for_root()` for a WebSocket gateway on the HTTP server's port.
    /// `consumer` names the reader as `Missing` does.
    #[non_exhaustive]
    NotImported { key: KeyName, consumer: String, module: ModuleName, import: &'static str },
}

/// The item a bound is written on, as [`WiringError::ZeroBound`] names it.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundItem {
    /// The construction: `.timeout(..)` after the registration, or `CONSTRUCT_TIMEOUT`.
    Construction,
    /// A readiness check as a whole: `.timeout(..)` after `.ready(..)`.
    ReadinessWhole,
    /// One attempt of a readiness check: `.attempt_timeout(..)`.
    ReadinessAttempt,
    /// A hook: `.timeout(..)` after an `on_*`, or the hook trait's `TIMEOUT`.
    Hook(HookKind),
}

impl fmt::Display for BoundItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BoundItem::Construction => f.write_str("construction"),
            BoundItem::ReadinessWhole => f.write_str("readiness check"),
            BoundItem::ReadinessAttempt => f.write_str("readiness attempt"),
            BoundItem::Hook(kind) => write!(f, "`{kind}` hook"),
        }
    }
}

impl WiringError {
    /// Every key this entry prints, for the check that decides which keys print with their full
    /// paths.
    fn key_names(&self) -> Vec<&KeyName> {
        match self {
            WiringError::ReexportNotVisible { key, .. }
            | WiringError::ReexportAmbiguous { key, .. }
            | WiringError::KeyedInput { key, .. }
            | WiringError::DuplicateBinding { key, .. }
            | WiringError::KindMix { key, .. }
            | WiringError::ValueFailed { key, .. }
            | WiringError::QualifiedRoleContribution { key, .. }
            | WiringError::SingleRoleBinding { key, .. }
            | WiringError::DuplicateReadiness { key, .. }
            | WiringError::InputConflict { key, .. }
            | WiringError::OverrideUnmatched { key, .. }
            | WiringError::OverrideAmbiguous { key, .. }
            | WiringError::OverrideKind { key, .. }
            | WiringError::ControllerProvided { key, .. }
            | WiringError::NotImported { key, .. }
            | WiringError::Ambiguous { key, .. } => vec![key],
            WiringError::ExportNotBound { key, near, .. } => std::iter::once(key).chain(near).collect(),
            WiringError::DanglingAlias { alias, target, .. } => vec![alias, target],
            WiringError::ReplacementMissingExports { missing, .. } => missing.iter().collect(),
            WiringError::Missing { key, near, .. } => std::iter::once(key).chain(near.iter().map(|(bound, _)| bound)).collect(),
            WiringError::Cycle { path } => path.iter().map(|(key, _)| key).collect(),
            WiringError::ScopeViolation { binding, .. } | WiringError::HooksOnPerExecution { binding, .. } => vec![binding],
            WiringError::InputNotSeeded { input, .. } => vec![input],
            WiringError::UnreadPrefix { controller, .. } | WiringError::ControllerRead { controller, .. } => vec![controller],
            WiringError::ZeroBound { binding, .. } => binding.iter().collect(),
            WiringError::ImportCycle { .. }
            | WiringError::NestedKeyed { .. }
            | WiringError::DifferingSettings { .. }
            | WiringError::RegisteredTwice { .. }
            | WiringError::DuplicateSetting { .. }
            | WiringError::OverrideModuleAmbiguous { .. }
            | WiringError::TimerOverride { .. }
            | WiringError::RuntimeOverride { .. }
            | WiringError::ReplacementUnmatched { .. }
            | WiringError::DuplicateReplacement { .. }
            | WiringError::ClosureNeedsExecution { .. }
            | WiringError::ClosureScopeViolation { .. }
            | WiringError::BoundWithoutTimer { .. }
            | WiringError::BackoffWithoutTimer { .. }
            | WiringError::ZeroDefault { .. }
            | WiringError::KnobWithoutTimer { .. } => Vec::new(),
        }
    }

    /// Every type name this entry prints, for the check that decides which print with their full
    /// paths: each key's type and qualifier, and the transports an input or closure entry names.
    /// A key's kind plays no part: `a::Config` and `b::Config (collection)` collide too.
    fn type_names(&self) -> Vec<TypeName> {
        let keys = self.key_names().into_iter().flat_map(|name| name.key().type_names());
        let transports = match self {
            WiringError::InputNotSeeded { transport, seeder, .. } => vec![*transport, *seeder],
            WiringError::ClosureScopeViolation { transport, .. } => vec![*transport],
            WiringError::UnreadPrefix { transports, .. } => transports.clone(),
            WiringError::InputConflict { first, second, .. } => first.type_names().into_iter().chain(second.type_names()).collect(),
            WiringError::NestedKeyed { outer, inner, .. } => vec![*outer, *inner],
            WiringError::ControllerProvided { controller, .. } => vec![*controller],
            WiringError::ImportCycle { .. }
            | WiringError::DifferingSettings { .. }
            | WiringError::RegisteredTwice { .. }
            | WiringError::DuplicateSetting { .. }
            | WiringError::ReexportNotVisible { .. }
            | WiringError::ReexportAmbiguous { .. }
            | WiringError::KeyedInput { .. }
            | WiringError::ExportNotBound { .. }
            | WiringError::DuplicateBinding { .. }
            | WiringError::KindMix { .. }
            | WiringError::DanglingAlias { .. }
            | WiringError::ValueFailed { .. }
            | WiringError::QualifiedRoleContribution { .. }
            | WiringError::SingleRoleBinding { .. }
            | WiringError::DuplicateReadiness { .. }
            | WiringError::OverrideUnmatched { .. }
            | WiringError::OverrideAmbiguous { .. }
            | WiringError::OverrideModuleAmbiguous { .. }
            | WiringError::OverrideKind { .. }
            | WiringError::TimerOverride { .. }
            | WiringError::RuntimeOverride { .. }
            | WiringError::ReplacementMissingExports { .. }
            | WiringError::ReplacementUnmatched { .. }
            | WiringError::DuplicateReplacement { .. }
            | WiringError::Missing { .. }
            | WiringError::NotImported { .. }
            | WiringError::Ambiguous { .. }
            | WiringError::Cycle { .. }
            | WiringError::ScopeViolation { .. }
            | WiringError::HooksOnPerExecution { .. }
            | WiringError::ClosureNeedsExecution { .. }
            | WiringError::BoundWithoutTimer { .. }
            | WiringError::BackoffWithoutTimer { .. }
            | WiringError::KnobWithoutTimer { .. }
            | WiringError::ControllerRead { .. }
            | WiringError::ZeroDefault { .. }
            | WiringError::ZeroBound { .. } => Vec::new(),
        };
        keys.chain(transports).collect()
    }

    /// Every module name this entry holds as a `ModuleName`, for the same check over modules.
    fn module_names(&self) -> Vec<&ModuleName> {
        match self {
            WiringError::ImportCycle { path } => path.iter().collect(),
            WiringError::ReexportNotVisible { module, .. }
            | WiringError::KeyedInput { module, .. }
            | WiringError::ExportNotBound { module, .. }
            | WiringError::DuplicateBinding { module, .. }
            | WiringError::KindMix { module, .. }
            | WiringError::DanglingAlias { module, .. }
            | WiringError::ValueFailed { module, .. }
            | WiringError::QualifiedRoleContribution { module, .. }
            | WiringError::SingleRoleBinding { module, .. }
            | WiringError::DuplicateReadiness { module, .. }
            | WiringError::ScopeViolation { module, .. }
            | WiringError::HooksOnPerExecution { module, .. }
            | WiringError::UnreadPrefix { module, .. }
            | WiringError::NestedKeyed { module, .. }
            | WiringError::DuplicateSetting { module, .. }
            | WiringError::NotImported { module, .. }
            | WiringError::ClosureScopeViolation { module, .. }
            | WiringError::InputNotSeeded { module, .. }
            | WiringError::ZeroBound { module, .. } => vec![module],
            WiringError::ControllerRead { module, controller_module, .. } => vec![module, controller_module],
            WiringError::ControllerProvided { module, controller_at, .. } => {
                std::iter::once(module).chain(controller_at.iter().map(|(controller_module, _)| controller_module)).collect()
            }
            WiringError::DifferingSettings { module, first, second, .. } | WiringError::RegisteredTwice { module, first, second } => {
                std::iter::once(module).chain(first.importer()).chain(second.importer()).collect()
            }
            WiringError::ReexportAmbiguous { module, sources, .. } => std::iter::once(module).chain(sources).collect(),
            WiringError::OverrideUnmatched { keyed, .. } => keyed.iter().collect(),
            WiringError::OverrideAmbiguous { matches, .. } => matches.iter().collect(),
            WiringError::OverrideModuleAmbiguous { candidates, .. } => candidates.iter().collect(),
            WiringError::ReplacementMissingExports { original, replacement, .. } => vec![original, replacement],
            WiringError::ReplacementUnmatched { original, .. } | WiringError::DuplicateReplacement { original, .. } => {
                vec![original]
            }
            WiringError::Missing { module, near, .. } => {
                std::iter::once(module).chain(near.iter().map(|(_, exporter)| exporter)).collect()
            }
            WiringError::Ambiguous { module, sources, .. } => {
                std::iter::once(module).chain(sources.iter().map(|(source, _)| source)).collect()
            }
            WiringError::Cycle { path } => path.iter().map(|(_, module)| module).collect(),
            WiringError::InputConflict { first, second, .. } => first.module().into_iter().chain(second.module()).collect(),
            WiringError::OverrideKind { .. }
            | WiringError::TimerOverride { .. }
            | WiringError::RuntimeOverride { .. }
            | WiringError::ClosureNeedsExecution { .. }
            | WiringError::BoundWithoutTimer { .. }
            | WiringError::BackoffWithoutTimer { .. }
            | WiringError::ZeroDefault { .. }
            | WiringError::KnobWithoutTimer { .. } => Vec::new(),
        }
    }

    /// The entry, each key and module in `full` printed with its full paths.
    fn render(&self, f: &mut fmt::Formatter<'_>, full: &Collisions) -> fmt::Result {
        let show = |name: &KeyName| name.text_in(&full.types);
        let show_module =
            |name: &ModuleName| if full.modules.contains(name) { format!("{name:#}") } else { name.to_string() };
        let type_text = |name: &KeyName| name.key().type_name().written(&full.types);
        let show_type = |name: TypeName| name.written(&full.types);
        match self {
            WiringError::ImportCycle { path } => tree(
                f,
                format!("{} imports itself", path.first().map(show_module).unwrap_or_default()),
                vec!["help: remove the import; a module sees its own bindings without importing itself".to_owned()],
            ),
            WiringError::ReexportNotVisible { module, key, at } => {
                let key = show(key);
                let module = show_module(module);
                tree(
                    f,
                    format!("re-export of `{key}` from {module}, which {module} cannot see"),
                    vec![
                        format!("declared at {}", place(at)),
                        format!("help: import a module that exports `{key}`, or remove the re-export"),
                    ],
                )
            }
            WiringError::ReexportAmbiguous { module, key, sources, at } => {
                let key = show(key);
                let module = show_module(module);
                let mut items: Vec<String> = sources.iter().map(|s| format!("exported by {}", show_module(s))).collect();
                items.push(format!("declared at {}", place(at)));
                items.push(format!("help: import `{key}` into {module} from one module only"));
                tree(f, format!("ambiguous re-export of `{key}` in {module}"), items)
            }
            WiringError::KeyedInput { module, key, at } => tree(
                f,
                format!("execution input `{}` declared in the keyed module {}", show(key), show_module(module)),
                vec![
                    format!("declared at {}", place(at)),
                    "help: inputs are app-wide and belong to transports; declare it in a module that is not keyed"
                        .to_owned(),
                ],
            ),
            WiringError::ExportNotBound { module, key, imported, near, at } => {
                let key = show(key);
                let module = show_module(module);
                let help = match near {
                    Some(near) => format!("help: {module} binds `{}`; the export names `{key}`", show(near)),
                    None if *imported => format!(
                        "help: an import of {module} provides `{key}`; re-export it with `reexport`, or bind it in {module}"
                    ),
                    None => format!("help: bind `{key}` in {module}, or remove the export"),
                };
                tree(
                    f,
                    format!("export of `{key}` from {module}, which {module} does not bind"),
                    vec![format!("declared at {}", place(at)), help],
                )
            }
            WiringError::DuplicateBinding { key, module, first, second } => tree(
                f,
                format!("duplicate binding for `{}` in {}", show(key), show_module(module)),
                vec![
                    format!("first bound at {}", place(first)),
                    format!("bound again at {}", place(second)),
                    "help: remove one, or give one a qualifier with `.qualified::<Q>()`".to_owned(),
                ],
            ),
            WiringError::KindMix { key, module, single, collection } => tree(
                f,
                format!("`{}` is bound both as a single binding and as a collection in {}", show(key), show_module(module)),
                vec![
                    format!("single binding at {}", place(single)),
                    format!("contribution at {}", place(collection)),
                    "help: contribute every entry with `contribute::<T>()` and read them as `Many<T>`, or bind it once"
                        .to_owned(),
                ],
            ),
            WiringError::DanglingAlias { alias, target, module, at } => {
                let target = show(target);
                let module = show_module(module);
                tree(
                    f,
                    format!("alias `{}` in {module} points at `{target}`, which {module} cannot see", show(alias)),
                    vec![
                        format!("declared at {}", place(at)),
                        format!("help: bind `{target}` in {module}, or import a module that exports it"),
                    ],
                )
            }
            WiringError::ControllerProvided { key, controller, module, at, controller_at } => {
                let controller = show_type(*controller);
                let module = show_module(module);
                let head = if key.kind() == BindingKind::Collection {
                    format!("the controller `{controller}` in {module} is contributed to `{}`", show(key))
                } else {
                    format!("the controller `{controller}` in {module} is registered as a provider")
                };
                let mut items = vec![format!("registered as a provider at {}", place(at))];
                let help = match controller_at {
                    Some((controller_module, controller_at)) => {
                        items.push(format!(
                            "registered as a controller in {} at {}",
                            show_module(controller_module),
                            place(controller_at)
                        ));
                        "help: remove the provider registration; a type the controllers share is a separate `#[injectable]` type".to_owned()
                    }
                    None => format!("help: register it with `m.controller::<{controller}>()`, or list it under `controllers`"),
                };
                items.push("a controller is reached through its transport, and a provider registration never mounts its handlers".to_owned());
                items.push(help);
                tree(f, head, items)
            }
            WiringError::ValueFailed { module, key, error, at } => tree(
                f,
                format!("the value for `{}` in {} failed to build: {error}", show(key), show_module(module)),
                vec![format!("recorded by `try_value` at {}", place(at))],
            ),
            WiringError::QualifiedRoleContribution { key, module, at } => {
                let role = role_spelling(&type_text(key));
                tree(
                    f,
                    format!("a qualified contribution to the role key `{role}` in {} is read by no transport", show_module(module)),
                    vec![
                        format!("contributed as `{}` at {}", role_spelling(&show(key)), place(at)),
                        format!("help: contribute it unqualified; a transport reads only `{role}`"),
                    ],
                )
            }
            WiringError::SingleRoleBinding { key, module, at } => {
                let role = role_spelling(&type_text(key));
                tree(
                    f,
                    format!("a single binding under the role key `{role}` in {} is read by no transport", show_module(module)),
                    vec![
                        format!("bound as `{}` at {}", role_spelling(&show(key)), place(at)),
                        format!("help: contribute it: `into {role}: [..]`, or `m.contribute::<{role}>()`"),
                    ],
                )
            }
            WiringError::DuplicateReadiness { key, module, first, second } => tree(
                f,
                format!("two readiness checks on `{}` in {}", show(key), show_module(module)),
                vec![
                    format!("first `.ready(..)` at {}", place(first)),
                    format!("second `.ready(..)` at {}", place(second)),
                    "help: fold both into one check".to_owned(),
                ],
            ),
            WiringError::InputConflict { key, first, second } => tree(
                f,
                format!("execution input `{}` has two sources", show(key)),
                vec![
                    first.line(show_module, show_type),
                    second.line(show_module, show_type),
                    "help: an input is seeded by the one transport that declares it, and no module binds it; remove the other source"
                        .to_owned(),
                ],
            ),
            WiringError::OverrideUnmatched { key, keyed, at } => {
                let key = show(key);
                let help = match keyed {
                    Some(module) => format!(
                        "help: {} binds it unqualified, as a keyed module's bindings are; reach it with `.in_module_keyed::<M, Q>()` and no `.qualified`",
                        show_module(module)
                    ),
                    None => format!("help: remove the override, or bind `{key}` in the module the test expects"),
                };
                tree(f, format!("override of `{key}` matches no binding"), vec![format!("declared at {}", place(at)), help])
            }
            WiringError::OverrideAmbiguous { key, matches, at } => {
                let mut items: Vec<String> = matches.iter().map(|m| format!("bound in {}", show_module(m))).collect();
                items.push(format!("declared at {}", place(at)));
                items.push("help: scope it with `.in_module::<M>()`, or replace every match with `.everywhere()`".to_owned());
                tree(f, format!("override of `{}` matches several bindings", show(key)), items)
            }
            WiringError::OverrideModuleAmbiguous { module, candidates, at } => {
                let module = short_type_name(module);
                let mut items: Vec<String> = candidates.iter().map(|c| format!("instance {}", show_module(c))).collect();
                items.push(format!("declared at {}", place(at)));
                items.push(format!("help: name one with `.in_module_keyed::<{module}, Q>()` or `.in_module_of(&config)`"));
                tree(f, format!("`.in_module::<{module}>()` matches several instances of {module}"), items)
            }
            WiringError::OverrideKind { key, expected, found, at } => tree(
                f,
                format!(
                    "override of `{}` would change its kind: the binding is {}, the override {}",
                    show(key),
                    kind_text(*expected),
                    kind_text(*found)
                ),
                vec![format!("declared at {}", place(at)), "help: `override_many` replaces a whole collection".to_owned()],
            ),
            WiringError::TimerOverride { at } => tree(
                f,
                "`override_value::<dyn Timer>` overrides app configuration, not a binding".to_owned(),
                vec![format!("declared at {}", place(at)), "help: set it with `TestApp::timer(..)`".to_owned()],
            ),
            WiringError::RuntimeOverride { at } => tree(
                f,
                "`override_value::<dyn Runtime>` overrides app configuration, not a binding".to_owned(),
                vec![format!("declared at {}", place(at)), "help: set it with `TestApp::runtime(..)`".to_owned()],
            ),
            WiringError::ReplacementMissingExports { original, replacement, missing } => {
                let original = show_module(original);
                let replacement = show_module(replacement);
                let mut items: Vec<String> = missing.iter().map(|k| format!("missing `{}`", show(k))).collect();
                items.push(format!("help: export the missing keys from {replacement}"));
                tree(f, format!("{replacement} replaces {original} without exporting every key {original} exports"), items)
            }
            WiringError::ReplacementUnmatched { original, at } => {
                let original = show_module(original);
                tree(
                    f,
                    format!("`replace_module` replaces {original}, which no module imports"),
                    vec![
                        format!("declared at {}", place(at)),
                        format!("help: remove the replacement, or import {original} where the test expects it"),
                    ],
                )
            }
            WiringError::DuplicateReplacement { original, first, second } => tree(
                f,
                format!("two `replace_module` calls replace {}", show_module(original)),
                vec![
                    format!("first `replace_module` at {}", place(first)),
                    format!("second `replace_module` at {}", place(second)),
                    "help: keep one; wiring applied only the first".to_owned(),
                ],
            ),
            WiringError::UnreadPrefix { controller, module, prefix, transports, at } => {
                let readers = if transports.is_empty() {
                    "it mounts no handler".to_owned()
                } else {
                    let names: Vec<String> = transports.iter().map(|transport| show_type(*transport)).collect();
                    format!("its handlers belong to {}, which join no prefix to their routes", names.join(", "))
                };
                tree(
                    f,
                    format!("the prefix `{prefix}` on `{}` in {} is read by none of its handlers", show(controller), show_module(module)),
                    vec![
                        readers,
                        format!("set by `.at(..)` at {}", place(at)),
                        "help: remove the `.at(..)`; a prefix reaches HTTP routes and WebSocket gateway paths".to_owned(),
                    ],
                )
            }
            WiringError::Missing { key, consumer, module, near } => {
                let builder = builder_help(key.key());
                let missing = key.key();
                let key = show(key);
                let module = show_module(module);
                let help = match (builder, near) {
                    (Some(help), _) => help.to_owned(),
                    (None, Some((bound, exporter))) if two_versions(bound.key(), missing) => format!(
                        "help: {} exports `{}`, the same type from two versions of its crate; `cargo tree -d` lists them",
                        show_module(exporter),
                        show(bound)
                    ),
                    (None, Some((bound, exporter))) => {
                        format!("help: {} exports `{}`; the injection point reads `{key}`", show_module(exporter), show(bound))
                    }
                    (None, None) => format!("help: import a module that exports `{key}`, or provide it in {module}"),
                };
                tree(f, format!("missing dependency `{key}`"), vec![format!("needed by {consumer} in {module}"), help])
            }
            WiringError::NotImported { key, consumer, module, import } => {
                let module = show_module(module);
                tree(
                    f,
                    format!("{consumer} needs `{import}` imported"),
                    vec![
                        format!("it reads `{}`, which `{import}` binds, and {module} sees no binding of it", show(key)),
                        format!("help: add `{import}` to the `imports` of a module of the application"),
                    ],
                )
            }
            WiringError::Ambiguous { key, consumer, module, sources } => {
                let shown: Vec<(String, &Location<'static>)> = sources.iter().map(|(m, at)| (show_module(m), *at)).collect();
                let width = shown.iter().map(|(m, _)| m.chars().count()).max().unwrap_or(0);
                let mut items = vec![format!("needed by {consumer}")];
                items.extend(shown.iter().map(|(m, at)| format!("exported by {m:<width$}   ({})", place(at))));
                tree(f, format!("ambiguous dependency `{}` in {}", show(key), show_module(module)), items)
            }
            WiringError::Cycle { path } => {
                let mut steps: &[(KeyName, ModuleName)] = path;
                if let [first, .., last] = steps
                    && first.0 == last.0
                {
                    steps = &steps[..steps.len() - 1];
                }
                let head = format!("dependency cycle: {}", closed_loop(steps.iter().map(|(k, _)| show(k)).collect()));
                let mut items: Vec<String> = steps.iter().map(|(k, m)| format!("`{}` in {}", show(k), show_module(m))).collect();
                // A collection or a factory closure is an edge like any other read, so neither
                // breaks the cycle; a `ModuleRef` declares no key.
                items.push(
                    "help: remove one of these reads, or read one of them through `ModuleRef` when it is used rather than at construction: `get` for one binding, `execute` and `exec.resolver().many()` for a collection"
                        .to_owned(),
                );
                tree(f, head, items)
            }
            WiringError::ScopeViolation { binding, declared, by_closure, controller, module, path } => {
                // The path's steps are printed short by the graph, so its first step is matched
                // against the short name whichever form the binding prints in.
                let short = binding.to_string();
                let name = show(binding);
                let module = show_module(module);
                let head = match (declared, by_closure) {
                    (ScopeKind::Singleton, _) => {
                        format!("scope violation: singleton `{name}` in {module} depends on per-execution data")
                    }
                    (ScopeKind::Auto, false) => format!(
                        "scope violation: `{name}` in {module} is a provider, so a singleton, and depends on per-execution data"
                    ),
                    (ScopeKind::Auto, true) => format!(
                        "scope violation: `{name}` in {module} is a provider declared by closure with no scope, so a singleton, and depends on per-execution data"
                    ),
                    _ => format!("scope violation: `{name}` in {module} depends on per-execution data"),
                };
                let attribute = if *controller { "controller" } else { "injectable" };
                let help = match (declared, by_closure, controller) {
                    (_, true, _) => {
                        "help: declare the closure `with(execution) = ..`, or register it with `.execution(..)`".to_owned()
                    }
                    // `Auto` builds a controller per call when what it reads needs an execution,
                    // so dropping the explicit scope comes first and the attribute's
                    // `execution` last.
                    (ScopeKind::Singleton, false, true) => "help: remove `singleton` (an `Auto` controller is built per call when it \
                                                            needs to be), or inject a factory.\n\
                                                            `#[controller(execution)]` also builds it per call, whatever it reads"
                        .to_owned(),
                    (ScopeKind::Singleton, false, false) => format!("help: declare {name} #[{attribute}(execution)], or inject a factory"),
                    _ => format!("help: declare it #[{attribute}(execution)]"),
                };
                let item = match path.first() {
                    None => help,
                    Some(first) if first.starts_with(&short) => format!("{}\n{help}", path.join(" → ")),
                    Some(_) => format!("{name} → {}\n{help}", path.join(" → ")),
                };
                tree(f, head, vec![item])
            }
            WiringError::HooksOnPerExecution { binding, module } => {
                let binding = show(binding);
                tree(
                    f,
                    format!("lifecycle hooks on `{binding}` in {}, which the scope pass inferred per-execution", show_module(module)),
                    vec![format!(
                        "help: hooks run on singletons only; move them to a singleton, or remove what makes `{binding}` need an execution"
                    )],
                )
            }
            WiringError::ClosureNeedsExecution { closure, path, at } => {
                let mut items = Vec::new();
                if !path.is_empty() {
                    items.push(path.join(" → "));
                }
                if let Some(at) = at {
                    items.push(format!("declared at {}", place(at)));
                }
                items.push(
                    "help: hooks, readiness checks and metadata run where no execution exists; read singletons there, or take `ModuleRef` and open an execution with `execute`"
                        .to_owned(),
                );
                tree(f, format!("{closure} reads per-execution data"), items)
            }
            WiringError::ClosureScopeViolation { closure, module, transport, role, path, at } => {
                let method = role.replace(' ', "_");
                let mut items = Vec::new();
                if !path.is_empty() {
                    items.push(path.join(" → "));
                }
                items.push(format!("declared at {}", place(at)));
                items.push(format!(
                    "help: build it per call: drop the scope (`with = ..`, `{method}_with`), or declare it `with(execution) = ..` (`{method}_with_in::<PerExecution>`)"
                ));
                tree(
                    f,
                    format!(
                        "scope violation: {closure} in {} ({}), declared by closure as a singleton, depends on per-execution data",
                        show_module(module),
                        show_type(*transport)
                    ),
                    items,
                )
            }
            WiringError::InputNotSeeded { handler, module, transport, input, seeder, steps } => {
                let input = show(input);
                let transport = show_type(*transport);
                let seeder = show_type(*seeder);
                let route: Vec<String> = std::iter::once(format!("{handler} ({transport})")).chain(steps.iter().cloned()).collect();
                let route = route.join(" → ");
                tree(
                    f,
                    format!(
                        "input `{input}` is seeded by {seeder}, read on a path from the {transport} handler {handler} in {}",
                        show_module(module)
                    ),
                    vec![route, format!("help: read it as `Option<Dep<{input}>>` where the path is shared across transports")],
                )
            }
            WiringError::BoundWithoutTimer { item, at } => tree(
                f,
                format!("{item} needs a `Timer`, and the app has none"),
                vec![
                    format!("declared at {}", place(at)),
                    "help: set one with `.timer(..)`, or leave the bound at its default or write `.unbounded()`".to_owned(),
                ],
            ),
            WiringError::BackoffWithoutTimer { binding, at } => tree(
                f,
                format!("readiness `.backoff` of `{binding}` waits between attempts on a `Timer`, and the app has none"),
                vec![format!("declared at {}", place(at)), "help: set one with `.timer(..)`, or remove the `.backoff(..)`".to_owned()],
            ),
            WiringError::KnobWithoutTimer { knob } => tree(
                f,
                format!("`{knob}` is set on an app with no `Timer`"),
                vec!["help: set one with `.timer(..)`; every timing knob is timed by it".to_owned()],
            ),
            WiringError::ZeroDefault { knob, at } => tree(
                f,
                format!("`{knob}` is zero, which would end every item left at its default before it starts"),
                vec![
                    format!("set at {}", place(at)),
                    "help: write `.unbounded()` on the items for no bound, or give the knob a duration above zero".to_owned(),
                ],
            ),
            WiringError::ZeroBound { item, binding, module, at } => {
                let owner = match binding {
                    Some(binding) => format!("`{}` in {}", show(binding), show_module(module)),
                    None => format!("module {}", show_module(module)),
                };
                tree(
                    f,
                    format!("a zero bound on the {item} of {owner} would end it before it starts"),
                    vec![
                        format!("written at {}", place(at)),
                        "help: write `.unbounded()` for no bound, or give it a duration above zero".to_owned(),
                    ],
                )
            }
            WiringError::NestedKeyed { module, outer, inner } => {
                let outer = show_type(*outer);
                let inner = show_type(*inner);
                tree(
                    f,
                    format!("{} is keyed twice, by `{inner}` and then by `{outer}`", show_module(module)),
                    vec![
                        format!("its identity carries `{outer}`, and its exports leave as `T @ {inner}`"),
                        "help: key the module once, with the one qualifier its importers read".to_owned(),
                    ],
                )
            }
            WiringError::DuplicateSetting { setting, module, first, second } => tree(
                f,
                format!("the setting `{setting}` is written twice in the settings of {}", show_module(module)),
                vec![
                    format!("first written at {}", place(first)),
                    format!("written again at {}", place(second)),
                    "help: write each name once; a module appending its settings to an adapter's or an exporter's cannot reuse one of theirs"
                        .to_owned(),
                ],
            ),
            WiringError::RegisteredTwice { module, first, second } => tree(
                f,
                format!("{} is registered twice, and its fields are not its identity", show_module(module)),
                vec![
                    first.line(false, &show_module),
                    second.line(true, &show_module),
                    "help: a module whose fields are not its identity is registered once; give it an identity (`Eq + Hash + Clone` fields, or `settings()`) to share it"
                        .to_owned(),
                ],
            ),
            WiringError::DifferingSettings { module, first, second, settings } => {
                let names: Vec<String> = settings.iter().map(|setting| format!("`{}`", setting.name)).collect();
                let values = |side: usize| {
                    let written: Vec<String> = settings
                        .iter()
                        .map(|setting| match &setting.shown[side] {
                            Some(text) => format!("`{}` = {text}", setting.name),
                            None => format!("`{}` unset", setting.name),
                        })
                        .collect();
                    written.join(", ")
                };
                tree(
                    f,
                    format!("two registrations of {} differ in {}", show_module(module), names.join(", ")),
                    vec![
                        format!("{} with {}", first.line(false, &show_module), values(0)),
                        format!("{} with {}", second.line(true, &show_module), values(1)),
                        "help: an equal identity is one module, registered once; write the same settings at both, or key one with `.keyed::<Q>()` to make it a second instance"
                            .to_owned(),
                    ],
                )
            }
            WiringError::ControllerRead { controller, consumer, module, controller_module } => tree(
                f,
                format!("the controller `{}` in {} is read by {consumer} in {}", show(controller), show_module(controller_module), show_module(module)),
                vec![
                    "a controller is the edge of the application, reached by its transport alone".to_owned(),
                    "help: move the shared logic into a provider both can read".to_owned(),
                ],
            ),
        }
    }
}

/// One entry of the report: a headline, then a tree of details whose last item is usually the
/// help. `WiringErrors` indents it under its `×`.
impl fmt::Display for WiringError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let full = Collisions { types: TypeName::colliding(self.type_names()), modules: colliding_names(self.module_names()) };
        self.render(f, &full)
    }
}

/// One source of an execution input's key, as [`WiringError::InputConflict`] names it. `at` is the
/// call that declared or bound it.
///
/// `Display` writes the line the report prints, as in ``declared by transport `Http` at
/// src/transport.rs:40``; `{:#}` writes a module name with its full path. A transport prints
/// short unless another, different one on the same line prints alike.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub enum InputOrigin {
    /// The transport's `Transport::inputs`. `name` is the transport's marker type; a report
    /// prints `ulo_http::Http` as `Http`.
    #[non_exhaustive]
    Transport { name: TypeName, at: &'static Location<'static> },
    /// A module's `input::<T>().seeded_by::<Tr>()`. `seeders` holds each `Tr`.
    #[non_exhaustive]
    Module { module: ModuleName, seeders: Vec<TypeName>, at: &'static Location<'static> },
    /// A single binding under the input's key.
    #[non_exhaustive]
    Binding { module: ModuleName, at: &'static Location<'static> },
}

impl InputOrigin {
    fn module(&self) -> Option<&ModuleName> {
        match self {
            InputOrigin::Transport { .. } => None,
            InputOrigin::Module { module, .. } | InputOrigin::Binding { module, .. } => Some(module),
        }
    }

    /// The transports this source names.
    fn type_names(&self) -> Vec<TypeName> {
        match self {
            InputOrigin::Transport { name, .. } => vec![*name],
            InputOrigin::Module { seeders, .. } => seeders.clone(),
            InputOrigin::Binding { .. } => Vec::new(),
        }
    }

    /// The report's line for this source, `module` writing each module name and `ty` each
    /// transport.
    fn line(&self, module: impl Fn(&ModuleName) -> String, ty: impl Fn(TypeName) -> String) -> String {
        match self {
            InputOrigin::Transport { name, at } => format!("declared by transport `{}` at {}", ty(*name), place(at)),
            InputOrigin::Module { module: declared_in, seeders, at } => {
                let noun = if seeders.len() == 1 { "seeder" } else { "seeders" };
                let names: Vec<String> = seeders.iter().map(|&seeder| format!("`{}`", ty(seeder))).collect();
                format!("declared in {} with {noun} {} at {}", module(declared_in), names.join(", "), place(at))
            }
            InputOrigin::Binding { module: bound_in, at } => format!("bound in {} at {}", module(bound_in), place(at)),
        }
    }
}

impl fmt::Display for InputOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let full = f.alternate();
        let types = TypeName::colliding(self.type_names());
        f.write_str(&self.line(|name| if full { format!("{name:#}") } else { name.to_string() }, |name| name.written(&types)))
    }
}

/// Where a module was registered, as [`WiringError::DifferingSettings`] and
/// [`WiringError::RegisteredTwice`] name each side.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub enum ModuleSite {
    /// The root module the app was built from.
    Root,
    /// `ModuleDef::import` in `importer`, the call at `at`.
    #[non_exhaustive]
    Import { importer: ModuleName, at: &'static Location<'static> },
    /// `AppHandle::load`, the call at `at`.
    #[non_exhaustive]
    Load { at: &'static Location<'static> },
}

impl ModuleSite {
    fn importer(&self) -> Option<&ModuleName> {
        match self {
            ModuleSite::Import { importer, .. } => Some(importer),
            ModuleSite::Root | ModuleSite::Load { .. } => None,
        }
    }

    /// The report's line for this site; `again` for the later of two registrations.
    fn line(&self, again: bool, module: &impl Fn(&ModuleName) -> String) -> String {
        match (self, again) {
            (ModuleSite::Root, _) => "registered as the root module".to_owned(),
            (ModuleSite::Import { importer, at }, false) => format!("imported by {} at {}", module(importer), place(at)),
            (ModuleSite::Import { importer, at }, true) => format!("imported again by {} at {}", module(importer), place(at)),
            (ModuleSite::Load { at }, false) => format!("loaded by `AppHandle::load` at {}", place(at)),
            (ModuleSite::Load { at }, true) => format!("loaded again by `AppHandle::load` at {}", place(at)),
        }
    }
}

/// One setting two registrations of a module disagree on: its name and each side's value as
/// [`ModuleSettings`](crate::ModuleSettings) wrote it, `None` where that side has no such setting.
///
/// `first` and `second` hold the values unredacted. Its `Debug`, the `WiringError` entry's
/// `Display` and `Debug`, and the report's, print them after the graph's redaction function, so a
/// secret the graph registered is replaced there as in every other error.
#[non_exhaustive]
#[derive(Clone, PartialEq, Eq)]
pub struct DifferingSetting {
    pub name: &'static str,
    pub first: Option<String>,
    pub second: Option<String>,
    shown: [Option<String>; 2],
}

impl DifferingSetting {
    pub(crate) fn new(name: &'static str, first: Option<String>, second: Option<String>, secrets: &SecretRegistry) -> Self {
        let shown = [first.as_deref().map(|text| scrub(secrets, text)), second.as_deref().map(|text| scrub(secrets, text))];
        DifferingSetting { name, first, second, shown }
    }
}

impl fmt::Debug for DifferingSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DifferingSetting").field("name", &self.name).field("first", &self.shown[0]).field("second", &self.shown[1]).finish()
    }
}

/// What one report prints with full paths: the types and the modules whose short form a different
/// type, or a different module, in the same report shares.
struct Collisions {
    types: HashSet<TypeName>,
    modules: HashSet<ModuleName>,
}

/// An entry rendered against the whole report's collisions.
struct Rendered<'a> {
    error: &'a WiringError,
    full: &'a Collisions,
}

impl fmt::Display for Rendered<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.render(f, self.full)
    }
}

/// The help for a missing key that the app's builder sets rather than a module: the core's own
/// module binds `dyn Runtime` from `.runtime(..)`, and `dyn Timer` from either call.
fn builder_help(key: Key) -> Option<&'static str> {
    if key == Key::of::<dyn Runtime, ()>() {
        Some("help: set one on the app with `.runtime(..)`, which supplies its clock when none was given")
    } else if key == Key::of::<dyn Timer, ()>() {
        Some("help: set one on the app with `.timer(..)`, or with `.runtime(..)`, which sets both")
    } else {
        None
    }
}

/// Writes `head`, then each item on its own line under `├─`, the last under `└─`. A line break
/// inside an item continues it under the same branch.
fn tree(f: &mut fmt::Formatter<'_>, head: String, items: Vec<String>) -> fmt::Result {
    f.write_str(&head)?;
    let last = items.len().saturating_sub(1);
    for (i, item) in items.iter().enumerate() {
        let (branch, continued) = if i == last { ("└─", "   ") } else { ("├─", "│  ") };
        let mut lines = item.lines();
        if let Some(first) = lines.next() {
            write!(f, "\n{branch} {first}")?;
        }
        for line in lines {
            write!(f, "\n{continued}{line}")?;
        }
    }
    Ok(())
}

/// `A → B → C → A`: the steps with the first repeated at the end unless it already is.
fn closed_loop(mut steps: Vec<String>) -> String {
    let closed = steps.len() > 1 && steps.first() == steps.last();
    if !closed
        && let Some(first) = steps.first().cloned()
    {
        steps.push(first);
    }
    steps.join(" → ")
}

fn place(at: &Location<'_>) -> String {
    format!("{}:{}", at.file(), at.line())
}

fn kind_text(kind: BindingKind) -> &'static str {
    match kind {
        BindingKind::Single => "a single binding",
        BindingKind::Collection => "a collection",
    }
}
