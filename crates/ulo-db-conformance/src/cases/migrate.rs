use std::time::Duration;

use futures_util::future::join;
use ulo::{App, Connected, StartupError};
use ulo_db::MigrationFailed;

use crate::cases::{PATIENT, Root, builder, carried, closed, connected, eventually, store, wired};
use crate::{Harness, Host, MigrationProbe, report};

/// Whether `scenario` runs: on a host declared without `migrations` it is skipped, writing the
/// declared reason.
fn runs_migrations<H: Host>(host: &H, scenario: &str) -> bool {
    match host.capabilities().why_not_migrations() {
        Some(reason) => {
            crate::skipped(scenario, "migrations", reason);
            false
        }
        None => true,
    }
}

/// Migrations run only on request. Planted breaks: migrations run without `.migrate(..)`; migrations
/// not finished when `connect` returns (the migration run in a detached task).
///
/// An app whose module has no `.migrate(..)` connects and closes first. An app whose module is
/// given the host's migrations through [`Host::migrating`] then wires without running them, since
/// `wire` builds nothing, and has run them once when `connect` returns, in the module's init hook:
/// had the first app applied them, nothing would be pending and the version table would stay empty.
/// The table is read through the probe, not counted by the migrations. A second app given the same
/// migrations finds nothing pending, and the table still holds one row. A migration run at
/// registration, or run again over a schema that holds it, moves the count off the one asserted;
/// a migration still running when `connect` returns reads as an empty table.
pub async fn only_on_request<H: Host>() {
    let host = H::start().await;
    if !runs_migrations(&host, "migrations_run_only_on_request") {
        return;
    }
    let probe = MigrationProbe::new();

    let plain = connected(builder::<H>(Root::new().import(store::<H>(host.options()))), "an app without `.migrate(..)`").await;
    closed(plain, "the app without `.migrate(..)`").await;

    let app = wired(
        builder::<H>(Root::new().import(host.migrating(store::<H>(host.options()), probe.clone()))),
        "an app with `.migrate(..)`",
    );
    assert_eq!(probe.applied().await, 0, "migrations ran at `wire`, which builds nothing");
    let app = match app.connect().await {
        Ok(app) => app,
        Err(error) => panic!("an app with `.migrate(..)` did not connect{}: {}", migration_failure(&error), report(&error)),
    };
    read_through(&probe);
    assert_eq!(
        probe.applied().await,
        1,
        "the requested migrations were not finished when `connect` returned: none pending means an app that did not ask for them applied them, and a migration left to a detached task is still running"
    );
    closed(app, "the app with `.migrate(..)`").await;

    let again = connected(
        builder::<H>(Root::new().import(host.migrating(store::<H>(host.options()), probe.clone()))),
        "a second app with `.migrate(..)`",
    )
    .await;
    assert_eq!(probe.applied().await, 1, "migrations already applied ran again in a second app");
    closed(again, "the second app with `.migrate(..)`").await;
}

/// Two replicas started against one server apply the migrations once, the second waiting on the
/// lock. The scenario uses ordinary DDL, since `CREATE INDEX CONCURRENTLY` can deadlock against a
/// session waiting on an advisory lock. Planted breaks: the migration lock removed; the lock
/// released before the migrations run.
///
/// The replicas are two apps in one process, each with its own graph and its own client, built
/// from the host's options with the same migrations, so the server sees two clients as it would
/// two processes. Both are wired first and then connected together, and the host's migrations hold
/// each replica at a two-party rendezvous (500ms at most) before the real migrator runs, so without
/// a lock both start together. Both connect, and the version table, read once after both have
/// finished, holds one row. Nothing is counted around a replica's own run: the migration is a
/// `CREATE TABLE`, which the server refuses to repeat, so a second application fails that
/// replica's start.
///
/// For sqlx the lock-removal break stays green: sqlx's own migrator takes a lock of its own, which
/// makes ulo's redundant there, so this scenario cannot prove ulo's lock on sqlx and the ordering
/// break (the lock released before the migrations run) is the evidence for sqlx. Lock removal is
/// the evidence for SeaORM and Diesel, whose migrators take none.
pub async fn once_across_replicas<H: Host>() {
    let host = H::start().await;
    if !runs_migrations(&host, "migrations_run_once_across_replicas") {
        return;
    }
    let probe = MigrationProbe::new();
    let replica = |n: &str| {
        wired(
            builder::<H>(Root::new().import(host.migrating(store::<H>(host.options()), probe.clone()))),
            &format!("replica {n}"),
        )
    };
    let (first, second) = (replica("1"), replica("2"));
    let (first, second) = join(first.connect(), second.connect()).await;
    let first = started(first, "replica 1");
    let second = started(second, "replica 2");
    read_through(&probe);
    let applied = probe.applied().await;
    assert_eq!(applied, 1, "the version table holds {applied} rows after two replicas raced on one server");
    closed(first, "replica 1").await;
    closed(second, "replica 2").await;
}

/// How long [`on_one_thread`] waits for its app before reading the start as deadlocked. The app's
/// connect and its wait for the migration lock are each bounded by [`PATIENT`], so a start the store
/// refuses on a running runtime reports that refusal inside this wait, and one more [`PATIENT`] is
/// left for the migration, the probe's read and the close.
const HANG: Duration = PATIENT.saturating_mul(3);

/// Migrations complete on a one-thread runtime. Planted break: a migrator that blocks the thread
/// polling the start until the database answers (Diesel's migrations run on the polling thread
/// instead of the runtime's blocking pool).
///
/// The app wires, connects with the host's migrations and closes inside
/// [`Harness::block_on_one_thread`], on a thread of its own, while the scenario waits for that
/// thread on its own runtime. A migrator that parks the thread polling the start until a query
/// answers deadlocks there: a server's answer needs the runtime's worker to drive the
/// connection's I/O, and the one worker is the parked thread. A parked runtime fires none of the
/// store's bounds, so the scenario's wait, 60 s, is the one that ends it, and an app still on
/// its runtime ends well inside it. The version table, read through the probe before the app
/// closes, holds one row. A thread left deadlocked stays parked until the test process exits.
pub async fn on_one_thread<H: Host>() {
    let host = H::start().await;
    if !runs_migrations(&host, "migrations_complete_on_one_thread") {
        return;
    }
    let probe = MigrationProbe::new();
    let root = Root::new().import(host.migrating(store::<H>(host.options()).connect_within(PATIENT), probe.clone()));
    let one_thread = std::thread::spawn(move || {
        <H::Harness as Harness>::block_on_one_thread(async move {
            let app = match wired(builder::<H>(root), "an app with `.migrate(..)` on one thread").connect().await {
                Ok(app) => app,
                Err(error) => panic!(
                    "an app with `.migrate(..)` did not connect on a one-thread runtime{}: {}",
                    migration_failure(&error),
                    report(&error)
                ),
            };
            read_through(&probe);
            let applied = probe.applied().await;
            closed(app, "the app with `.migrate(..)` on one thread").await;
            applied
        })
    });
    if !eventually::<H>(HANG, || one_thread.is_finished()).await {
        panic!(
            "an app with `.migrate(..)` did not connect and close within {HANG:?} on a one-thread runtime: its migrations block the thread polling the start, which the database's answer needs"
        );
    }
    let applied = one_thread.join().unwrap_or_else(|panicked| std::panic::resume_unwind(panicked));
    assert_eq!(applied, 1, "the version table holds {applied} rows after the migrations ran on a one-thread runtime");
}

/// Fails the scenario when no migration handed the probe a reader once the app connected: the
/// version table would read empty and the failure would blame the store.
fn read_through(probe: &MigrationProbe) {
    if !probe.has_reader() {
        crate::startup_failed!(
            "no migration called `MigrationProbe::reads_with` before `connect` returned, so the version table cannot be read: the host's `migrating` gave the module no migrations, or they never call it"
        );
    }
}

fn started(outcome: Result<App<Connected>, StartupError>, what: &str) -> App<Connected> {
    outcome.unwrap_or_else(|error| {
        panic!("{what} did not connect beside the other{}: {}", migration_failure(&error), report(&error))
    })
}

/// Names a `MigrationFailed` under `error`, the refusal a replica gets that ran the migrations
/// unlocked into the other's, or that waited past the lock's bound.
fn migration_failure(error: &StartupError) -> String {
    match carried::<MigrationFailed>(error) {
        Some(failed) => format!(" (its migrations failed in `{}`)", failed.module),
        None => String::new(),
    }
}
