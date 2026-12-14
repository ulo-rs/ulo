//! The stores and the blocking-work value they share.

#[cfg(feature = "sqlite")]
use std::error::Error;
#[cfg(feature = "sqlite")]
use std::future::Future;
#[cfg(feature = "sqlite")]
use std::pin::Pin;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use std::sync::Arc;
#[cfg(feature = "sqlite")]
use std::sync::{Condvar, Mutex, PoisonError};
#[cfg(feature = "sqlite")]
use std::task::{Context, Poll};
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use std::time::Duration;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use deadpool::managed::Manager;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use diesel_async::pooled_connection::AsyncDieselConnectionManager;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use diesel_async::pooled_connection::deadpool::Pool;
#[cfg(feature = "sqlite")]
use diesel_async::sync_connection_wrapper::SpawnBlocking;
#[cfg(feature = "sqlite")]
use tokio::runtime::RuntimeFlavor;
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use ulo::{BoxError, BoxFuture, Permanent, Runtime, TaskEnd, spawn_blocking_with};
#[cfg(feature = "sqlite")]
use ulo::ValueHandle;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
use crate::options::DieselOptions;

/// The blocking-work runner inside `SqlitePool`'s connection type. Public only because that type
/// names it; it has no constructor outside this crate.
//
// A `SpawnBlocking` over the app's runtime, the one `ulo-db` hands every store call through
// `ulo_db::given_runtime`: `spawn_blocking` is the runtime's own. No work goes to a runtime
// looked up from the thread.
//
// `create` reads the runtime once, inside its own future. Each SQLite connection is established
// through `Given::spawn_blocking` in `custom_setup` and wrapped with
// `SyncConnectionWrapper::with_runtime` and a `Given` over a clone of that runtime, so neither
// `SyncConnectionWrapper::new` nor `establish`, the two callers of `get_runtime`, is reached. The
// migrations and the SQLite sidecar lock read it the same way inside the task `ulo-db` runs them
// in.
#[doc(hidden)]
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
#[derive(Clone)]
pub struct Given {
    pub(crate) runtime: Arc<dyn Runtime>,
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
impl Given {
    /// The app's runtime, as `ulo-db` gives it to the store call being polled: `create`, the
    /// ping, `close`, the migration lock and the migrations. Anywhere else it is a permanent
    /// error, where diesel-async's default would build a runtime of its own.
    pub(crate) fn current() -> Result<Given, BoxError> {
        match ulo_db::given_runtime() {
            Some(runtime) => Ok(Given { runtime }),
            None => Err(Permanent::new("the diesel store ran outside the runtime the app was given").into()),
        }
    }

    /// Runs `task` on the app's runtime's blocking pool. Dropping the future detaches the task,
    /// which runs to its end: a blocking-pool thread cannot be stopped, and waiting for it would
    /// hold up whichever thread dropped the future.
    pub(crate) fn run<R: Send + 'static>(
        &self,
        task: impl FnOnce() -> R + Send + 'static,
    ) -> BoxFuture<'static, Result<R, BoxError>> {
        let join = spawn_blocking_with(&*self.runtime, task);
        Box::pin(async move { join.await.map_err(|end| BoxError::from(BlockingEnded(end))) })
    }
}

/// How a blocking task ended when it did not answer a value.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
#[derive(Debug)]
struct BlockingEnded(TaskEnd);

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
impl std::fmt::Display for BlockingEnded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            TaskEnd::Panicked(message) => write!(f, "the blocking task panicked: {message}"),
            _ => f.write_str("the blocking task did not run to its end"),
        }
    }
}

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
impl std::error::Error for BlockingEnded {}

#[cfg(feature = "sqlite")]
impl SpawnBlocking for Given {
    fn spawn_blocking<'a, R>(
        &mut self,
        task: impl FnOnce() -> R + Send + 'static,
    ) -> BoxFuture<'a, Result<R, Box<dyn Error + Send + Sync + 'static>>>
    where
        R: Send + 'static,
    {
        let ended = Arc::new(Ended::default());
        let signal = Signal(Arc::clone(&ended));
        let join = spawn_blocking_with(&*self.runtime, move || {
            let _signal = signal;
            task()
        });
        Box::pin(Joined { join, ended })
    }

    /// Required by the trait and reached only by `SyncConnectionWrapper::new` and `establish`,
    /// which the store's pool calls neither of. Called inside one of the store's own calls it
    /// answers the app's runtime; anywhere else it panics, because it looks no runtime up from the
    /// thread and builds none.
    fn get_runtime() -> Self {
        match Given::current() {
            Ok(given) => given,
            Err(_) => panic!("ulo_db_diesel::Given was built outside a call the app's runtime was given to"),
        }
    }
}

/// Whether a blocking task has ended, and a wait for it.
#[cfg(feature = "sqlite")]
#[derive(Default)]
struct Ended {
    over: Mutex<bool>,
    changed: Condvar,
}

#[cfg(feature = "sqlite")]
impl Ended {
    fn is_over(&self) -> bool {
        *self.over.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait(&self) {
        let mut over = self.over.lock().unwrap_or_else(PoisonError::into_inner);
        while !*over {
            over = self.changed.wait(over).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Marks its task over when dropped: after the closure ran, or with the closure when a runtime
/// that has shut down drops it unrun, so a waiter is never left on work that cannot start.
#[cfg(feature = "sqlite")]
struct Signal(Arc<Ended>);

#[cfg(feature = "sqlite")]
impl Drop for Signal {
    fn drop(&mut self) {
        *self.0.over.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.0.changed.notify_all();
    }
}

/// A blocking-pool task that, dropped before it ends, waits for it on a multi-thread runtime, as
/// diesel-async's own tokio `SpawnBlocking` does. The task holds a clone of the connection's
/// `Arc<Mutex<_>>`, and a connection back in the pool while that clone lives makes the pool's
/// recycle check, which needs the connection unshared, panic. `block_in_place` hands the worker's
/// other tasks to another thread for the wait. A current-thread runtime has no other thread, and
/// `block_in_place` panics there, so on one the task is left to end by itself and that window
/// stays open.
#[cfg(feature = "sqlite")]
struct Joined<R> {
    join: ValueHandle<R>,
    ended: Arc<Ended>,
}

#[cfg(feature = "sqlite")]
impl<R> Future for Joined<R> {
    type Output = Result<R, BoxError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.join).poll(cx).map_err(|end| BoxError::from(BlockingEnded(end)))
    }
}

#[cfg(feature = "sqlite")]
impl<R> Drop for Joined<R> {
    fn drop(&mut self) {
        if self.ended.is_over() {
            return;
        }
        // Which thread is dropping decides how it may wait, so this reads the thread's own runtime
        // context and says nothing about where the task runs.
        match tokio::runtime::Handle::try_current().map(|current| current.runtime_flavor()) {
            Err(_) => self.ended.wait(),
            Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(|| self.ended.wait()),
            Ok(_) => {}
        }
    }
}

/// deadpool's builder over `manager` with the options' size and wait. A wait bound needs deadpool's
/// tokio timer; without one the pool takes no runtime.
#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
fn build_pool<C>(manager: AsyncDieselConnectionManager<C>, o: &DieselOptions) -> Result<Pool<C>, BoxError>
where
    AsyncDieselConnectionManager<C>: Manager,
{
    let mut builder = Pool::<C>::builder(manager);
    if let Some(max) = o.max_size {
        builder = builder.max_size(max);
    }
    if let Some(secs) = o.wait_timeout_secs {
        builder = builder.wait_timeout(Some(Duration::from_secs(secs))).runtime(deadpool::Runtime::Tokio1);
    }
    builder.build().map_err(|e| Permanent::new(e).into())
}

#[cfg(feature = "postgres")]
mod postgres {
    use diesel::ConnectionError;
    use diesel::ConnectionResult;
    use diesel_async::pooled_connection::deadpool::Pool;
    use diesel_async::pooled_connection::{AsyncDieselConnectionManager, ManagerConfig};
    use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
    use ulo::{BoxError, BoxFuture, Secret};
    use ulo_config::Problems;
    use ulo_db::{MigrationLock, Store};

    use super::{Given, build_pool};
    use crate::classify::permanent_or_not;
    use crate::lock::{self, DieselLock};
    use crate::options::{self, DieselOptions};

    /// The client [`Postgres`] binds: a deadpool pool of diesel-async's `AsyncPgConnection`.
    pub type PgPool = Pool<AsyncPgConnection>;

    /// The Postgres store; the client is [`PgPool`], configured by
    /// [`DieselOptions`].
    ///
    /// Each connection is established on the given runtime's blocking pool: SCRAM authentication
    /// derives its key inside the connect future and would stall a worker. The first ping is
    /// `SELECT 1`. The migration lock is `pg_advisory_lock` on a session taken from the pool's
    /// manager, not from the pool, so a pool of one still has a connection for the migrator.
    pub struct Postgres;

    impl Store for Postgres {
        const NAME: &'static str = "postgres";
        type Options = DieselOptions;
        type Client = PgPool;
        fn create_connects(_: &DieselOptions) -> bool {
            false
        }

        fn validate(o: &DieselOptions) -> Result<(), Problems> {
            options::validate_postgres(o)
        }

        /// The URL's password component.
        fn secrets(o: &DieselOptions) -> Vec<Secret<String>> {
            options::password_secrets(o.url.expose())
        }

        /// Connects nothing: deadpool's `build` makes no connection. The app's runtime is read
        /// here, once, for the pool's connection setup.
        fn create(o: &DieselOptions) -> BoxFuture<'static, Result<PgPool, BoxError>> {
            let o = o.clone();
            Box::pin(async move {
                let given = Given::current()?;
                let mut config = ManagerConfig::<AsyncPgConnection>::default();
                config.custom_setup = Box::new(move |url| establish(&given, url));
                let manager = AsyncDieselConnectionManager::new_with_config(o.url.expose().clone(), config);
                build_pool(manager, &o)
            })
        }

        fn ping(c: &PgPool) -> BoxFuture<'static, Result<(), BoxError>> {
            let pool = c.clone();
            Box::pin(async move {
                let mut conn = pool.get().await.map_err(|e| permanent_or_not(e.into()))?;
                diesel::sql_query("SELECT 1")
                    .execute(&mut *conn)
                    .await
                    .map(drop)
                    .map_err(|e| permanent_or_not(e.into()))
            })
        }

        /// deadpool's `close` returns at once; a connection still checked out closes when its
        /// holder drops it.
        fn close(c: PgPool) -> BoxFuture<'static, ()> {
            Box::pin(async move { c.close() })
        }
    }

    /// The pool's `custom_setup`: `AsyncPgConnection::establish` driven to completion on the given
    /// runtime's blocking pool. Authentication against a SCRAM server derives a key with 4096
    /// rounds of HMAC-SHA-256 inside the connect future, which in an unoptimised build takes tens
    /// of milliseconds; polled on the runtime's own thread it stalls every other task there. The
    /// connection's driver task is spawned from inside the blocking task, which runs on the app's
    /// runtime's blocking pool, so it lands on the app's runtime.
    fn establish<'a>(given: &Given, url: &'a str) -> BoxFuture<'a, ConnectionResult<AsyncPgConnection>> {
        let given = given.clone();
        let url = url.to_owned();
        Box::pin(async move {
            match given.run(move || futures_executor::block_on(AsyncPgConnection::establish(&url))).await {
                Ok(connected) => connected,
                Err(e) => Err(ConnectionError::BadConnection(e.to_string())),
            }
        })
    }

    impl MigrationLock for Postgres {
        type Guard = DieselLock;

        fn lock(client: &PgPool, bound: std::time::Duration) -> BoxFuture<'static, Result<DieselLock, BoxError>> {
            let client = client.clone();
            Box::pin(async move { lock::postgres::lock(client, bound).await.map_err(crate::classify::lock_error) })
        }

        fn unlock(guard: DieselLock) -> BoxFuture<'static, ()> {
            Box::pin(lock::postgres::unlock(guard))
        }
    }
}

#[cfg(feature = "mysql")]
mod mysql {
    use diesel_async::pooled_connection::AsyncDieselConnectionManager;
    use diesel_async::pooled_connection::deadpool::Pool;
    use diesel_async::{AsyncMysqlConnection, RunQueryDsl};
    use ulo::{BoxError, BoxFuture, Secret};
    use ulo_config::Problems;
    use ulo_db::{MigrationLock, Store};

    use super::build_pool;
    use crate::classify::permanent_or_not;
    use crate::lock::{self, DieselLock};
    use crate::options::{self, DieselOptions};

    /// The client [`MySql`] binds: a deadpool pool of diesel-async's `AsyncMysqlConnection`.
    pub type MySqlPool = Pool<AsyncMysqlConnection>;

    /// The MySQL store; the client is [`MySqlPool`], configured by
    /// [`DieselOptions`].
    ///
    /// The first ping is `SELECT 1`. The migration lock is `GET_LOCK` on a name built from the
    /// selected database, on a session taken from the pool's manager; a URL naming no database
    /// fails `.migrate(..)` as `Permanent`.
    pub struct MySql;

    impl Store for MySql {
        const NAME: &'static str = "mysql";
        type Options = DieselOptions;
        type Client = MySqlPool;
        fn create_connects(_: &DieselOptions) -> bool {
            false
        }

        fn validate(o: &DieselOptions) -> Result<(), Problems> {
            options::validate_mysql(o)
        }

        /// The URL's password component.
        fn secrets(o: &DieselOptions) -> Vec<Secret<String>> {
            options::password_secrets(o.url.expose())
        }

        /// Connects nothing: deadpool's `build` makes no connection.
        fn create(o: &DieselOptions) -> BoxFuture<'static, Result<MySqlPool, BoxError>> {
            let o = o.clone();
            Box::pin(async move {
                let manager = AsyncDieselConnectionManager::<AsyncMysqlConnection>::new(o.url.expose().clone());
                build_pool(manager, &o)
            })
        }

        fn ping(c: &MySqlPool) -> BoxFuture<'static, Result<(), BoxError>> {
            let pool = c.clone();
            Box::pin(async move {
                let mut conn = pool.get().await.map_err(|e| permanent_or_not(e.into()))?;
                diesel::sql_query("SELECT 1")
                    .execute(&mut *conn)
                    .await
                    .map(drop)
                    .map_err(|e| permanent_or_not(e.into()))
            })
        }

        /// deadpool's `close` returns at once; a connection still checked out closes when its
        /// holder drops it.
        fn close(c: MySqlPool) -> BoxFuture<'static, ()> {
            Box::pin(async move { c.close() })
        }
    }

    impl MigrationLock for MySql {
        type Guard = DieselLock;

        fn lock(client: &MySqlPool, bound: std::time::Duration) -> BoxFuture<'static, Result<DieselLock, BoxError>> {
            let client = client.clone();
            Box::pin(async move { lock::mysql::lock(client, bound).await.map_err(crate::classify::lock_error) })
        }

        fn unlock(guard: DieselLock) -> BoxFuture<'static, ()> {
            Box::pin(lock::mysql::unlock(guard))
        }
    }
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use diesel::{Connection, ConnectionError, ConnectionResult, SqliteConnection};
    use diesel_async::RunQueryDsl;
    use diesel_async::pooled_connection::deadpool::Pool;
    use diesel_async::pooled_connection::{AsyncDieselConnectionManager, ManagerConfig};
    use diesel_async::sync_connection_wrapper::{SpawnBlocking, SyncConnectionWrapper};
    use ulo::{BoxError, BoxFuture, Secret};
    use ulo_config::Problems;
    use ulo_db::{MigrationLock, Store};

    use super::{Given, build_pool};
    use crate::classify::permanent_or_not;
    use crate::lock::{self, DieselLock};
    use crate::options::{self, DieselOptions};

    type SqliteConn = SyncConnectionWrapper<SqliteConnection, Given>;

    /// The client [`Sqlite`] binds: a deadpool pool of diesel's `SqliteConnection` inside
    /// diesel-async's `SyncConnectionWrapper`, whose blocking work runs on the given runtime's
    /// blocking pool.
    ///
    /// # Panics
    ///
    /// Connections of this type come from the pool. Establishing one directly, through
    /// `SyncConnectionWrapper::new` or `AsyncConnection::establish` on the wrapper type, panics:
    /// the wrapper has no runtime to read there.
    pub type SqlitePool = Pool<SyncConnectionWrapper<SqliteConnection, Given>>;

    /// The SQLite store; the client is [`SqlitePool`], configured by
    /// [`DieselOptions`].
    ///
    /// Each connection's queries run on the given runtime's blocking pool, and so does `close`,
    /// since closing a SQLite file can checkpoint its write-ahead log. The migration lock is an OS
    /// lock on `<file>.ulo-migrate.lock`, which in-memory and temporary databases skip.
    pub struct Sqlite;

    impl Store for Sqlite {
        const NAME: &'static str = "sqlite";
        type Options = DieselOptions;
        type Client = SqlitePool;
        fn create_connects(_: &DieselOptions) -> bool {
            false
        }

        fn validate(o: &DieselOptions) -> Result<(), Problems> {
            options::validate_sqlite(o)
        }

        /// None: a SQLite location holds no password.
        fn secrets(_: &DieselOptions) -> Vec<Secret<String>> {
            Vec::new()
        }

        /// Connects nothing. The app's runtime is read here, once, and every connection the pool
        /// makes carries a clone of it.
        fn create(o: &DieselOptions) -> BoxFuture<'static, Result<SqlitePool, BoxError>> {
            let o = o.clone();
            Box::pin(async move {
                let given = Given::current()?;
                let mut config = ManagerConfig::<SqliteConn>::default();
                config.custom_setup = Box::new(move |url| establish(&given, url));
                let manager = AsyncDieselConnectionManager::new_with_config(o.url.expose().clone(), config);
                build_pool(manager, &o)
            })
        }

        fn ping(c: &SqlitePool) -> BoxFuture<'static, Result<(), BoxError>> {
            let pool = c.clone();
            Box::pin(async move {
                let mut conn = pool.get().await.map_err(|e| permanent_or_not(e.into()))?;
                diesel::sql_query("SELECT 1")
                    .execute(&mut *conn)
                    .await
                    .map(drop)
                    .map_err(|e| permanent_or_not(e.into()))
            })
        }

        /// `close` drops the idle connections where it is called, and closing a SQLite file can
        /// checkpoint its write-ahead log, so the call runs on the blocking pool.
        fn close(c: SqlitePool) -> BoxFuture<'static, ()> {
            Box::pin(async move {
                match Given::current() {
                    Ok(given) => {
                        if let Err(e) = given.run(move || c.close()).await {
                            tracing::warn!(error = %e, "closing the sqlite pool did not finish");
                        }
                    }
                    Err(_) => c.close(),
                }
            })
        }
    }

    impl MigrationLock for Sqlite {
        type Guard = DieselLock;

        fn lock(client: &SqlitePool, bound: std::time::Duration) -> BoxFuture<'static, Result<DieselLock, BoxError>> {
            let client = client.clone();
            Box::pin(async move { lock::sqlite::lock(client, bound).await.map_err(crate::classify::lock_error) })
        }

        fn unlock(guard: DieselLock) -> BoxFuture<'static, ()> {
            Box::pin(lock::sqlite::unlock(guard))
        }
    }

    /// The pool's `custom_setup`: `SqliteConnection::establish` on the given runtime's blocking
    /// pool, the connection then wrapped with a `Given` of its own.
    fn establish<'a>(given: &Given, url: &'a str) -> BoxFuture<'a, ConnectionResult<SqliteConn>> {
        let mut given = given.clone();
        let url = url.to_owned();
        Box::pin(async move {
            match given.spawn_blocking(move || SqliteConnection::establish(&url)).await {
                Ok(Ok(conn)) => Ok(SyncConnectionWrapper::with_runtime(conn, given)),
                Ok(Err(e)) => Err(e),
                Err(e) => Err(ConnectionError::BadConnection(e.to_string())),
            }
        })
    }
}

#[cfg(feature = "mysql")]
pub use mysql::{MySql, MySqlPool};
#[cfg(feature = "postgres")]
pub use postgres::{PgPool, Postgres};
#[cfg(feature = "sqlite")]
pub use sqlite::{Sqlite, SqlitePool};

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use diesel_async::sync_connection_wrapper::SpawnBlocking;
    use tokio::runtime::{Builder, Handle, Runtime as TokioRuntime};
    use ulo_runtime_tokio::Tokio;

    use super::*;

    fn runtime() -> TokioRuntime {
        Builder::new_multi_thread().worker_threads(1).build().expect("a runtime")
    }

    fn given_of(runtime: &TokioRuntime) -> Arc<dyn Runtime> {
        Arc::new(Tokio::from_handle(runtime.handle().clone()))
    }

    /// The thread's own tokio context is another runtime than the one the call was given. Work
    /// handed to `Given` runs on the given one: a lookup from the thread would pick the other.
    #[test]
    fn blocking_work_runs_on_the_runtime_the_call_was_given_not_the_threads_own() {
        let given = runtime();
        let ambient = runtime();
        let ran_on = ambient.block_on(ulo_db::scoped(given_of(&given), async {
            Given::current().expect("a given runtime").run(|| Handle::current().id()).await.expect("ran")
        }));
        assert_eq!(ran_on, given.handle().id());
        assert_ne!(ran_on, ambient.handle().id());
    }

    #[test]
    fn spawn_blocking_runs_on_the_given_runtime_not_the_threads_own() {
        let given = runtime();
        let ambient = runtime();
        let ran_on = ambient.block_on(ulo_db::scoped(given_of(&given), async {
            let mut taken = <Given as SpawnBlocking>::get_runtime();
            taken.spawn_blocking(|| Handle::current().id()).await.expect("ran")
        }));
        assert_eq!(ran_on, given.handle().id());
    }

    /// An ambient tokio runtime is not a given one.
    #[test]
    #[should_panic(expected = "outside a call the app's runtime was given to")]
    fn get_runtime_in_a_tokio_runtime_the_app_did_not_give_panics() {
        runtime().block_on(async { let _ = <Given as SpawnBlocking>::get_runtime(); });
    }

    #[test]
    #[should_panic(expected = "outside a call the app's runtime was given to")]
    fn get_runtime_outside_a_runtime_panics() {
        let _ = <Given as SpawnBlocking>::get_runtime();
    }

    #[test]
    fn current_outside_a_given_runtime_is_permanent() {
        let error = runtime().block_on(async { Given::current().err().expect("refused") });
        assert!(error.is::<Permanent>(), "{error}");
    }
}
