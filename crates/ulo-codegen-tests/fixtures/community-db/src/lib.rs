//! A database store as a crate outside the `ulo` workspace writes one: [`Store`] and
//! [`MigrationLock`] from `ulo-db`'s public surface over an in-process database, so the store runs
//! the database conformance suite with no server to start.
//!
//! [`Database`] is the server: it listens at an address of its own, takes one password, and can be
//! cut and restored. A [`Memdb`] client reaches it through the options' URL,
//! `memdb://user:password@<address>`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use ulo::{BoxError, BoxFuture, Permanent, Secret};
use ulo_db::{MigrationLock, Problems, Store};

type Registry = Mutex<HashMap<u64, Arc<Listener>>>;

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(Registry::default)
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Listener {
    password: String,
    up: AtomicBool,
    lock: Arc<AsyncMutex<()>>,
    versions: Mutex<Vec<String>>,
}

/// A running database, listening at [`address`](Database::address) until dropped.
pub struct Database {
    address: u64,
}

impl Database {
    /// Starts a database that accepts `password` and nothing else.
    pub fn start(password: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let address = NEXT.fetch_add(1, Ordering::SeqCst);
        let listener = Listener {
            password: password.to_owned(),
            up: AtomicBool::new(true),
            lock: Arc::new(AsyncMutex::new(())),
            versions: Mutex::new(Vec::new()),
        };
        locked(registry()).insert(address, Arc::new(listener));
        Database { address }
    }

    /// The number the database is reached at, the part after `@` in its URL: an index into an
    /// in-process registry, not a socket address.
    pub fn address(&self) -> u64 {
        self.address
    }

    /// The options reaching this database with `password`.
    pub fn options(&self, password: &str) -> MemdbOptions {
        MemdbOptions::new(format!("memdb://app:{password}@{}", self.address))
    }

    /// Refuses every connection and drops the ones open until [`restore`](Database::restore).
    pub fn cut(&self) {
        self.listener().up.store(false, Ordering::SeqCst);
    }

    /// Accepts connections again after [`cut`](Database::cut); clients made before the cut work
    /// again.
    pub fn restore(&self) {
        self.listener().up.store(true, Ordering::SeqCst);
    }

    fn listener(&self) -> Arc<Listener> {
        locked(registry()).get(&self.address).cloned().expect("a database lives until it is dropped")
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        locked(registry()).remove(&self.address);
    }
}

/// How a client reaches a database.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
pub struct MemdbOptions {
    url: Secret<String>,
}

impl MemdbOptions {
    /// Options naming the database at `url`, `memdb://<user>:<password>@<address>`. A malformed URL
    /// is refused by [`Store::validate`], not here.
    pub fn new(url: impl Into<String>) -> Self {
        MemdbOptions { url: Secret::new(url.into()) }
    }
}

/// The address and password a URL names, or what is wrong with it. The message names no part of
/// the URL, whose password the error would otherwise carry into a log.
fn parse(url: &str) -> Result<(u64, String), &'static str> {
    let rest = url.strip_prefix("memdb://").ok_or("not a `memdb://` URL")?;
    let (credentials, address) = rest.split_once('@').ok_or("no `user:password@` before the address")?;
    let (_, password) = credentials.split_once(':').ok_or("no password after the user")?;
    let address = address.parse().map_err(|_| "the address is not a number")?;
    Ok((address, password.to_owned()))
}

/// One connection to a database, shared by clone. Closing it closes every clone.
#[derive(Clone)]
pub struct Client {
    address: u64,
    password: String,
    open: Arc<AtomicBool>,
}

impl Client {
    fn reach(&self) -> Result<Arc<Listener>, BoxError> {
        if !self.open.load(Ordering::SeqCst) {
            return Err("the client is closed".into());
        }
        let listener = locked(registry()).get(&self.address).cloned().ok_or("nothing listens at the address")?;
        if !listener.up.load(Ordering::SeqCst) {
            return Err("the connection was reset".into());
        }
        if listener.password != self.password {
            return Err(Permanent::new(std::io::Error::other("password authentication failed")).into());
        }
        Ok(listener)
    }

    /// Records `version` in the database's version table, failing when the table has it already,
    /// as a `CREATE TABLE` the server refuses to repeat does.
    pub fn apply(&self, version: &str) -> Result<(), BoxError> {
        let listener = self.reach()?;
        let mut versions = locked(&listener.versions);
        if versions.iter().any(|applied| applied == version) {
            return Err(format!("migration `{version}` is applied already").into());
        }
        versions.push(version.to_owned());
        Ok(())
    }

    /// How many versions the table holds.
    pub fn applied(&self) -> Result<usize, BoxError> {
        Ok(locked(&self.reach()?.versions).len())
    }
}

/// The store: a lazy `create`, so an app starts whether or not the database answers.
pub struct Memdb;

impl Store for Memdb {
    const NAME: &'static str = "memdb";
    type Options = MemdbOptions;
    type Client = Client;

    fn create_connects(_: &MemdbOptions) -> bool {
        false
    }

    fn validate(o: &MemdbOptions) -> Result<(), Problems> {
        let mut problems = Problems::new();
        if let Err(why) = parse(o.url.expose()) {
            problems.at("url", why);
        }
        problems.into_result()
    }

    fn secrets(o: &MemdbOptions) -> Vec<Secret<String>> {
        match parse(o.url.expose()) {
            Ok((_, password)) => vec![Secret::new(password)],
            Err(_) => Vec::new(),
        }
    }

    fn create(o: &MemdbOptions) -> BoxFuture<'static, Result<Client, BoxError>> {
        let parsed = parse(o.url.expose());
        Box::pin(async move {
            let (address, password) = parsed?;
            Ok(Client { address, password, open: Arc::new(AtomicBool::new(true)) })
        })
    }

    fn ping(c: &Client) -> BoxFuture<'static, Result<(), BoxError>> {
        let reached = c.reach().map(drop);
        Box::pin(async move { reached })
    }

    fn close(c: Client) -> BoxFuture<'static, ()> {
        c.open.store(false, Ordering::SeqCst);
        Box::pin(async {})
    }
}

/// The lock is a mutex the clients of one database share. `lock` waits without limit: it ignores
/// `bound`, where a store run by more than one process answers `LockTimedOut` when it runs out.
impl MigrationLock for Memdb {
    type Guard = OwnedMutexGuard<()>;

    fn lock(client: &Client, _bound: Duration) -> BoxFuture<'static, Result<Self::Guard, BoxError>> {
        let reached = client.reach();
        Box::pin(async move { Ok(reached?.lock.clone().lock_owned().await) })
    }

    fn unlock(guard: Self::Guard) -> BoxFuture<'static, ()> {
        drop(guard);
        Box::pin(async {})
    }
}
