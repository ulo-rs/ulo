use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::Arc;

use crate::dependency::{FromContainer, Requirement};
use crate::error::LookupError;
use crate::key::Key;
use crate::resolver::Resolver;
use crate::scope::{AllowedIn, Scope};

/// The injection point reading the single binding `T @ Q`, holding the shared `Arc` every holder
/// of the binding holds. It dereferences to `T`.
///
/// Services are never cloned; `Dep` clones the pointer, and mutation goes through interior
/// mutability, so whatever an init hook does is seen by every holder. Reading a `Dep<T>`
/// requires `T: Send + Sync`: for a trait object that means `Send + Sync` as supertraits of the
/// trait, since `dyn Repo` and `dyn Repo + Send + Sync` are distinct keys.
///
/// `Q` is the qualifier, `()` by default: `Dep<Pool, Replica>` reads the binding registered
/// `.qualified::<Replica>()` or exported by a module keyed `Replica`. The reading module must see
/// the key, or `wire()` refuses the reader as
/// [`WiringError::Missing`](crate::WiringError::Missing); `Option<Dep<T>>` reads `None` instead. It
/// also reads `None` for a bound `T` built inside the execution whose own construction failed on a
/// missing extension or input.
/// A singleton reading a per-execution `T` is refused as
/// [`WiringError::ScopeViolation`](crate::WiringError::ScopeViolation).
///
/// ```
/// use ulo::{App, Dep, injectable, module};
///
/// #[injectable]
/// struct Mailer;
///
/// #[injectable]
/// struct Signup {
///     mailer: Dep<Mailer>,
/// }
///
/// #[module(providers = [Mailer, Signup])]
/// struct AppModule;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let app = App::builder(AppModule).wire()?.connect().await?;
/// let signup = app.get::<Signup>().await?;
/// let mailer = app.get::<Mailer>().await?;
/// assert!(std::sync::Arc::ptr_eq(signup.mailer.arc(), mailer.arc()));
/// # Ok(())
/// # }
/// ```
pub struct Dep<T: ?Sized, Q = ()> {
    inner: Arc<T>,
    _q: PhantomData<fn() -> Q>,
}

impl<T: ?Sized, Q> Dep<T, Q> {
    /// Wraps an `Arc` built outside the container, for a test or a hand-written lookup.
    pub fn from_arc(inner: Arc<T>) -> Self {
        Dep { inner, _q: PhantomData }
    }

    /// The shared `Arc`, for code that stores it without the `Dep` wrapper.
    pub fn into_arc(self) -> Arc<T> {
        self.inner
    }

    /// The shared `Arc`, borrowed.
    pub fn arc(&self) -> &Arc<T> {
        &self.inner
    }
}

impl<T: ?Sized, Q> Clone for Dep<T, Q> {
    fn clone(&self) -> Self {
        Dep { inner: Arc::clone(&self.inner), _q: PhantomData }
    }
}

/// Writes the key, `Dep<PgPool @ Replica>`, never the value: a struct holding `Dep<dyn Repo>`
/// derives `Debug` without `Repo: Debug`, and a service's `Debug` prints no configuration it holds.
impl<T: ?Sized + 'static, Q: 'static> fmt::Debug for Dep<T, Q> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_key(f, "Dep", Key::of::<T, Q>())
    }
}

/// `{:#?}` writes the key's full paths, as `{:#}` does on a [`Key`].
pub(super) fn write_key(f: &mut fmt::Formatter<'_>, handle: &str, key: Key) -> fmt::Result {
    if f.alternate() { write!(f, "{handle}<{key:#}>") } else { write!(f, "{handle}<{key}>") }
}

impl<T: ?Sized, Q> Deref for Dep<T, Q> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T: ?Sized + Send + Sync + 'static, Q: 'static> FromContainer for Dep<T, Q> {
    fn describe(req: &mut Requirement) {
        req.dep(Key::of::<T, Q>());
    }

    async fn from_container(r: &Resolver<'_>) -> Result<Self, LookupError> {
        r.dep_qualified::<T, Q>().await
    }
}

/// Whether the binding behind a `Dep` needs an execution is decided at `wire()`, not here.
impl<T: ?Sized, Q, S: Scope> AllowedIn<S> for Dep<T, Q> {}
