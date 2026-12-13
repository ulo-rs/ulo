//! `ulo_db::given_runtime` answers the app's runtime while a store's method, its migration lock or
//! its migrations are polled, and nothing outside them. The store is a fake that records what it
//! reads in each method.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ulo::{App, BoxError, BoxFuture, Module, ModuleDef, ModuleIdentity, Signal, Spawn};
use ulo_config::Problems;
use ulo_conformance_support::{Harness, OnTokio};
use ulo_db::{MigrationLock, Migrations, Store, StoreModule, given_runtime};

/// The method and the name of the runtime it read, `None` when it read none.
static SEEN: Mutex<Vec<(&'static str, Option<&'static str>)>> = Mutex::new(Vec::new());

fn note(method: &'static str) {
    let read = given_runtime().map(|runtime| Spawn::name(&*runtime));
    SEEN.lock().unwrap_or_else(PoisonError::into_inner).push((method, read));
}

struct Fake;

impl Store for Fake {
    const NAME: &'static str = "fake";
    type Options = String;
    type Client = String;

    fn create_connects(_: &String) -> bool {
        false
    }

    fn validate(_: &String) -> Result<(), Problems> {
        Ok(())
    }

    fn create(o: &String) -> BoxFuture<'static, Result<String, BoxError>> {
        let o = o.clone();
        Box::pin(async move {
            note("create");
            Ok(o)
        })
    }

    fn ping(_: &String) -> BoxFuture<'static, Result<(), BoxError>> {
        Box::pin(async {
            note("ping");
            Ok(())
        })
    }

    fn close(_: String) -> BoxFuture<'static, ()> {
        Box::pin(async { note("close") })
    }
}

impl MigrationLock for Fake {
    type Guard = ();

    fn lock(_: &String, _: Duration) -> BoxFuture<'static, Result<(), BoxError>> {
        Box::pin(async {
            note("lock");
            Ok(())
        })
    }

    fn unlock(_: ()) -> BoxFuture<'static, ()> {
        Box::pin(async { note("unlock") })
    }
}

struct Migrator;

impl Migrations<Fake> for Migrator {
    fn run(self: Arc<Self>, _: String) -> BoxFuture<'static, Result<(), BoxError>> {
        Box::pin(async {
            note("migrate");
            Ok(())
        })
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(StoreModule::<Fake>::from_options("x".to_owned()).migrate(Migrator));
    }
}

/// Planted break: `scoped` left out of any one of the module's calls, which then reads `None`.
#[test]
fn every_store_call_reads_the_apps_runtime_and_nothing_else_does() {
    <OnTokio as Harness>::block_on(async {
        let app = App::builder(Root).runtime(<OnTokio as Harness>::runtime()).wire().expect("wires");
        let app = app.connect().await.unwrap_or_else(|error| panic!("the app did not connect: {error}"));
        let _ = app.close(Signal::new("test")).await;
        assert!(given_runtime().is_none(), "the scope outlived the calls it wrapped");
    });
    let seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner).clone();
    for method in ["create", "lock", "migrate", "unlock", "close"] {
        assert!(seen.contains(&(method, Some("tokio"))), "`{method}` did not read the app's runtime: {seen:?}");
    }
    assert!(seen.iter().all(|(_, read)| read.is_some()), "a call read no runtime: {seen:?}");
}
