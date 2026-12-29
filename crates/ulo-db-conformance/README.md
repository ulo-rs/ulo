# ulo-db-conformance

The conformance suite every `ulo-db` store runs. A store is a database driver behind `ulo-db`'s
`Store` trait: `ulo-db-sqlx`, `ulo-db-diesel`, `ulo-db-seaorm`, `ulo-db-redis`, `ulo-db-mongodb`,
or one written outside the `ulo` repository. One macro stamps the suite's 14 scenarios as `#[test]`s
against the store: a malformed URL refused at `wire`, an unreachable database failing at the
connect bound, bad credentials failing at once without a retry, the loop around a `create` that
connects, a lazy start, health going down in an outage and recovering, a drain that finishes the
queries in flight, a closed client refusing queries, a connect that does not stall the thread, an
unsupported runtime refused, two keyed instances staying apart, and migrations run only on request,
once across replicas and to completion on a one-thread runtime. A store whose
`tests/conformance.rs` passes keeps the same promises as the stores `ulo` ships, each of which runs
the suite in CI.

## Install

The suite is a dev-dependency of the store crate. Its `tokio` feature brings `OnTokio`, the harness
for a store on tokio. The example below defines its store in the test file, so it takes `ulo` and
`ulo-db` as dev-dependencies too; a store crate already depends on both:

```toml
[dev-dependencies]
ulo = "=0.1.0-alpha.6"
ulo-db = "=0.1.0-alpha.6"
ulo-db-conformance = { version = "=0.1.0-alpha.6", features = ["tokio"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one. Every store runs on tokio: `StoreModule` refuses at `connect` a runtime whose
`Spawn::name` is not `"tokio"`. Without the feature the suite names no runtime crate, and a host
that drives tokio its own way writes its own `Harness`.

## First run

`tests/conformance.rs`. The store below keeps its database in a static, so the host holds the
scenarios to one at a time with `PARALLEL`; it stands in for a driver and a server, and yours takes
its place:

```rust,test_harness
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ulo::{BoxError, BoxFuture, Permanent};
use ulo_db::{Problems, Store, StoreModule};
use ulo_db_conformance::{Capabilities, MigrationProbe, OnTokio, conformance_suite};

static CUT: AtomicBool = AtomicBool::new(false);

struct Memory;

#[derive(Clone)]
struct Client {
    url: String,
    open: Arc<AtomicBool>,
}

// `memory://<password>@<place>`: `up` answers, any other place does not.
fn parts(url: &str) -> Option<(&str, &str)> {
    url.strip_prefix("memory://")?.split_once('@')
}

impl Store for Memory {
    const NAME: &'static str = "memory";
    type Options = String;
    type Client = Client;

    fn create_connects(_: &String) -> bool {
        false
    }

    fn validate(url: &String) -> Result<(), Problems> {
        let mut problems = Problems::new();
        if parts(url).is_none() {
            // The message names no part of the URL: its password would reach a log.
            problems.at("url", "not a `memory://password@place` URL");
        }
        problems.into_result()
    }

    fn create(url: &String) -> BoxFuture<'static, Result<Client, BoxError>> {
        let client = Client { url: url.clone(), open: Arc::new(AtomicBool::new(true)) };
        Box::pin(async move { Ok(client) })
    }

    fn ping(client: &Client) -> BoxFuture<'static, Result<(), BoxError>> {
        let client = client.clone();
        Box::pin(async move {
            let (password, place) = parts(&client.url).ok_or("malformed")?;
            if !client.open.load(Ordering::SeqCst) {
                Err("the client is closed".into())
            } else if place != "up" {
                Err("nothing listens there".into())
            } else if CUT.load(Ordering::SeqCst) {
                Err("the connection was reset".into())
            } else if password != "secret" {
                // A refusal a retry cannot cure is marked `Permanent`.
                Err(Permanent::new(std::io::Error::other("authentication failed")).into())
            } else {
                Ok(())
            }
        })
    }

    fn close(client: Client) -> BoxFuture<'static, ()> {
        client.open.store(false, Ordering::SeqCst);
        Box::pin(async {})
    }
}

struct Host;

impl ulo_db_conformance::Host for Host {
    type Harness = OnTokio;
    type Store = Memory;

    const PARALLEL: Option<NonZeroUsize> = NonZeroUsize::new(1);

    async fn start() -> Self {
        CUT.store(false, Ordering::SeqCst);
        Host
    }

    fn options(&self) -> String {
        "memory://secret@up".into()
    }

    fn unreachable_options(&self) -> String {
        "memory://secret@nowhere".into()
    }

    fn bad_credentials(&self) -> String {
        format!("memory://{}@up", ulo_db_conformance::PASSWORD)
    }

    fn malformed_options(&self, password: &str) -> String {
        format!("{password}, not a URL")
    }

    async fn cut(&self) {
        CUT.store(true, Ordering::SeqCst);
    }

    async fn restore(&self) {
        CUT.store(false, Ordering::SeqCst);
    }

    fn lazily(&self, module: StoreModule<Memory>) -> StoreModule<Memory> {
        module.lazy()
    }

    fn migrating(&self, module: StoreModule<Memory>, _run: MigrationProbe) -> StoreModule<Memory> {
        module
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::new().without_migrations("the store has no migrator")
    }
}

conformance_suite!(Host; not_applicable {
    a_connecting_create_is_retried_and_stops_on_permanent: "`create` connects nothing; `.ready` is the retry loop",
});
```

`cargo test --test conformance` runs every scenario as a test of its own, named after the scenario.

Your store takes `Memory`'s place, as a type implementing `Store`, and your host a `Host`:

- `start()` starts the environment for one scenario, so no state leaks between scenarios: a fresh
  container, or a fresh file.
- `options()` reaches the server through a relay the host cuts for the outage scenarios;
  `unreachable_options()` names a host nothing answers at, each attempt ending within about a
  second through the driver's connect or acquire timeout, since the scenario bounds the connect at
  three seconds and wants at least two attempts inside it; `bad_credentials()` carries
  `ulo_db_conformance::PASSWORD` as the refused password, so a scenario can assert that no refusal
  prints it; `malformed_options(password)` is what the store's `validate` refuses.
- `cut()` and `restore()` begin and end an outage: connections through `options()` close and new
  ones fail between them. `Relay::cut_for` in `ulo_db_conformance::relay` does both for a server
  reached over TCP.
- `lazily(module)` and `migrating(module, probe)` give the store module `.lazy()` and the migrations
  the lock scenario runs. Each migration hands the probe a reader of the version table through
  `probe.reads_with(..)`, then waits at `probe.rendezvous::<OnTokio>()` before the migrator runs, so
  two unlocked replicas migrate together; a migration scenario fails when no migration handed over
  a reader.

## What a host declares

`capabilities()` says what the store offers, and each is held unless declared absent with its
reason: `lazy_start`, `migrations` and `close`. A scenario that needs an absent capability skips,
writing the reason to standard error through `skipped`; libtest counts a skip as a pass. A store
whose `create` connects declares `lazy_start` absent, since it refuses `.lazy()` at registration.

`not_applicable { scenario: "reason" }` is for a scenario that cannot apply to the store for a
reason no capability names, such as the loop around a `create` that connects, in a store whose
`create` connects nothing:

```text
conformance_suite!(Host; not_applicable {
    a_connecting_create_is_retried_and_stops_on_permanent: "`create` connects nothing",
});
```

The test is stamped `#[ignore = "<reason>"]`, so the report counts it as ignored and prints the
reason; a name that is no scenario fails to compile, and `cargo test -- --ignored` runs it, where it
fails. A scenario the store should pass and does not yet goes under
`pending { scenario: "reason" }`, which is stamped the same way and fails the same way when run.

## Scenarios

The scenarios are the functions of the [`cases`](https://docs.rs/ulo-db-conformance/latest/ulo_db_conformance/cases/)
modules, each generic over the host, so a store crate runs one alone to debug it. A scenario asserts
kinds, reasons and the bounds it waits within. It reads a message's text in two places: no refusal
prints the password, and on a store whose `create` connects, the refusal of `.lazy()` names the
store.

[`community-db`](https://github.com/ulo-rs/ulo/tree/master/crates/ulo-codegen-tests/fixtures/community-db)
is a complete store written as a crate outside the workspace would write it, over an in-process
database with a lock and a version table, against the public API of `ulo-db` alone. It passes all
14 scenarios but the one above, with its `tests/conformance.rs` run in CI.

## Will it work for me

- **Rust 1.88** or later.
- **Runtimes:** tokio alone. The suite's `tokio` feature brings `OnTokio`, and `StoreModule` refuses
  a runtime of another name.
- **A server per scenario:** a store over a real server starts one for each scenario, so no state
  leaks between them. The scenarios run in parallel under libtest; a host short of memory sets
  `Host::PARALLEL`, or `ULO_CONFORMANCE_PARALLEL` to a positive integer, to bound how many hold a
  server at once.
- **Timing:** the suite runs on your machine, and its waits are bounded rather than exact. A
  scenario about a bound, such as the unreachable database's three seconds, passes when the
  store's answer arrives within a margin of it and fails on a store that answers early or ignores
  the bound. A slow server raises what a scenario allows through `Host::budget`. An app the
  scenario starts is bounded: one that fails to wire or connect writes the cause to a file and
  panics. `migrations_complete_on_one_thread` reads an app that has not connected, migrated and
  closed within 60 s as deadlocked, whatever the budget, and leaves its thread parked until the
  test process exits. `Host::start`, `cut` and `restore` are the host's own and run unbounded, so
  one that never returns hangs its scenario.
- **The budget:** `Budget::new(boot, settle, recovery)` sets it, and this suite reads no `boot`.
  `settle`, 500 ms by default, is how long a health reading is given to turn, or watched not to,
  and how long the querying execution is held into the drain; `recovery`, 10 s, is how long after
  `restore` the store has to answer again; `stall`, 50 ms, set with `with_stall`, is the longest
  `connecting_does_not_stall_the_thread` lets the thread go without polling a due task.
- **The stall measured:** with `ULO_CONF_REPORT_STALL` set,
  `connecting_does_not_stall_the_thread` writes
  `ULO_STALL_MS <longest gap> during <step> ticks <count>` to standard error once its ticker has
  stopped. libtest captures the line, so pass `-- --show-output` to see it.
- **Startup failures** are written to a file before the test panics: under `$ULO_CONFORMANCE_FAILURES`
  when it is set, otherwise under `conformance-failures` in the target directory the test binary
  was built into.
- **Stability:** the scenarios, `Host` and `conformance_suite!` are the contract a store is held
  to. While the version is a pre-release, every `ulo` crate releases at one version and a
  pre-release may change any of them. From `0.1.0` on, a release that adds or tightens a scenario
  or changes the contract is a minor release, `0.1` to `0.2`, since a store that passed the earlier
  suite can fail it.

## Where to go next

- The API docs on [docs.rs](https://docs.rs/ulo-db-conformance), or `cargo doc --open`.
- The suites of the stores `ulo` ships:
  [sqlx](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-db-sqlx/tests/conformance.rs),
  [diesel](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-db-diesel/tests/conformance.rs),
  [SeaORM](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-db-seaorm/tests/conformance.rs),
  [Redis](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-db-redis/tests/conformance.rs)
  and [MongoDB](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-db-mongodb/tests/conformance.rs).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
