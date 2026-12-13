//! Modules: Rust types with an identity that declare imports, bindings, controllers and exports.
//!
//! [`Module`] is the trait; `def` holds [`ModuleDef`], what `register` writes into, and the
//! `ModuleNode` it fills. [`ModuleIdentity`] decides when two imports are one module,
//! [`ModuleSettings`] what a second import of one must repeat, and [`ModuleName`] how reports
//! print a module. `dynamic`, `keyed`, `meta` and `handle` hold [`DynamicModule`](crate::DynamicModule),
//! [`Keyed`], [`Meta`](crate::Meta) and [`ModuleRef`](crate::ModuleRef). The registration walk
//! and everything after it live in `graph`.

pub(crate) mod def;
pub(crate) mod dynamic;
pub(crate) mod handle;
pub(crate) mod keyed;
pub(crate) mod meta;

use std::any::{Any, TypeId, type_name};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::panic::Location;
use std::sync::Arc;

use crate::binding::Qualifier;
use crate::module::def::ModuleDef;
use crate::module::keyed::Keyed;
use crate::type_name::short_type_name;

/// A unit of an application's wiring: an identity and a synchronous, I/O-free registration of
/// imports, bindings, contributions, controllers, exports and hooks.
///
/// `#[module(..)]` writes this impl for the common case. A module that needs what the attribute
/// does not write, a readiness check, a closure hook, a qualified closure binding, the `enhancer`
/// mark or module metadata, implements it by hand and calls those on the [`ModuleDef`]. Either
/// kind imports and is imported by the other.
///
/// [`App::builder`](crate::App::builder) takes the root module; `wire()` calls `register` once per
/// identity, the root first and each import after the importer's `register` returns, then
/// validates the whole graph. A binding stays inside its module unless exported, and a module sees
/// its own bindings, its direct imports' exports and the exports of every
/// [`global`](ModuleDef::global) module.
///
/// `register` returns `()` and never returns early. A value that may fail to build goes through
/// [`ModuleDef::try_value`], which records the `Err` for `wire()` to report beside every other
/// wiring error. Nothing is built during `register`: factories and constructors run at `connect`
/// or inside an execution.
///
/// ```
/// use ulo::{App, Dep, Module, ModuleDef, ModuleIdentity, injectable};
///
/// struct Clock;
///
/// #[injectable]
/// struct Greeter {
///     clock: Dep<Clock>,
/// }
///
/// struct ClockModule;
///
/// impl Module for ClockModule {
///     fn identity(&self) -> ModuleIdentity {
///         ModuleIdentity::of_type::<Self>()
///     }
///
///     fn register(&self, m: &mut ModuleDef<'_>) {
///         m.value(Clock);
///         m.export::<Clock>();
///     }
/// }
///
/// struct AppModule;
///
/// impl Module for AppModule {
///     fn identity(&self) -> ModuleIdentity {
///         ModuleIdentity::of_type::<Self>()
///     }
///
///     fn register(&self, m: &mut ModuleDef<'_>) {
///         m.import(ClockModule);
///         m.provide::<Greeter>();
///     }
/// }
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let app = App::builder(AppModule).wire()?.connect().await?;
/// let _greeter = app.get::<Greeter>().await?;
/// # Ok(())
/// # }
/// ```
pub trait Module: Send + Sync + 'static {
    /// Who this module is. Two imports whose identities are equal are one module, registered
    /// once; reports name the module by it. A unit module answers
    /// [`ModuleIdentity::of_type`], a configured one [`ModuleIdentity::of_value`].
    fn identity(&self) -> ModuleIdentity;

    /// Declares everything the module holds into `m`. Synchronous and free of I/O; called once
    /// per identity, while the app wires.
    fn register(&self, m: &mut ModuleDef<'_>);

    /// What this module is configured with outside its identity. A second import of an equal
    /// identity registers nothing, so it must carry the same settings: `wire()` refuses one that
    /// differs as [`WiringError::DifferingSettings`](crate::WiringError::DifferingSettings),
    /// naming both import sites and each setting that differs. A module whose identity holds all
    /// of its configuration has none, the default.
    fn settings(&self) -> ModuleSettings {
        ModuleSettings::new()
    }

    /// This module as the keyed instance `Q`: inside it injection points stay unqualified, and at
    /// its export boundary every unqualified export, re-exports included, is requalified as
    /// `T @ Q`. `DbModule::for_root(url).keyed::<Primary>()` beside
    /// `DbModule::for_root(url).keyed::<Replica>()` imports two pools, read as `Dep<Pool, Primary>`
    /// and `Dep<Pool, Replica>`. See [`Keyed`].
    fn keyed<Q: 'static>(self) -> Keyed<Q, Self>
    where
        Self: Sized,
    {
        Keyed::new(self)
    }
}

/// Who a module is: its type, plus its configuration value if it has one, plus a qualifier if
/// it is keyed. Two configurations of one type are two modules; the same configuration imported
/// twice is one, its [`settings`](Module::settings) equal in both imports.
///
/// Equality and hashing ignore the [`label`](Self::label). The configuration is compared by
/// value and never printed, since it may hold credentials: reports print the type name or the
/// label, followed by `#2`, `#3` for further configurations of one type.
///
/// ```
/// use ulo::ModuleIdentity;
///
/// #[derive(Clone, PartialEq, Eq, Hash)]
/// struct DbModule {
///     url: String,
/// }
///
/// let primary = DbModule { url: "postgres://primary".into() };
/// let replica = DbModule { url: "postgres://replica".into() };
/// assert!(ModuleIdentity::of_value(&primary) == ModuleIdentity::of_value(&primary.clone()));
/// assert!(ModuleIdentity::of_value(&primary) != ModuleIdentity::of_value(&replica));
/// ```
#[derive(Clone)]
pub struct ModuleIdentity {
    ty: TypeId,
    ty_name: &'static str,
    config: Option<ConfigKey>,
    qualifier: Option<Qualifier>,
    label: Option<&'static str>,
}

impl ModuleIdentity {
    /// The identity of a module with no configuration: its type `M` alone, so every import of
    /// `M` is one module.
    pub fn of_type<M: 'static>() -> Self {
        ModuleIdentity { ty: TypeId::of::<M>(), ty_name: type_name::<M>(), config: None, qualifier: None, label: None }
    }

    /// The identity of a configured module: its type `M` and the value `m`, compared with `Eq`
    /// and hashed with `Hash`. A clone of `m` is kept for the comparison.
    pub fn of_value<M: Eq + Hash + Clone + Send + Sync + 'static>(m: &M) -> Self {
        ModuleIdentity::of_owner::<M, M>(m)
    }

    /// Sets the name reports print in place of the type name, `redis` for a module type
    /// `RedisModule`. The alternate form `{:#}` of [`ModuleName`] prints the label followed by
    /// the full type path. Equality ignores it.
    pub fn label(self, name: &'static str) -> Self {
        ModuleIdentity { label: Some(name), ..self }
    }

    /// The identity of a module of type `O` configured by the value `config`, found by
    /// `app.module::<O>()` and `app.module_keyed::<O, Q>()` and printed as `O`. A generic module
    /// whose configuration is its own type's field, as a [`DynamicModule`](crate::DynamicModule)
    /// is, names itself `O` and keeps `config` for equality. Two configurations of different
    /// types under one `O` are two modules.
    pub fn of_owner<O: 'static, C: Eq + Hash + Clone + Send + Sync + 'static>(config: &C) -> Self {
        // `DefaultHasher::new` is unkeyed: equal configurations hash alike in every map holding
        // the identity. The configuration's type is hashed too, which keeps two configurations
        // of different types apart before the value comparison runs.
        let mut hasher = DefaultHasher::new();
        TypeId::of::<C>().hash(&mut hasher);
        config.hash(&mut hasher);
        ModuleIdentity {
            ty: TypeId::of::<O>(),
            ty_name: type_name::<O>(),
            config: Some(ConfigKey { hash: hasher.finish(), value: Arc::new(config.clone()) }),
            qualifier: None,
            label: None,
        }
    }

    pub(crate) fn keyed_by(self, qualifier: Qualifier) -> Self {
        ModuleIdentity { qualifier: Some(qualifier), ..self }
    }

    pub(crate) fn type_id(&self) -> TypeId {
        self.ty
    }

    pub(crate) fn type_name(&self) -> &'static str {
        self.ty_name
    }

    pub(crate) fn qualifier(&self) -> Option<Qualifier> {
        self.qualifier
    }
}

impl PartialEq for ModuleIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.ty == other.ty && self.qualifier == other.qualifier && self.config == other.config
    }
}

impl Eq for ModuleIdentity {}

impl Hash for ModuleIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.ty.hash(state);
        self.qualifier.hash(state);
        self.config.as_ref().map(|c| c.hash).hash(state);
    }
}

/// The settings a module answers from [`Module::settings`]: each a name and its value as `Debug`
/// writes it, in the order written. Two imports compare by that text, so a value whose `Debug`
/// text differs between equal values, a `HashMap` iterating in another order or a pointer, makes
/// two equal registrations differ.
///
/// A module puts here what it is configured with but its identity leaves out, such as a timeout
/// or a pool size beside a URL that is the identity. A second import of an equal identity is the
/// same module and registers nothing, so `wire()` refuses one whose settings differ.
///
/// A wiring report prints the values after the graph's redaction function, which replaces a
/// secret the graph registered and the userinfo of a URL; anything else is printed as written,
/// and `WiringError::DifferingSettings` holds every value unredacted. A credential belongs in the
/// identity, whose configuration is never printed. A URL the workspace's integration crates
/// report as a setting is its scheme, host, port and path, never its userinfo, query or fragment,
/// and a URL that does not read as a scheme and an authority is its scheme and `[unreadable]`.
/// A credential written as RFC 3986 requires, its `/`, `?` and `#` percent-encoded, therefore
/// never reaches the values, a secret only a refused registration declares, which the graph never
/// registers, included. An unencoded `?` or `#` inside the userinfo leaves an `@` after the text
/// the URL would keep, and such a URL is its scheme and `[unreadable]`.
///
/// ```
/// # use std::time::Duration;
/// # use ulo::ModuleSettings;
/// let settings = ModuleSettings::new().with("connect_within", Duration::from_secs(5)).with("lazy", false);
/// assert_ne!(settings, ModuleSettings::new().with("connect_within", Duration::from_secs(10)).with("lazy", false));
/// ```
#[derive(Clone, Default)]
pub struct ModuleSettings {
    entries: Vec<Setting>,
    repeats: Vec<Repeat>,
    /// Set by `#[module(identity = type)]` on a struct with fields: the module is registered once.
    unshared: bool,
}

#[derive(Clone)]
struct Setting {
    name: &'static str,
    value: String,
    at: &'static Location<'static>,
}

/// A name written to one `ModuleSettings` a second time: `first` is the call that recorded it,
/// `second` the repeat.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Repeat {
    pub(crate) name: &'static str,
    pub(crate) first: &'static Location<'static>,
    pub(crate) second: &'static Location<'static>,
}

impl ModuleSettings {
    /// No settings.
    pub fn new() -> Self {
        ModuleSettings::default()
    }

    /// Records the setting `name` with `value` written by `Debug`.
    ///
    /// A module's settings name each setting once. A name already recorded keeps its first value,
    /// and `wire()` refuses the module as `WiringError::DuplicateSetting`, naming the name and
    /// the two `with` calls that wrote it, so a module appending its own settings to an adapter's
    /// or an exporter's is refused where the two collide.
    #[track_caller]
    pub fn with(mut self, name: &'static str, value: impl fmt::Debug) -> Self {
        let at = Location::caller();
        match self.entries.iter().find(|written| written.name == name) {
            Some(first) => self.repeats.push(Repeat { name, first: first.at, second: at }),
            None => self.entries.push(Setting { name, value: format!("{value:?}"), at }),
        }
        self
    }

    /// Marks the module as one whose fields are not its identity, so a second registration of its
    /// type is refused as `WiringError::RegisteredTwice`. Reached through
    /// `__private::unshared_settings`, which the code `#[module(identity = type)]` writes calls.
    pub(crate) fn mark_unshared(mut self) -> Self {
        self.unshared = true;
        self
    }

    pub(crate) fn unshared(&self) -> bool {
        self.unshared
    }

    /// Each name written a second time, in the order the repeats were written.
    pub(crate) fn repeats(&self) -> &[Repeat] {
        &self.repeats
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.entries.iter().find(|written| written.name == name).map(|written| written.value.as_str())
    }

    /// Each setting whose value differs between `self` and `other`, or that one of them lacks, as
    /// `(name, self's value, other's value)`; a missing value is `None`. In `self`'s order, then
    /// the names only `other` has.
    pub(crate) fn differences(&self, other: &ModuleSettings) -> Vec<(&'static str, Option<String>, Option<String>)> {
        let mut names: Vec<&'static str> = self.entries.iter().map(|written| written.name).collect();
        names.extend(other.entries.iter().map(|written| written.name).filter(|name| self.value(name).is_none()));
        names
            .into_iter()
            .filter_map(|name| {
                let (first, second) = (self.value(name), other.value(name));
                (first != second).then(|| (name, first.map(str::to_owned), second.map(str::to_owned)))
            })
            .collect()
    }
}

/// Compares the names and values in order, not where they were written.
impl PartialEq for ModuleSettings {
    fn eq(&self, other: &Self) -> bool {
        self.entries.len() == other.entries.len()
            && self.entries.iter().zip(&other.entries).all(|(a, b)| a.name == b.name && a.value == b.value)
    }
}

impl Eq for ModuleSettings {}

/// Each name and its value, unredacted.
impl fmt::Debug for ModuleSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.entries.iter().map(|written| (written.name, &written.value))).finish()
    }
}

/// A configuration value erased for identity: its precomputed hash and a comparison by value.
#[derive(Clone)]
pub(crate) struct ConfigKey {
    pub(crate) hash: u64,
    pub(crate) value: Arc<dyn DynKey>,
}

impl PartialEq for ConfigKey {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.value.eq_dyn(&*other.value)
    }
}

pub(crate) trait DynKey: Any + Send + Sync {
    fn eq_dyn(&self, other: &dyn DynKey) -> bool;
    fn as_any(&self) -> &dyn Any;
}

impl<C: Eq + Send + Sync + 'static> DynKey for C {
    fn eq_dyn(&self, other: &dyn DynKey) -> bool {
        other.as_any().downcast_ref::<C>() == Some(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A module as reports name it: the type name or its label, the qualifier, and a position for
/// a second configuration of one type, as in `DbModule @ Replica` or `DbModule #2`. Carried by
/// [`WiringError`](crate::WiringError), [`LookupError`](crate::LookupError) and
/// [`HandlerInfo`](crate::HandlerInfo), and answered by [`ModuleRef::name`](crate::ModuleRef::name).
///
/// Type names are cut to their last path segment, and `{:#}` writes them with their full paths:
/// `my_app::db::DbModule @ my_app::Replica #2`. A label is not a path and prints in both forms;
/// the alternate form follows it with the module type's full path, `redis (my_app::Redis)`, so two
/// module types sharing a label print apart too. `Debug` passes the flag along, so `{:#?}` writes
/// full paths as well.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ModuleName {
    text: Arc<str>,
    full: Arc<str>,
}

impl ModuleName {
    /// Names `identity`. `instance` is its zero-based position, in collection order, among the
    /// registered modules of its type and qualifier; from the second on it is printed as `#n`,
    /// labelled or not, since several configurations commonly share one label.
    pub(crate) fn of(identity: &ModuleIdentity, instance: usize) -> Self {
        ModuleName {
            text: Arc::from(ModuleName::render(identity, instance, false)),
            full: Arc::from(ModuleName::render(identity, instance, true)),
        }
    }

    fn render(identity: &ModuleIdentity, instance: usize, full: bool) -> String {
        let path = |name: &'static str| if full { name.to_owned() } else { short_type_name(name) };
        let mut text = match identity.label {
            Some(label) if full => format!("{label} ({})", identity.ty_name),
            Some(label) => label.to_owned(),
            None => path(identity.ty_name),
        };
        if let Some(qualifier) = identity.qualifier {
            text.push_str(" @ ");
            text.push_str(&path(qualifier.name));
        }
        if instance > 0 {
            text.push_str(&format!(" #{}", instance + 1));
        }
        text
    }

    /// The short form, as `{}` writes it: `DbModule @ Replica #2`.
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for ModuleName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(if f.alternate() { &self.full } else { &self.text })
    }
}

impl fmt::Debug for ModuleName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The names among `names` whose short form a different module's name shares, as
/// `billing::Module` beside `users::Module`: a report prints these with `{:#}`.
pub(crate) fn colliding_names<'a>(names: impl IntoIterator<Item = &'a ModuleName>) -> HashSet<ModuleName> {
    let mut by_text: HashMap<&'a str, Vec<&'a ModuleName>> = HashMap::new();
    for name in names {
        let group = by_text.entry(name.as_str()).or_default();
        if !group.contains(&name) {
            group.push(name);
        }
    }
    by_text.into_values().filter(|group| group.len() > 1).flatten().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::ModuleSettings;

    /// A repeat keeps the first value and records both calls. Planted break: `with` recording
    /// the name again.
    #[test]
    fn a_setting_name_written_twice_is_recorded_as_a_repeat() {
        let first_line = line!() + 2;
        let settings = ModuleSettings::new()
            .with("lazy", false)
            .with("retries", 2)
            .with("lazy", true);
        assert_eq!(settings, ModuleSettings::new().with("lazy", false).with("retries", 2));
        let [repeat] = settings.repeats() else { panic!("expected one repeat: {}", settings.repeats().len()) };
        assert_eq!(repeat.name, "lazy");
        assert_eq!((repeat.first.file(), repeat.first.line()), (file!(), first_line));
        assert_eq!((repeat.second.file(), repeat.second.line()), (file!(), first_line + 2));
    }
}
