//! An adapter built on a thread with no tokio runtime current, and given none with `with_handle`,
//! takes the one current at its first use and keeps it. First used on a thread with none, it fails
//! its `prepare` naming `.with_handle(..)`, so an app on another runtime importing `WsModule` over
//! it fails `connect` before any I/O, a gateway served or not; one given a handle prepares.

use std::sync::Mutex;
use std::thread;

use ulo::{App, ConnectError, FailureReason, Module, ModuleDef, ModuleIdentity, StartupError};
use ulo_ws::{BroadcastAdapter, WsModule};
use ulo_ws_redis::Redis;

/// Nothing listens here; `prepare` and `connect` refuse before any connection is tried.
const URL: &str = "redis://127.0.0.1:6379";

#[test]
fn an_adapter_built_outside_a_runtime_and_given_none_refuses_in_prepare() {
    assert!(tokio::runtime::Handle::try_current().is_err(), "the test's thread has a tokio runtime current");
    let refused = Redis::url(URL).prepare().expect_err("an adapter with no tokio runtime prepared");
    assert!(refused.to_string().contains("`.with_handle(..)`"), "the refusal names `.with_handle(..)`: {refused}");

    let runtime = tokio::runtime::Builder::new_current_thread().enable_io().build().expect("a tokio runtime for the adapter");
    Redis::url(URL).with_handle(runtime.handle().clone()).prepare().expect("an adapter given a handle prepares");
}

/// `WsModule` over the adapter it is given, serving no gateway: a process that only broadcasts.
struct Root(Mutex<Option<Redis>>);

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        if let Some(adapter) = self.0.lock().expect("the root's lock is not poisoned").take() {
            m.import(WsModule::for_root().broadcast(adapter));
        }
    }
}

/// An app on smol leaves the adapter no tokio runtime to take.
#[test]
fn a_process_broadcasting_over_an_adapter_with_no_runtime_fails_connect() {
    futures_executor::block_on(async {
        let adapter = thread::spawn(|| Redis::url(URL)).join().expect("building the adapter on a plain thread panicked");
        let wired = App::builder(Root(Mutex::new(Some(adapter)))).runtime(ulo_runtime_smol::Smol::new(std::sync::Arc::new(async_executor::Executor::new()))).wire().expect("the app wires");
        match wired.connect().await {
            Err(StartupError::Connect { error, .. }) => {
                let ConnectError::Hook { reason: FailureReason::Errored(error), .. } = *error else {
                    panic!("expected `WsModule`'s init hook to fail `connect`, got: {error}");
                };
                assert!(error.to_string().contains("`.with_handle(..)`"), "the refusal names `.with_handle(..)`: {error}");
            }
            Err(other) => panic!("expected `WsModule`'s init hook to fail `connect`, got: {other}"),
            Ok(_) => panic!("an app connected over a broadcast adapter with no tokio runtime"),
        }
    });
}

#[test]
fn an_adapter_built_outside_a_runtime_takes_the_one_current_at_its_first_use_and_keeps_it() {
    assert!(tokio::runtime::Handle::try_current().is_err(), "the test's thread has a tokio runtime current");
    let adapter = Redis::url(URL);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    {
        let _entered = runtime.enter();
        adapter.prepare().expect("an adapter first used inside a runtime takes it");
    }
    adapter.prepare().expect("the adapter keeps the runtime it took");
}

/// A clone shares the publishing connection, whose driver runs on the runtime the first use took.
#[test]
fn a_clone_made_before_the_first_use_takes_the_runtime_the_original_took() {
    assert!(tokio::runtime::Handle::try_current().is_err(), "the test's thread has a tokio runtime current");
    let adapter = Redis::url(URL);
    let clone = adapter.clone();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    {
        let _entered = runtime.enter();
        adapter.prepare().expect("an adapter first used inside a runtime takes it");
    }
    clone.prepare().expect("the clone holds the runtime the original took");
}
