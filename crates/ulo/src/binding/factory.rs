//! The closure traits behind every factory, readiness check, hook closure and enhancer closure:
//! parameters are injection points, read through the same `FromContainer::from_container` a field
//! is, and the output type of the returned future is what the closure produces.
//!
//! The `erase_*` functions turn a closure into the erased slot the binding record stores: a
//! constructor, a readiness check or a hook, each with the error mapping its caller reports.

use std::future::Future;
use std::sync::Arc;

use crate::binding::{CheckFn, ErasedCtor, check_fn, ctor_fn, instance_of};
use crate::construct::ConstructError;
use crate::dependency::{Dependencies, FromContainer};
use crate::error::LookupError;
use crate::hooks::{HookCx, HookFn, hook_fn};
use crate::resolver::Resolver;
use crate::signal::Signal;
use crate::timer::{BoxError, BoxFuture};

/// A closure whose parameters are injection points and which returns a future:
/// `|cfg: Dep<DbConfig>| async move { .. }`. Implemented for every `Fn` of zero to twelve
/// parameters, each a [`FromContainer`] type, returning a `Send + 'static` future; it is not
/// implemented by hand.
///
/// Every factory method on [`ModuleDef`](crate::ModuleDef) and [`Contribute`](crate::Contribute),
/// [`Handle::ready`](crate::Handle::ready), [`Handle::on_init`](crate::Handle::on_init),
/// [`Handle::on_destroy`](crate::Handle::on_destroy), [`ModuleDef::on_init`](crate::ModuleDef::on_init)
/// and [`ModuleDef::on_destroy`](crate::ModuleDef::on_destroy) take one; the `before_shutdown` and
/// `on_shutdown` hooks take a [`ShutdownFactory`]. The parameters are the closure's declared dependencies: `wire()` checks each against the module's
/// visibility, as it checks a constructor's.
///
/// Every parameter needs its type written; an unannotated closure parameter has no type for the
/// container to read. The output of the future is the binding's key for `singleton`, `execution`
/// and `transient`, and its `Ok` type for the `try_` forms. The closure is `Fn`, called once per
/// construction, so a value it captures is cloned into the future it returns:
///
/// ```
/// use ulo::{App, Dep, Module, ModuleDef, ModuleIdentity};
///
/// struct DbConfig {
///     url: String,
/// }
///
/// struct Pool {
///     url: String,
/// }
///
/// struct DbModule {
///     url: String,
/// }
///
/// impl Module for DbModule {
///     fn identity(&self) -> ModuleIdentity {
///         ModuleIdentity::of_type::<Self>()
///     }
///
///     fn register(&self, m: &mut ModuleDef<'_>) {
///         let url = self.url.clone();
///         m.singleton(move || {
///             let url = url.clone();
///             async move { DbConfig { url } }
///         });
///         m.singleton(|cfg: Dep<DbConfig>| async move { Pool { url: cfg.url.clone() } });
///     }
/// }
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let app = App::builder(DbModule { url: "postgres://db".into() }).wire()?.connect().await?;
/// assert_eq!(app.get::<Pool>().await?.url, "postgres://db");
/// # Ok(())
/// # }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a factory the container can call",
    label = "expected a closure returning a future, every parameter an injection point",
    note = "annotate each parameter with its type, as in `|cfg: Dep<DbConfig>| async move {{ .. }}`"
)]
pub trait Factory<Args>: Send + Sync + 'static {
    /// What the closure's future produces.
    type Output: Send + 'static;

    /// Declares the parameters as injection points, in order, each named by its position.
    fn dependencies(d: &mut Dependencies);

    /// Reads every parameter through `r`, then calls the closure and awaits its future. A failed
    /// read's error is returned unchanged and the closure is not called.
    ///
    /// Parameters are read one after another, in the order written, and the first failure ends
    /// the call: no read starts after one has failed, and none is left running when the call's
    /// future is dropped.
    fn call<'a>(&'a self, r: &'a Resolver<'a>) -> BoxFuture<'a, Result<Self::Output, LookupError>>;
}

/// A closure `before_shutdown` or `on_shutdown` takes on a [`Handle`](crate::Handle) or a
/// [`ModuleDef`](crate::ModuleDef): the shutdown's [`Signal`] first, then zero to twelve injection
/// points, returning a future of `()`. Implemented for every such `Fn`; it is not implemented by
/// hand.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a shutdown hook closure",
    label = "expected a closure taking the `Signal` first, then injection points, returning a future of `()`",
    note = "write `|signal: Signal, pool: Dep<PgPool>| async move {{ .. }}`"
)]
pub trait ShutdownFactory<Args>: Send + Sync + 'static {
    /// Declares the injection points after the signal, in order, each named by its position.
    fn dependencies(d: &mut Dependencies);

    /// Reads every injection point through `r`, then calls the closure with `signal` and awaits
    /// it. A failed read's error is returned unchanged and the closure is not called.
    fn call<'a>(&'a self, signal: Signal, r: &'a Resolver<'a>) -> BoxFuture<'a, Result<(), LookupError>>;
}

macro_rules! factory_impls {
    ($($A:ident),*) => {
        impl<F, Fut, $($A),*> Factory<($($A,)*)> for F
        where
            F: Fn($($A),*) -> Fut + Send + Sync + 'static,
            Fut: Future + Send + 'static,
            Fut::Output: Send + 'static,
            $($A: FromContainer,)*
        {
            type Output = Fut::Output;

            #[allow(unused_variables)]
            fn dependencies(d: &mut Dependencies) {
                $( d.add::<$A>(); )*
            }

            #[allow(non_snake_case, unused_variables)]
            fn call<'a>(&'a self, r: &'a Resolver<'a>) -> BoxFuture<'a, Result<Self::Output, LookupError>> {
                Box::pin(async move {
                    $( let $A = <$A as FromContainer>::from_container(r).await?; )*
                    Ok::<_, LookupError>((self)($($A),*).await)
                })
            }
        }

        impl<F, Fut, $($A),*> ShutdownFactory<($($A,)*)> for F
        where
            F: Fn(Signal, $($A),*) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = ()> + Send + 'static,
            $($A: FromContainer,)*
        {
            #[allow(unused_variables)]
            fn dependencies(d: &mut Dependencies) {
                $( d.add::<$A>(); )*
            }

            #[allow(non_snake_case, unused_variables)]
            fn call<'a>(&'a self, signal: Signal, r: &'a Resolver<'a>) -> BoxFuture<'a, Result<(), LookupError>> {
                Box::pin(async move {
                    $( let $A = <$A as FromContainer>::from_container(r).await?; )*
                    (self)(signal, $($A),*).await;
                    Ok::<(), LookupError>(())
                })
            }
        }
    };
}

factory_impls!();
factory_impls!(A1);
factory_impls!(A1, A2);
factory_impls!(A1, A2, A3);
factory_impls!(A1, A2, A3, A4);
factory_impls!(A1, A2, A3, A4, A5);
factory_impls!(A1, A2, A3, A4, A5, A6);
factory_impls!(A1, A2, A3, A4, A5, A6, A7);
factory_impls!(A1, A2, A3, A4, A5, A6, A7, A8);
factory_impls!(A1, A2, A3, A4, A5, A6, A7, A8, A9);
factory_impls!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10);
factory_impls!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11);
factory_impls!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12);

// Each erased closure clones the `Arc` into its future rather than borrowing the factory: the
// slot's future lives for the resolver's lifetime, which a borrow of the closure's own state
// cannot promise.

/// A plain factory: the future's output is the instance.
pub(crate) fn erase_factory<Args, F>(f: F) -> ErasedCtor
where
    F: Factory<Args>,
    F::Output: Send + Sync + 'static,
{
    let f = Arc::new(f);
    ctor_fn(move |r| {
        let f = Arc::clone(&f);
        Box::pin(async move {
            let value = <F as Factory<Args>>::call(&f, r).await?;
            Ok::<_, ConstructError>(instance_of(Arc::new(value)))
        })
    })
}

/// A `try_` factory: `Err` becomes `ConstructError::Failed`, which the core redacts when it
/// stores it as `FailureReason::Errored`.
pub(crate) fn erase_try_factory<Args, F, T, E>(f: F) -> ErasedCtor
where
    F: Factory<Args, Output = Result<T, E>>,
    T: Send + Sync + 'static,
    E: Into<BoxError> + Send + 'static,
{
    let f = Arc::new(f);
    ctor_fn(move |r| {
        let f = Arc::clone(&f);
        Box::pin(async move {
            match <F as Factory<Args>>::call(&f, r).await? {
                Ok(value) => Ok::<_, ConstructError>(instance_of(Arc::new(value))),
                Err(e) => Err(ConstructError::failed(e)),
            }
        })
    })
}

/// A readiness closure: a failed dependency read is `ConstructError::Dependency`, the
/// closure's own `Err` is `ConstructError::Failed`.
pub(crate) fn erase_check<Args, F, E>(f: F) -> CheckFn
where
    F: Factory<Args, Output = Result<(), E>>,
    E: Into<BoxError> + Send + 'static,
{
    let f = Arc::new(f);
    check_fn(move |r| {
        let f = Arc::clone(&f);
        Box::pin(async move {
            match <F as Factory<Args>>::call(&f, r).await? {
                Ok(()) => Ok::<(), ConstructError>(()),
                Err(e) => Err(ConstructError::failed(e)),
            }
        })
    })
}

/// An `on_init` closure: its `Err` fails `connect` as `ConnectError::Hook { reason: Errored }`,
/// and so does a failed dependency read, carrying the `LookupError`.
pub(crate) fn erase_init_hook<Args, F, E>(f: F) -> HookFn
where
    F: Factory<Args, Output = Result<(), E>>,
    E: Into<BoxError> + Send + 'static,
{
    let f = Arc::new(f);
    hook_fn(move |cx| {
        let f = Arc::clone(&f);
        let resolver = cx.resolver;
        Box::pin(async move {
            let outcome: Result<(), BoxError> = match <F as Factory<Args>>::call(&f, resolver).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e.into()),
                Err(lookup) => Err(BoxError::from(lookup)),
            };
            outcome
        })
    })
}

/// An `on_destroy` closure. It returns `()`, and its only `Err` is a failed dependency read:
/// the hook never ran.
pub(crate) fn erase_destroy_hook<Args, F>(f: F) -> HookFn
where
    F: Factory<Args, Output = ()>,
{
    let f = Arc::new(f);
    hook_fn(move |cx| {
        let f = Arc::clone(&f);
        let resolver = cx.resolver;
        Box::pin(async move { <F as Factory<Args>>::call(&f, resolver).await.map_err(BoxError::from) })
    })
}

/// A `before_shutdown` or `on_shutdown` closure, handed the winning trigger's signal. As with a
/// destroy hook, its only `Err` is a hook that never ran.
pub(crate) fn erase_signalled_hook<Args, F>(f: F) -> HookFn
where
    F: ShutdownFactory<Args>,
{
    let f = Arc::new(f);
    hook_fn(move |cx| {
        let f = Arc::clone(&f);
        let HookCx { resolver, signal, .. } = cx;
        Box::pin(async move {
            let Some(signal) = signal else {
                return Err(BoxError::from("a shutdown hook closure did not run: it was handed no shutdown signal"));
            };
            <F as ShutdownFactory<Args>>::call(&f, signal.clone(), resolver).await.map_err(BoxError::from)
        })
    })
}
