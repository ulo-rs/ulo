//! The database conformance suite against this store: each scenario on a database of its own,
//! started in the process and cut by the host.

use std::sync::Arc;
use std::time::Duration;

use community_db::{Client, Database, Memdb, MemdbOptions};
use ulo::{BoxError, BoxFuture};
use ulo_db::{Migrations, StoreModule};
use ulo_db_conformance::{Capabilities, Harness, MigrationProbe, OnTokio};

const REAL_PASSWORD: &str = "s3cret";

/// One migration, the way a driver's migrator applies it, reported to the probe.
struct Migrator(MigrationProbe);

impl Migrations<Memdb> for Migrator {
    fn run(self: Arc<Self>, client: Client) -> BoxFuture<'static, Result<(), BoxError>> {
        Box::pin(async move {
            self.0.rendezvous::<OnTokio>().await;
            let reader = client.clone();
            self.0.reads_with(Arc::new(move || {
                let reader = reader.clone();
                Box::pin(async move { reader.applied().unwrap_or(0) })
            }));
            // A migrator applies what is pending: a second run over a table that holds the
            // migration finds nothing to do, and one racing the first fails in `apply`.
            if client.applied()? > 0 {
                return Ok(());
            }
            // The round trip between reading the table and writing to it, which a lock holds
            // another replica out of.
            ulo::Timer::sleep(&OnTokio::runtime(), Duration::from_millis(50)).await;
            client.apply("1")
        })
    }
}

struct Host {
    database: Database,
}

impl ulo_db_conformance::Host for Host {
    type Harness = OnTokio;
    type Store = Memdb;

    async fn start() -> Self {
        Host { database: Database::start(REAL_PASSWORD) }
    }

    fn options(&self) -> MemdbOptions {
        self.database.options(REAL_PASSWORD)
    }

    fn unreachable_options(&self) -> MemdbOptions {
        MemdbOptions::new("memdb://app:s3cret@0")
    }

    fn bad_credentials(&self) -> MemdbOptions {
        self.database.options(ulo_db_conformance::PASSWORD)
    }

    fn malformed_options(&self, password: &str) -> MemdbOptions {
        MemdbOptions::new(format!("memdb://app:{password}@nowhere"))
    }

    async fn cut(&self) {
        self.database.cut();
    }

    async fn restore(&self) {
        self.database.restore();
    }

    fn lazily(&self, module: StoreModule<Memdb>) -> StoreModule<Memdb> {
        module.lazy()
    }

    fn migrating(&self, module: StoreModule<Memdb>, run: MigrationProbe) -> StoreModule<Memdb> {
        module.migrate(Migrator(run))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::new()
    }
}

ulo_db_conformance::conformance_suite!(Host; not_applicable {
    a_connecting_create_is_retried_and_stops_on_permanent: "`create` connects nothing; `.ready` is the retry loop",
});
