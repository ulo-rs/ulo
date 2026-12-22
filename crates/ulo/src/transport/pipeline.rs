//! The dispatch pipeline for one call, shared by every transport:
//!
//! 1. The transport opens an `Execution` in the handler's module, seeds the inputs, and builds
//!    its `Cx` around a handle to it.
//! 2. Guards, global then controller then method: the global ones read through
//!    `Resolver::entries::<AnyGuard<T>>()`, each obtained only once the one before it admitted
//!    (the shared value, the singleton, a per-execution build, or a closure's build in the scope
//!    the wiring pass decided for it), then `can_activate`. On a refusal, later guards are never
//!    built.
//! 3. Once every guard admits: the interceptors, then the controller, then the handler inside
//!    the interceptor chain. The handler closure resolves the controller itself; a singleton or
//!    per-execution controller is already built by then, so a failure to build it reaches the
//!    error handlers without passing through the interceptors. On a transport whose
//!    `Transport::BUILDS_CONTROLLER` is `false` the controller is not built here: the handler
//!    builds it if it reads it, and a failure to build it passes through the interceptors.
//! 4. Errors go through the error handlers, method first, then controller, then global, each
//!    tier last-declared first. A refusal is one of them: `Ok(false)` becomes
//!    `GuardRejected { guard }`. A panic is one too: a panic in a guard, an interceptor, the
//!    handler or an error handler becomes `PanicRecovered { stage, message }`, the message
//!    redacted. A handler's or an inner interceptor's panic is the `Err` its caller in the chain
//!    receives from `Next::run`, so the interceptors around it see it like any error. A panicking
//!    error handler's panic replaces the error and is offered to the handlers after it. An error
//!    no handler claims is returned for the transport to render (its forbidden status for
//!    `GuardRejected`, its internal-error status for `PanicRecovered`).
//! 5. The transport drops its `Cx` when the reply is written; a streaming reply holds a clone.
//!
//! A panic inside a construction the container runs, a per-execution guard or the controller,
//! is caught by that build and arrives as `LookupError::Construct` with `FailureReason::Panicked`.
//! [`is_panic`](crate::is_panic) answers true for both shapes, so an error handler that
//! treats every panic alike tests it instead of matching each. Under `panic = "abort"` nothing
//! can be caught.

use std::any::{Any, type_name};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::binding::{Instance, downcast_instance, instance_of};
use crate::error::{DispatchStage, EndStream, GuardRejected, LookupError, LookupKind, PanicRecovered};
use crate::execution::cache::Slot;
use crate::execution::{ExecShared, ExecutionRef};
use crate::graph::{Effective, Graph, ModuleId, Visible};
use crate::key::{BindingKind, Key};
use crate::lifecycle::run::CatchUnwind;
use crate::redact::{SecretRegistry, redact_panic};
use crate::resolver::Resolver;
use crate::timer::{BoxError, BoxFuture};
use crate::transport::controller::MountedHandler;
use crate::transport::enhancer::{ClosureDecl, Decl};
use crate::transport::next::{HandlerFn, Next};
use crate::transport::{AnyErrorHandler, AnyGuard, AnyInterceptor, ErasedErrorHandler, ErasedGuard, Transport};

/// Runs `handler`'s guards, interceptors and error handlers around `call` for one call: the
/// function a transport's server calls once per call it serves, inside the call's execution.
///
/// `exec` is the call's execution, the one `cx` wraps, opened in the handler's module or routed
/// to it. `call` receives a clone of `cx` and answers the handler's reply; a transport's handler
/// value supplies it. The [`HandlerInfo`](crate::HandlerInfo) is set on the execution before the
/// first guard runs, so every enhancer reads it through `cx.exec().handler()`. The order is: the
/// global guards, then the controller's, then the method's; once every guard admits, the
/// interceptors, then the controller's construction (on a transport whose
/// [`Transport::BUILDS_CONTROLLER`] is `true`), then `call` inside the interceptor chain.
///
/// Every declaration resolves with the controller module's visibility, inside `exec`, so a
/// per-execution enhancer is built once per call and shared with the handler's own dependencies.
/// An enhancer declared by closure that the wiring pass decided is built once resolves outside
/// it. A panic in a guard, an interceptor, `call` or an error handler is caught here and offered
/// to the error handlers as [`PanicRecovered`].
///
/// An execution carries one [`HandlerInfo`](crate::HandlerInfo): a second `dispatch` on the same
/// execution leaves the first handler's in place, so `cx.exec().handler()` keeps naming it.
///
/// A streamed reply is returned without being pulled; an `Err` item it yields later goes to
/// [`dispatch_late`]. See the example on [`Server`](crate::Server).
///
/// # Errors
///
/// The error no error handler claimed, for the transport to render: a guard's refusal as
/// [`GuardRejected`], a panic as `PanicRecovered`, a failed construction of
/// an enhancer or the controller as [`LookupError`], or what the handler or an
/// interceptor returned, as the last error handler to see it left it.
pub async fn dispatch<T, F, Fut>(handler: &MountedHandler<T>, exec: &ExecutionRef, cx: &T::Cx, call: F) -> Result<T::Reply, BoxError>
where
    T: Transport,
    F: FnOnce(T::Cx) -> Fut + Send,
    Fut: Future<Output = Result<T::Reply, BoxError>> + Send,
{
    // Set before the first guard, so every enhancer reads it through `cx.exec().handler()`. A
    // second dispatch on one execution keeps the first handler's.
    let _ = exec.shared.handler.set(Arc::clone(&handler.info));
    let graph = handler.module.app.graph();
    let module = handler.module.module;
    let resolver = exec.resolver().in_module(module);
    let secrets = &graph.secrets;
    let at = Lookup { graph: &graph, module, resolver: &resolver, exec: &exec.shared, secrets };
    let outcome = match caught(DispatchStage::Guard, secrets, admit(handler, &at, cx)).await {
        Ok(()) => respond(handler, &at, cx, call).await,
        Err(err) => Err(err),
    };
    match outcome {
        Ok(reply) => Ok(reply),
        Err(err) => claim(Some(handler), &at, cx, err).await,
    }
}

/// What [`dispatch_late`] tells the transport to do with an error raised after its reply began
/// streaming. An `Err` item cannot change a status, so every outcome is rendered in the
/// transport's mid-stream form.
#[non_exhaustive]
pub enum LateOutcome {
    /// Render this error in the mid-stream form: the original when no error handler claimed it,
    /// or the error the last handler returned, reshaped.
    Render(BoxError),
    /// An error handler answered `Ok`. Its reply is dropped; the transport logs that and renders
    /// the canonical form of the original error, which it kept before calling `dispatch_late`,
    /// since the handler took the original by value.
    Ignored,
    /// An error handler answered `Err(EndStream)`: end the stream as if it had returned `None`.
    End,
}

/// Runs `handler`'s error handlers over `err`, an error that arrived after the reply started:
/// an `Err` item of a reply stream, the first included, since `dispatch` returns a streaming
/// reply without pulling it. A transport calls it from the stream it is writing.
///
/// The error handlers run as they do in `dispatch`, method tier first, then controller, then
/// global, each with `cx.exec().is_late() == true` from here on, so a handler written for both
/// paths can tell them apart. `exec` is the call's execution, the one `cx` wraps.
pub async fn dispatch_late<T: Transport>(handler: &MountedHandler<T>, exec: &ExecutionRef, cx: &T::Cx, err: BoxError) -> LateOutcome {
    exec.shared.late.store(true, Ordering::Release);
    match recover(Some(handler), exec, cx, err).await {
        Ok(_ignored) => LateOutcome::Ignored,
        Err(err) if err.is::<EndStream>() => LateOutcome::End,
        Err(err) => LateOutcome::Render(err),
    }
}

/// Offers `err` to the error handlers where no `dispatch` ran around it: an error or a panic in a
/// transport's pre-dispatch stage, such as a middleware or routing. With `Some(handler)`, a route
/// matched:
/// `handler`'s method tier, then its controller tier, then the global tier. With `None`, nothing
/// matched, and only the global error handlers of `T` apply.
///
/// `exec` is the call's execution, the one `cx` wraps. With a handler, its `HandlerInfo` is set on
/// the execution first, as `dispatch` sets it, so an error handler reads the matched route through
/// `cx.exec().handler()`; with none, `handler()` stays `None`. With a handler, the error handlers
/// resolve with the controller's module; with none, with the execution's current module, the root
/// for a transport that routes after opening. Each runs under its own catch, as in `dispatch`.
///
/// # Errors
///
/// The error no error handler claimed, as the last one to see it left it, for the transport to
/// render.
pub async fn recover<T: Transport>(
    handler: Option<&MountedHandler<T>>,
    exec: &ExecutionRef,
    cx: &T::Cx,
    err: BoxError,
) -> Result<T::Reply, BoxError> {
    match handler {
        Some(handler) => {
            let _ = exec.shared.handler.set(Arc::clone(&handler.info));
            let graph = handler.module.app.graph();
            let module = handler.module.module;
            let resolver = exec.resolver().in_module(module);
            let at = Lookup { graph: &graph, module, resolver: &resolver, exec: &exec.shared, secrets: &graph.secrets };
            claim(Some(handler), &at, cx, err).await
        }
        None => {
            let resolver = exec.resolver();
            let graph = Arc::clone(&resolver.graph);
            let module = resolver.module;
            let at = Lookup { graph: &graph, module, resolver: &resolver, exec: &exec.shared, secrets: &graph.secrets };
            claim::<T>(None, &at, cx, err).await
        }
    }
}

/// Where a declaration resolves, inside the call's execution: the controller's module, or the
/// execution's own for an error offered by `recover` with no handler matched.
struct Lookup<'s> {
    graph: &'s Graph,
    module: ModuleId,
    resolver: &'s Resolver<'s>,
    exec: &'s ExecShared,
    secrets: &'s SecretRegistry,
}

/// Polls `fut` and turns a panic in it into `PanicRecovered` for `stage`. The panicked future
/// is dropped, never polled again.
pub(crate) async fn caught<R, F>(stage: DispatchStage, secrets: &SecretRegistry, fut: F) -> Result<R, BoxError>
where
    F: Future<Output = Result<R, BoxError>>,
{
    match CatchUnwind::new(fut).await {
        Ok(out) => out,
        Err(payload) => Err(recovered(stage, secrets, payload)),
    }
}

fn recovered(stage: DispatchStage, secrets: &SecretRegistry, payload: Box<dyn Any + Send>) -> BoxError {
    BoxError::from(PanicRecovered::new(stage, redact_panic(secrets, payload)))
}

async fn admit<T: Transport>(handler: &MountedHandler<T>, at: &Lookup<'_>, cx: &T::Cx) -> Result<(), BoxError> {
    for entry in at.resolver.entries::<AnyGuard<T>>()? {
        let guard = entry.resolve().await?;
        check(&*guard, cx).await?;
    }
    for decl in handler.controller_spec.guards.iter().chain(&handler.method_spec.guards) {
        let guard = obtain(decl, at).await?;
        check(&*guard, cx).await?;
    }
    Ok(())
}

async fn check<T: Transport>(guard: &AnyGuard<T>, cx: &T::Cx) -> Result<(), BoxError> {
    if <AnyGuard<T> as ErasedGuard<T>>::can_activate(guard, cx).await? {
        Ok(())
    } else {
        Err(BoxError::from(GuardRejected::new(guard.name())))
    }
}

async fn respond<T, F, Fut>(handler: &MountedHandler<T>, at: &Lookup<'_>, cx: &T::Cx, call: F) -> Result<T::Reply, BoxError>
where
    T: Transport,
    F: FnOnce(T::Cx) -> Fut + Send,
    Fut: Future<Output = Result<T::Reply, BoxError>> + Send,
{
    let interceptors = caught(DispatchStage::Interceptor, at.secrets, build_interceptors(handler, at)).await?;
    if T::BUILDS_CONTROLLER {
        build_controller(handler, at).await?;
    }
    chain(cx, &interceptors, at.secrets, call).await
}

async fn build_interceptors<T: Transport>(handler: &MountedHandler<T>, at: &Lookup<'_>) -> Result<Vec<Arc<AnyInterceptor<T>>>, BoxError> {
    let mut interceptors: Vec<Arc<AnyInterceptor<T>>> = Vec::new();
    for entry in at.resolver.entries::<AnyInterceptor<T>>()? {
        interceptors.push(entry.resolve().await?);
    }
    for decl in handler.controller_spec.interceptors.iter().chain(&handler.method_spec.interceptors) {
        interceptors.push(obtain(decl, at).await?);
    }
    Ok(interceptors)
}

/// Builds the controller into the execution ahead of the chain, so the handler closure's own
/// lookup reads the stored singleton or the execution's cached instance. A transient
/// controller is left to that lookup: building one here would build a second.
async fn build_controller<T: Transport>(handler: &MountedHandler<T>, at: &Lookup<'_>) -> Result<(), LookupError> {
    if let Some(&Visible::Binding(id)) = at.graph.lookup(at.module, handler.controller.key())
        && at.graph.binding(id).effective != Effective::Transient
    {
        at.resolver.instance(id).await?;
    }
    Ok(())
}

fn chain<'a, T, F, Fut>(
    cx: &'a T::Cx,
    interceptors: &'a [Arc<AnyInterceptor<T>>],
    secrets: &'a SecretRegistry,
    call: F,
) -> BoxFuture<'a, Result<T::Reply, BoxError>>
where
    T: Transport,
    F: FnOnce(T::Cx) -> Fut + Send + 'a,
    Fut: Future<Output = Result<T::Reply, BoxError>> + Send + 'a,
{
    let handler: HandlerFn<'a, T> =
        Box::new(move |cx: &'a T::Cx| -> BoxFuture<'a, Result<T::Reply, BoxError>> { Box::pin(call(cx.clone())) });
    Next { cx, rest: interceptors, handler, secrets }.run()
}

/// Offers `err` to each error handler in turn: `handler`'s method tier, then its controller tier,
/// each last-declared first, then the global tier, also last-contributed first. `Ok` claims it;
/// `Err` hands the next handler the error returned. A handler that cannot be built hands on its
/// own `LookupError` the same way, and one that panics hands on its `PanicRecovered`.
async fn claim<T: Transport>(handler: Option<&MountedHandler<T>>, at: &Lookup<'_>, cx: &T::Cx, mut err: BoxError) -> Result<T::Reply, BoxError> {
    if let Some(handler) = handler {
        let declared =
            handler.method_spec.error_handlers.iter().rev().chain(handler.controller_spec.error_handlers.iter().rev());
        for decl in declared {
            let attempt = async move {
                match obtain(decl, at).await {
                    Ok(eh) => offer(&*eh, err, cx).await,
                    Err(failed) => Err(BoxError::from(failed)),
                }
            };
            match caught(DispatchStage::ErrorHandler, at.secrets, attempt).await {
                Ok(reply) => return Ok(reply),
                Err(next) => err = next,
            }
        }
    }
    let global: Vec<_> = match at.resolver.entries::<AnyErrorHandler<T>>() {
        Ok(entries) => entries.collect(),
        Err(failed) => return Err(BoxError::from(failed)),
    };
    for entry in global.iter().rev() {
        let attempt = async move {
            match entry.resolve().await {
                Ok(eh) => offer(&*eh, err, cx).await,
                Err(failed) => Err(BoxError::from(failed)),
            }
        };
        match caught(DispatchStage::ErrorHandler, at.secrets, attempt).await {
            Ok(reply) => return Ok(reply),
            Err(next) => err = next,
        }
    }
    Err(err)
}

fn offer<'a, T: Transport>(eh: &'a AnyErrorHandler<T>, err: BoxError, cx: &'a T::Cx) -> BoxFuture<'a, Result<T::Reply, BoxError>> {
    <AnyErrorHandler<T> as ErasedErrorHandler<T>>::handle(eh, err, cx)
}

/// One controller- or method-level declaration as an instance of its role.
async fn obtain<R: ?Sized + Send + Sync + 'static>(decl: &Decl<R>, at: &Lookup<'_>) -> Result<Arc<R>, LookupError> {
    match decl {
        Decl::Value(value) => Ok(Arc::clone(value)),
        Decl::Closure(closure) => build_closure(closure, at).await,
        Decl::Type { key, coerce } => {
            let name = key.name(BindingKind::Single);
            // Wiring has refused a by-type enhancer the controller's module cannot see, so a
            // miss here means the graph and the declaration disagree.
            let Some(&Visible::Binding(id)) = at.graph.lookup(at.module, *key) else {
                return Err(LookupError::NotFound { key: name, kind: LookupKind::Binding });
            };
            let instance = at.resolver.instance(id).await?;
            downcast_instance::<R>(&coerce(&instance)).ok_or(LookupError::WrongType { key: name, requested: type_name::<R>() })
        }
    }
}

/// An enhancer declared by closure, in the scope the wiring pass decided for it: built once and
/// shared by every call, once per execution, or each time it is obtained.
///
/// A once-built closure is built outside the call's execution, so a read of execution data the
/// wiring pass did not see fails with `ExecutionRequired` instead of handing one call's data to
/// every later call.
async fn build_closure<R: ?Sized + Send + Sync + 'static>(closure: &ClosureDecl<R>, at: &Lookup<'_>) -> Result<Arc<R>, LookupError> {
    let slot = Slot::Closure(closure.id);
    let key = Key::of::<R, ()>().name(BindingKind::Single);
    let built = match at.graph.closures.get(&closure.id) {
        Some(Effective::Singleton) => {
            let outside = at.resolver.without_execution();
            at.resolver.app.closures.get_or_build(slot, key, || erased_build(closure, &outside)).await?
        }
        Some(Effective::PerExecution) => at.exec.cache.get_or_build(slot, key, || erased_build(closure, at.resolver)).await?,
        // `None` only for a handler `wire()` did not mount; building at every call shares nothing.
        Some(Effective::Transient) | None => return (closure.build)(at.resolver).await,
    };
    downcast_instance::<R>(&built).ok_or_else(|| LookupError::WrongType { key, requested: type_name::<R>() })
}

async fn erased_build<R: ?Sized + Send + Sync + 'static>(closure: &ClosureDecl<R>, r: &Resolver<'_>) -> Result<Instance, LookupError> {
    (closure.build)(r).await.map(instance_of::<R>)
}
