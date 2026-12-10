//! Sessions: per-connection state, created before the connect guards run and kept until the last
//! execution holding it ends, `on_disconnect`'s included.

use std::any::Any;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use ulo::scope::{AllowedIn, Auto, PerExecution, Transient};
use ulo::{BoxFuture, Dependencies, Factory, FromContainer, Key, LookupError, Requirement, Resolver};

use crate::connection::ConnId;

/// The connection's session, untyped, as an execution input seeded into the connect phase, every
/// message and `on_disconnect`. Code holding a [`Connection`](crate::Connection) reads it through
/// [`Connection::session`](crate::Connection::session); a handler takes [`Session<T>`].
#[derive(Clone)]
pub struct SessionHandle {
    pub(crate) conn: ConnId,
    pub(crate) value: Option<Arc<dyn Any + Send + Sync>>,
}

impl SessionHandle {
    /// The connection the session belongs to.
    pub fn conn_id(&self) -> ConnId {
        self.conn
    }

    /// The session as `T`, `None` when the gateway's session is another type or it has none.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<Session<T>> {
        let value = Arc::clone(self.value.as_ref()?).downcast::<T>().ok()?;
        Some(Session { conn: self.conn, value })
    }
}

impl fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandle").field("conn", &self.conn).finish_non_exhaustive()
    }
}

/// The connection's session, typed: `session: Session<ChatSession>` in a handler, or a field of
/// an execution-scoped service. It derefs to `T`; state that changes sits behind `T`'s own
/// interior mutability, since every execution of the connection shares one `T`.
///
/// The gateway declares the session with `session = T` or `session_with = ..` on its attribute
/// (see [`SessionFactory`]). It is built before the connect guards run, so they and
/// [`OnConnect`](crate::OnConnect) read it too, and it lives until the last execution holding it
/// ends, `on_disconnect`'s included. It reads the [`SessionHandle`] input, so it resolves wherever
/// the connection's inputs are seeded and is refused by `wire()` anywhere else.
///
/// # Errors
///
/// Resolving it on a gateway with no session, or a session of another type, fails as
/// `LookupError::NotFound` for an input, naming `Session<T>`.
///
/// ```
/// use std::sync::atomic::{AtomicU32, Ordering};
/// use ulo::{controller, handlers};
/// use ulo_ws::Session;
///
/// #[derive(Default)]
/// struct Seen {
///     messages: AtomicU32,
/// }
///
/// #[controller]
/// struct Counter;
///
/// #[handlers]
/// #[ulo_ws::gateway(path = "/count", session = Seen)]
/// impl Counter {
///     /// Answers how many messages this connection has sent, this one included.
///     #[ulo_ws::message("tick")]
///     fn tick(&self, seen: Session<Seen>) -> u32 {
///         seen.messages.fetch_add(1, Ordering::Relaxed) + 1
///     }
/// }
/// ```
pub struct Session<T> {
    pub(crate) conn: ConnId,
    pub(crate) value: Arc<T>,
}

impl<T> Session<T> {
    /// The connection the session belongs to, for [`Broadcast::except`](crate::Broadcast::except).
    pub fn conn_id(&self) -> ConnId {
        self.conn
    }
}

impl<T> Clone for Session<T> {
    fn clone(&self) -> Self {
        Session { conn: self.conn, value: Arc::clone(&self.value) }
    }
}

impl<T> Deref for Session<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: Send + Sync + 'static> FromContainer for Session<T> {
    fn describe(req: &mut Requirement) {
        req.dep(Key::of::<SessionHandle, ()>());
        // The fallback below reads `Session<T>` as an input, which a `Construct` must declare to
        // read; optional, because no transport seeds it and wiring must not ask for it.
        req.optional::<ulo::Dep<Session<T>>>();
    }

    // A gateway with no session, or a session of another type, answers the lookup of
    // `Session<T>` as an input never seeded: `NotFound` with `LookupKind::Input`, naming
    // `Session<T>`.
    async fn from_container(r: &Resolver<'_>) -> Result<Self, LookupError> {
        let handle = r.dep::<SessionHandle>().await?;
        match handle.get::<T>() {
            Some(session) => Ok(session),
            None => r.input::<Session<T>>().map(|seeded| (*seeded).clone()),
        }
    }
}

impl<T> AllowedIn<PerExecution> for Session<T> {}
impl<T> AllowedIn<Transient> for Session<T> {}
impl<T> AllowedIn<Auto> for Session<T> {}

/// How a gateway builds a connection's session, before the connect guards run:
/// [`GatewayConfig::session`](crate::GatewayConfig::session) answers it.
///
/// The gateway attribute writes it from `session = T` ([`default_of`](Self::default_of)) or
/// `session_with = |..| ..` ([`with`](Self::with)), and [`none`](Self::none) when neither is
/// written. A factory that fails refuses the connection as `Internal`, logged at `error`.
pub struct SessionFactory {
    pub(crate) kind: FactoryKind,
}

pub(crate) enum FactoryKind {
    None,
    Build(Box<dyn Fn() -> Arc<dyn Any + Send + Sync> + Send + Sync>),
    /// A factory over container reads, run in the connection phase's execution.
    With { dependencies: Dependencies, build: BuildFn },
}

/// A session factory's call, erased.
pub(crate) type BuildFn =
    Arc<dyn for<'a> Fn(&'a Resolver<'a>) -> BoxFuture<'a, Result<Arc<dyn Any + Send + Sync>, LookupError>> + Send + Sync>;

/// Gives a closure the higher-ranked signature of `BuildFn`, which one boxed in place does not
/// get deduced.
fn erase_build<F>(f: F) -> BuildFn
where
    F: for<'a> Fn(&'a Resolver<'a>) -> BoxFuture<'a, Result<Arc<dyn Any + Send + Sync>, LookupError>> + Send + Sync + 'static,
{
    Arc::new(f)
}

impl SessionFactory {
    /// No session: `Session<T>` fails to resolve on this gateway's connections.
    pub fn none() -> Self {
        SessionFactory { kind: FactoryKind::None }
    }

    /// `T::default()`, `session = T` on the gateway attribute.
    pub fn default_of<T: Default + Send + Sync + 'static>() -> Self {
        SessionFactory { kind: FactoryKind::Build(Box::new(|| Arc::new(T::default()))) }
    }

    /// A closure over container reads, resolved in the connection phase's execution:
    /// `session_with = |head: Dep<UpgradeHead>| ChatSession::from_token(head.headers())`. Each
    /// parameter is a container read, which `wire()` checks as it checks a handler's. The
    /// connect guards have not run when it does, so an extension a guard writes is not yet there.
    pub fn with<Args, F>(factory: F) -> Self
    where
        F: Factory<Args>,
        F::Output: Send + Sync + 'static,
    {
        let mut dependencies = Dependencies::default();
        F::dependencies(&mut dependencies);
        let factory = Arc::new(factory);
        let build = erase_build(move |r| {
            let factory = Arc::clone(&factory);
            let built: BoxFuture<'_, Result<Arc<dyn Any + Send + Sync>, LookupError>> = Box::pin(async move {
                let session: Arc<dyn Any + Send + Sync> = Arc::new(<F as Factory<Args>>::call(&*factory, r).await?);
                Ok(session)
            });
            built
        });
        SessionFactory { kind: FactoryKind::With { dependencies, build } }
    }

    /// What the factory's parameters read, which the connect handler declares so `wire()` checks
    /// them as it checks a handler's.
    pub(crate) fn dependencies(&self) -> Dependencies {
        match &self.kind {
            FactoryKind::With { dependencies, .. } => dependencies.clone(),
            FactoryKind::None | FactoryKind::Build(_) => Dependencies::default(),
        }
    }

    /// The session for a new connection, read in the connection phase's execution through `r`.
    pub(crate) async fn build(&self, r: &Resolver<'_>) -> Result<Option<Arc<dyn Any + Send + Sync>>, LookupError> {
        match &self.kind {
            FactoryKind::None => Ok(None),
            FactoryKind::Build(build) => Ok(Some(build())),
            FactoryKind::With { build, .. } => build(r).await.map(Some),
        }
    }
}
