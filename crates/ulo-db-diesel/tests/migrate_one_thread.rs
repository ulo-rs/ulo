//! Migrations on a current-thread runtime, against a real SQLite file. Reading the migration source
//! waits for a task spawned on the app's runtime, as a Postgres or MySQL query waits for the
//! runtime's workers to drive its connection, so the start completes only if the migrations run
//! off the runtime's one worker.
//! Planted break: the migrations' closure run on the polling thread instead of through `Given`.
#![cfg(feature = "sqlite")]

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use diesel::migration::{Migration, MigrationSource};
use diesel::sqlite::Sqlite as SqliteBackend;
use diesel_migrations::FileBasedMigrations;
use serde_json::json;
use tokio::runtime::Handle;
use ulo::{App, Module, ModuleDef, ModuleIdentity, Signal};
use ulo_db::StoreModule;
use ulo_db_conformance::{Harness, OnTokio};
use ulo_db_diesel::{DieselMigrations, DieselOptions, Sqlite};

#[path = "../../ulo-db-conformance/support/server.rs"]
#[allow(unused_imports)]
mod server;

/// How long the start may take before the test reads it as deadlocked. A start that completes
/// takes milliseconds; a deadlocked one never ends.
const BOUND: Duration = Duration::from_secs(30);

/// A directory of migrations, read only once a task spawned on `runtime` has run.
#[derive(Clone)]
struct NeedsTheWorker {
    dir: PathBuf,
    runtime: Handle,
    waited: Arc<AtomicBool>,
}

impl MigrationSource<SqliteBackend> for NeedsTheWorker {
    fn migrations(&self) -> diesel::migration::Result<Vec<Box<dyn Migration<SqliteBackend>>>> {
        let (ran, wait) = mpsc::channel();
        self.runtime.spawn(async move {
            let _ = ran.send(());
        });
        wait.recv()?;
        self.waited.store(true, Ordering::SeqCst);
        FileBasedMigrations::from_path(&self.dir)?.migrations()
    }
}

struct Root {
    options: DieselOptions,
    source: NeedsTheWorker,
}

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_value(&self.options.url.expose().clone())
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(StoreModule::<Sqlite>::from_options(self.options.clone()).migrate(DieselMigrations::new(self.source.clone())));
    }
}

fn migrations_in(dir: &Path) -> PathBuf {
    let migrations = dir.join("migrations");
    let one = migrations.join("2026-01-01-000001_one_thread");
    std::fs::create_dir_all(&one).expect("a migration directory");
    std::fs::write(one.join("up.sql"), "create table one_thread_t (id integer)").expect("up.sql");
    std::fs::write(one.join("down.sql"), "drop table one_thread_t").expect("down.sql");
    migrations
}

#[test]
fn migrations_complete_on_a_current_thread_runtime() {
    let dir = server::Scratch::new("diesel-migrate-one-thread");
    let file = dir.0.join("app.db");
    File::create(&file).expect("the database file is created");
    let options: DieselOptions = server::options(json!({ "url": file.display().to_string() }));
    let migrations = migrations_in(&dir.0);
    let waited = Arc::new(AtomicBool::new(false));
    let waited_in_source = Arc::clone(&waited);

    let (finished, outcome) = mpsc::channel();
    // A deadlocked start never returns, so the runtime runs on a thread of its own and the test's
    // thread waits for it with a bound.
    std::thread::spawn(move || {
        let started = <OnTokio as Harness>::block_on_one_thread(async move {
            let source = NeedsTheWorker { dir: migrations, runtime: Handle::current(), waited: waited_in_source };
            let app = App::builder(Root { options, source }).runtime(<OnTokio as Harness>::runtime()).wire().expect("wires");
            let app = app.connect().await.map_err(|error| error.to_string())?;
            let _ = app.close(Signal::new("test")).await;
            Ok::<(), String>(())
        });
        let _ = finished.send(started);
    });

    match outcome.recv_timeout(BOUND) {
        Ok(Ok(())) => assert!(waited.load(Ordering::SeqCst), "the start completed without reading the migration source"),
        Ok(Err(error)) => panic!("the start failed: {error}"),
        Err(RecvTimeoutError::Timeout) => panic!("the migrations did not complete within {BOUND:?} on a current-thread runtime"),
        Err(RecvTimeoutError::Disconnected) => panic!("the runtime's thread panicked before the start returned"),
    }
}
