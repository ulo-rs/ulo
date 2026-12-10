//! The clean-up of a `listen()` that fails after `connect`: the servers already bound are closed,
//! each bounded as at the shutdown's close step, then the `OnModuleDestroy` hooks run for what
//! `connect` initialized. No before-shutdown or on-shutdown hook runs. What the clean-up records
//! travels in `StartupError::Bind`'s `teardown` or in `ConfigureErrors::teardown`.
//!
//! The bound on a `close` runs on `Frozen`, whose every sleep ends at once.

#[macro_use]
mod common;

use std::sync::Arc;

use common::*;
use ulo::{App, FailureReason, HookKind, Limit, ModuleDef, ShutdownFailure, Signal, StartupError, TypeName};
use ulo_runtime_tokio::Tokio;

struct A;
struct S1;

/// A root whose `S1` logs each lifecycle hook it has as `s1 <hook>`.
fn logged(log: &Log) -> Mod<A> {
    let l = log.clone();
    Mod::<A>::new(move |m: &mut ModuleDef<'_>| {
        let (init, before, destroy, after) = (l.clone(), l.clone(), l.clone(), l.clone());
        m.singleton(|| async { S1 })
            .on_init(move || {
                let log = init.clone();
                async move {
                    log.push("s1 init");
                    Ok::<(), Boom>(())
                }
            })
            .before_shutdown(move |_s: Signal| {
                let log = before.clone();
                async move { log.push("s1 before-shutdown") }
            })
            .on_destroy(move || {
                let log = destroy.clone();
                async move { log.push("s1 destroy") }
            })
            .on_shutdown(move |_s: Signal| {
                let log = after.clone();
                async move { log.push("s1 on-shutdown") }
            });
    })
}

/// A root whose `S1` has a destroy hook that panics.
fn panicking_destroy() -> Mod<A> {
    Mod::<A>::new(|m: &mut ModuleDef<'_>| {
        m.singleton(|| async { S1 }).on_destroy(|| async { panic!("destroy panics") });
    })
}

fn tokio(root: impl ulo::Module) -> ulo::AppBuilder {
    App::builder(root).runtime(Tokio::current())
}

fn frozen(root: impl ulo::Module) -> ulo::AppBuilder {
    tokio(root).timer(Frozen::new())
}

async fn listen_err(builder: ulo::AppBuilder, servers: Vec<Queued>) -> StartupError {
    match within("listen", listened(builder, servers)).await {
        Err(error) => error,
        Ok(_) => panic!("listen() succeeded; a server was expected to fail it"),
    }
}

fn is_destroy_panic(failure: &ShutdownFailure) -> bool {
    matches!(failure, ShutdownFailure::Hook { hook: HookKind::OnModuleDestroy, reason, .. } if matches!(**reason, FailureReason::Panicked(_)))
}

#[tokio::test]
async fn a_bind_failure_closes_the_bound_servers_then_runs_the_destroy_hooks_and_no_shutdown_hook() {
    let log = Log::new();
    let error = listen_err(
        tokio(logged(&log)),
        vec![server(TestServer::<TA>::new("a", &log)), server(TestServer::<TB>::new("b", &log).fail_bind())],
    )
    .await;

    let StartupError::Bind { transport, teardown, .. } = &error else { panic!("expected a bind failure, got: {error}") };
    assert_eq!(*transport, TypeName::of::<TB>());
    assert!(teardown.is_empty(), "nothing in the clean-up failed: {error}");
    assert_eq!(log.events(), ["s1 init", "prepare a", "prepare b", "bind a", "bind b", "close a", "s1 destroy"]);
}

#[tokio::test]
async fn a_prepare_failure_runs_the_destroy_hooks_and_no_shutdown_hook() {
    let log = Log::new();
    let error = listen_err(tokio(logged(&log)), vec![server(TestServer::<TA>::new("a", &log).fail_prepare())]).await;

    let StartupError::Configure(report) = &error else { panic!("expected configuration errors, got: {error}") };
    assert!(report.teardown().is_empty(), "nothing in the clean-up failed: {error}");
    assert_eq!(log.events(), ["s1 init", "prepare a", "s1 destroy"]);
}

#[tokio::test]
async fn a_refusal_for_a_missing_runtime_runs_the_destroy_hooks() {
    let log = Log::new();
    let error = listen_err(
        App::builder(logged(&log)).timer(Frozen::new()),
        vec![server(TestServer::<TA>::new("a", &log)), server(TestServer::<TB>::new("b", &log))],
    )
    .await;

    let StartupError::Bind { source, .. } = &error else { panic!("expected a bind failure, got: {error}") };
    assert!(source.downcast_ref::<ulo::RuntimeMissing>().is_some(), "{error}");
    assert!(error.to_string().contains("transports `TA`, `TB` are"), "the refusal names every queued transport: {error}");
    assert_eq!(log.events(), ["s1 init", "s1 destroy"], "no server was asked to prepare");
}

#[tokio::test]
async fn a_destroy_hook_failing_in_the_clean_up_is_reported_beside_the_failure() {
    let log = Log::new();
    let error = listen_err(tokio(panicking_destroy()), vec![server(TestServer::<TA>::new("a", &log).fail_bind())]).await;
    let StartupError::Bind { teardown, .. } = &error else { panic!("expected a bind failure, got: {error}") };
    assert!(matches!(&teardown[..], [failure] if is_destroy_panic(failure)), "{error}");
    assert!(error.to_string().contains("recorded 1 failure"), "the report prints the clean-up: {error}");

    let error = listen_err(tokio(panicking_destroy()), vec![server(TestServer::<TA>::new("a", &log).fail_prepare())]).await;
    let StartupError::Configure(report) = &error else { panic!("expected configuration errors, got: {error}") };
    assert!(matches!(report.teardown(), [failure] if is_destroy_panic(failure)), "{error}");
    assert!(error.to_string().contains("recorded 1 failure"), "the report prints the clean-up: {error}");
}

#[tokio::test]
async fn a_panicking_bind_is_reported_as_the_servers_failure_and_the_bound_servers_are_closed() {
    let log = Log::new();
    let error = listen_err(
        tokio(logged(&log)),
        vec![server(TestServer::<TA>::new("a", &log)), server(TestServer::<TB>::new("b", &log).panic_bind())],
    )
    .await;

    let StartupError::Bind { transport, source, .. } = &error else { panic!("expected a bind failure, got: {error}") };
    assert_eq!(*transport, TypeName::of::<TB>());
    assert!(source.to_string().contains("bind b panicked"), "the source is the panic's message: {source}");
    assert!(ulo::is_panic(&(Box::new(error) as ulo::BoxError)), "`is_panic` reads the panic under `Bind`");
    assert_eq!(log.events(), ["s1 init", "prepare a", "prepare b", "bind a", "bind b", "close a", "s1 destroy"]);
}

#[tokio::test]
async fn a_clean_up_close_that_never_ends_is_cut_at_its_bound_and_recorded() {
    let log = Log::new();
    let error = listen_err(
        frozen(logged(&log)),
        vec![
            server(TestServer::<TA>::new("a", &log).close_with(CloseMode::Pending)),
            server(TestServer::<TB>::new("b", &log).fail_bind()),
        ],
    )
    .await;

    let StartupError::Bind { teardown, .. } = &error else { panic!("expected a bind failure, got: {error}") };
    assert!(
        matches!(&teardown[..], [ShutdownFailure::Close { transport, reason: FailureReason::TimedOut { limit: Limit::Default, .. }, .. }]
            if *transport == TypeName::of::<TA>()),
        "{error}"
    );
    assert!(log.has("s1 destroy"), "the destroy hooks run after the cut close: {:?}", log.events());
}

#[tokio::test]
async fn a_clean_up_close_that_fails_is_recorded() {
    let log = Log::new();
    let error = listen_err(
        tokio(logged(&log)),
        vec![
            server(TestServer::<TA>::new("a", &log).close_with(CloseMode::Err)),
            server(TestServer::<TB>::new("b", &log).fail_bind()),
        ],
    )
    .await;

    let StartupError::Bind { teardown, .. } = &error else { panic!("expected a bind failure, got: {error}") };
    assert!(
        matches!(&teardown[..], [ShutdownFailure::Close { transport, reason: FailureReason::Errored(_), .. }] if *transport == TypeName::of::<TA>()),
        "{error}"
    );
    assert!(error.to_string().contains("closing the servers already bound"), "the report names the clean-up: {error}");
}

/// A `close` on a handle taken before `listen` that arrives while the clean-up runs the destroy
/// hooks waits for them and runs none again, whichever of the two takes the shutdown first.
#[tokio::test]
async fn a_close_arriving_during_the_clean_up_runs_no_hook_again() {
    let log = Log::new();
    let gate = Gate::new(false);
    let (l, g) = (log.clone(), Arc::clone(&gate));
    let root = Mod::<A>::new(move |m: &mut ModuleDef<'_>| {
        let (before, destroy, after) = (l.clone(), l.clone(), l.clone());
        let g = Arc::clone(&g);
        m.singleton(|| async { S1 })
            .before_shutdown(move |_s: Signal| {
                let log = before.clone();
                async move { log.push("s1 before-shutdown") }
            })
            .on_destroy(move || {
                let (log, gate) = (destroy.clone(), Arc::clone(&g));
                async move {
                    log.push("s1 destroy start");
                    gate.pass().await;
                    log.push("s1 destroy end");
                }
            })
            .on_shutdown(move |_s: Signal| {
                let log = after.clone();
                async move { log.push("s1 on-shutdown") }
            });
    });
    watchdog();
    let app = tokio(root).wire().unwrap().connect().await.expect("connect failed");
    let handle = app.handle();
    let listening = tokio::spawn(app.bind(TestServer::<TA>::new("a", &log).fail_bind()).listen());
    within("the destroy hook", async {
        while !log.has("s1 destroy start") {
            tokio::task::yield_now().await;
        }
    })
    .await;

    let closing = tokio::spawn(handle.close(Signal::new("late")));
    gate.open();
    let error = match within("listen", listening).await.expect("listen did not panic") {
        Err(error) => error,
        Ok(_) => panic!("listen() succeeded"),
    };
    assert!(matches!(error, StartupError::Bind { .. }), "{error}");
    within("close", closing).await.expect("close did not panic").expect("the late close records nothing");
    assert_eq!(log.events(), ["prepare a", "bind a", "s1 destroy start", "s1 destroy end"], "one destroy, and no shutdown hook");
}
