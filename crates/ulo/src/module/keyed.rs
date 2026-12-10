use std::marker::PhantomData;

use crate::binding::Qualifier;
use crate::module::def::ModuleDef;
use crate::module::{Module, ModuleIdentity, ModuleSettings};

/// `M` as the keyed instance `Q`: itself a module, built by [`Module::keyed`].
///
/// Inside `M`, injection points stay unqualified (`Dep<PgPool>`). At the export boundary,
/// unqualified exports are requalified as `T @ Q`, re-exports included, and an importer reads
/// `Dep<PgPool, Q>`. An export already qualified leaves as written. Contributions are not exports
/// and keep their key. The identity includes `Q`, so `DbModule::for_root(url)` beside
/// `DbModule::for_root(url).keyed::<Primary>()` is two modules; one pool under two keys is an
/// alias, not a second import. [`ModuleDef::qualifier`] answers `Q` inside `M`.
///
/// Refused at `wire()`: an execution input declared inside, as
/// [`WiringError::KeyedInput`](crate::WiringError::KeyedInput), and a `Keyed` around another
/// `Keyed`, as [`WiringError::NestedKeyed`](crate::WiringError::NestedKeyed).
///
/// ```
/// use ulo::{App, Dep, Module, ModuleDef, ModuleIdentity, injectable};
///
/// struct Primary;
/// struct Replica;
///
/// struct Pool(String);
///
/// #[derive(Clone, PartialEq, Eq, Hash)]
/// struct DbModule {
///     url: String,
/// }
///
/// impl Module for DbModule {
///     fn identity(&self) -> ModuleIdentity {
///         ModuleIdentity::of_value(self)
///     }
///
///     fn register(&self, m: &mut ModuleDef<'_>) {
///         m.value(Pool(self.url.clone()));
///         m.export::<Pool>();
///     }
/// }
///
/// #[injectable]
/// struct Copier {
///     from: Dep<Pool, Primary>,
///     to: Dep<Pool, Replica>,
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
///         m.import(DbModule { url: "postgres://a".into() }.keyed::<Primary>());
///         m.import(DbModule { url: "postgres://b".into() }.keyed::<Replica>());
///         m.provide::<Copier>();
///     }
/// }
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let app = App::builder(AppModule).wire()?.connect().await?;
/// let copier = app.get::<Copier>().await?;
/// assert_eq!((copier.from.0.as_str(), copier.to.0.as_str()), ("postgres://a", "postgres://b"));
/// # Ok(())
/// # }
/// ```
pub struct Keyed<Q, M> {
    inner: M,
    _q: PhantomData<fn() -> Q>,
}

impl<Q: 'static, M: Module> Keyed<Q, M> {
    pub(crate) fn new(inner: M) -> Self {
        Keyed { inner, _q: PhantomData }
    }
}

impl<Q: 'static, M: Module> Module for Keyed<Q, M> {
    fn identity(&self) -> ModuleIdentity {
        self.inner.identity().keyed_by(Qualifier::of::<Q>())
    }

    fn settings(&self) -> ModuleSettings {
        self.inner.settings()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.keyed_by(Qualifier::of::<Q>());
        self.inner.register(m);
    }
}
