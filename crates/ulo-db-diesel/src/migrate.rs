//! `diesel_migrations` through `AsyncConnectionWrapper`, which drives each query's future to
//! completion on the thread that runs the migrations. The wrapper blocks with `CallingThread`, a
//! `BlockOn` of the crate's own over `futures_executor::block_on`, which holds no runtime and looks
//! none up from the thread; diesel-async's default reads `Handle::try_current()` and builds a
//! runtime of its own when that finds none. `AsyncMigrationHarness` uses `block_in_place`, which
//! panics on a current-thread runtime, and is not used. `diesel_migrations` takes no lock, so
//! `ulo-db`'s lock wraps the run.
//!
//! The migrations run through `Given` on a blocking-pool thread of the runtime `ulo-db` gave the
//! call, never on a worker. `block_on` parks the thread it is called on until the query answers,
//! and a Postgres or MySQL answer needs the runtime's workers, which drive the connection's I/O and
//! the Postgres connection's own task. On a current-thread runtime the worker is the thread polling
//! the start, so migrations parked there would deadlock the start.
//!
//! The migrations run on a connection from the pool, so an in-memory SQLite database with a pool of
//! one is migrated on the connection the application then uses. When `ulo-db`'s bound passes first,
//! the closure is left to finish on its blocking-pool thread, since a thread cannot be cancelled,
//! and the start fails with `MigrationFailed`.

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use std::future::Future;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use std::sync::Arc;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use diesel::backend::Backend;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use diesel::migration::{Migration, MigrationSource};
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use diesel_async::async_connection_wrapper::{AsyncConnectionWrapper, BlockOn};
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use diesel_async::pooled_connection::deadpool::Object;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use diesel_migrations::MigrationHarness;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use ulo::{BoxError, BoxFuture};
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use ulo_db::Migrations;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use crate::store::Given;

/// A `diesel_migrations` source, `embed_migrations!()`'s value or a directory's, for
/// [`StoreModule::migrate`](ulo_db::StoreModule::migrate).
///
/// It answers no [`identity`](ulo_db::Migrations::identity), since the source is held by value and
/// `embed_migrations!()` is a constant with no address of its own, so two imports compare the
/// `.migrate(..)` call that set it, its file, line and column. One source written at two calls is
/// refused at `wire()` as `DifferingSettings`, and two sources passed through one helper function's
/// single call are one module, the second import running the first's migrations: build the store
/// module in one function that both importers call, with one source.
pub struct DieselMigrations<M> {
    #[cfg_attr(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")), allow(dead_code))]
    pub(crate) source: M,
}

impl<M> DieselMigrations<M> {
    /// Wraps `source`: `embed_migrations!()`'s `EmbeddedMigrations`, or a `FileBasedMigrations`
    /// read from a directory at run time. The store's engine bounds it to `MigrationSource` for
    /// that backend where `.migrate(..)` takes it.
    pub fn new(source: M) -> Self {
        DieselMigrations { source }
    }
}

/// The `BlockOn` the migrations' connection is wrapped with: `futures_executor::block_on` on the
/// calling thread, a blocking-pool thread of the given runtime. It holds no runtime and looks none
/// up from the thread.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
struct CallingThread;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
impl BlockOn for CallingThread {
    fn block_on<F: Future>(&self, f: F) -> F::Output {
        futures_executor::block_on(f)
    }

    fn get_runtime() -> Self {
        CallingThread
    }
}

/// A connection as `diesel_migrations` drives it.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
type Migrating<C> = AsyncConnectionWrapper<C, CallingThread>;

/// The source behind the module's shared handle, since `run_pending_migrations` takes its source
/// by value and the module keeps the migrations for every run.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
struct Shared<M>(Arc<DieselMigrations<M>>);

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
impl<DB: Backend, M: MigrationSource<DB>> MigrationSource<DB> for Shared<M> {
    fn migrations(&self) -> diesel::migration::Result<Vec<Box<dyn Migration<DB>>>> {
        self.0.source.migrations()
    }
}

#[cfg(feature = "postgres")]
impl<M> Migrations<crate::Postgres> for DieselMigrations<M>
where
    M: MigrationSource<diesel::pg::Pg> + Send + Sync + 'static,
{
    fn run(self: Arc<Self>, client: crate::PgPool) -> BoxFuture<'static, Result<(), BoxError>> {
        Box::pin(async move {
            let given = Given::current()?;
            let conn = client.get().await?;
            given
                .run(move || {
                    let mut conn = Migrating::<Object<diesel_async::AsyncPgConnection>>::from(conn);
                    conn.run_pending_migrations(Shared(self)).map(drop)
                })
                .await?
        })
    }
}

#[cfg(feature = "mysql")]
impl<M> Migrations<crate::MySql> for DieselMigrations<M>
where
    M: MigrationSource<diesel::mysql::Mysql> + Send + Sync + 'static,
{
    fn run(self: Arc<Self>, client: crate::MySqlPool) -> BoxFuture<'static, Result<(), BoxError>> {
        Box::pin(async move {
            let given = Given::current()?;
            let conn = client.get().await?;
            given
                .run(move || {
                    let mut conn = Migrating::<Object<diesel_async::AsyncMysqlConnection>>::from(conn);
                    conn.run_pending_migrations(Shared(self)).map(drop)
                })
                .await?
        })
    }
}

/// The wrapper's queries go through the connection's own `Given`, a second blocking-pool task that
/// the migration's thread waits on.
#[cfg(feature = "sqlite")]
impl<M> Migrations<crate::Sqlite> for DieselMigrations<M>
where
    M: MigrationSource<diesel::sqlite::Sqlite> + Send + Sync + 'static,
{
    fn run(self: Arc<Self>, client: crate::SqlitePool) -> BoxFuture<'static, Result<(), BoxError>> {
        type Conn = diesel_async::sync_connection_wrapper::SyncConnectionWrapper<diesel::SqliteConnection, Given>;
        Box::pin(async move {
            let given = Given::current()?;
            let conn = client.get().await?;
            given
                .run(move || {
                    let mut conn = Migrating::<Object<Conn>>::from(conn);
                    conn.run_pending_migrations(Shared(self)).map(drop)
                })
                .await?
        })
    }
}

#[cfg(all(test, any(feature = "postgres", feature = "mysql", feature = "sqlite")))]
mod tests {
    use tokio::runtime::{Builder, Handle, Runtime as TokioRuntime};
    use ulo_runtime_tokio::Tokio;

    use super::*;

    /// The `BlockOn` a connection wrapper type blocks with.
    trait BlocksWith {
        type BlockOn: BlockOn;
    }

    impl<C, B: BlockOn> BlocksWith for AsyncConnectionWrapper<C, B> {
        type BlockOn = B;
    }

    fn current_thread() -> TokioRuntime {
        Builder::new_current_thread().enable_all().build().expect("a runtime")
    }

    /// On the migrations' thread a decoy runtime is entered while the wrapper takes its `BlockOn`,
    /// where a lookup from the thread would find it. The future the wrapper then blocks on is
    /// polled under the runtime the call was given, and the decoy is never used.
    #[test]
    fn the_migrations_never_block_on_a_runtime_entered_on_their_thread() {
        let given = current_thread();
        let decoy = current_thread();
        let entered = decoy.handle().clone();
        let runtime: Arc<dyn ulo::Runtime> = Arc::new(Tokio::from_handle(given.handle().clone()));
        let polled_under = given.block_on(ulo_db::scoped(runtime, async move {
            let run = Given::current().expect("a given runtime").run(move || {
                let blocker = {
                    let _decoy = entered.enter();
                    <<Migrating<()> as BlocksWith>::BlockOn as BlockOn>::get_runtime()
                };
                blocker.block_on(async { Handle::current().id() })
            });
            run.await.expect("the blocking task ran")
        }));
        assert_ne!(polled_under, decoy.handle().id(), "the future was polled under the decoy");
        assert_eq!(polled_under, given.handle().id(), "the future was polled under a runtime other than the given one");
    }
}
