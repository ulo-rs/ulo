#![warn(missing_docs)]
#![doc = include_str!("../README.md")]
//!
//! ## What the scenarios assert
//!
//! One scenario list, stamped per store by [`conformance_suite!`] from a [`Host`] the store crate
//! implements in its `tests/`, against a real server in a container, or a file for SQLite.
//!
//! A store that lacks a capability, [`Capabilities::lazy_start`], [`Capabilities::migrations`] or
//! [`Capabilities::close`], declares it absent with its reason in [`Host::capabilities`], and the
//! scenarios that need it skip from the declaration, writing the reason to standard error through
//! [`skipped`]. A scenario that cannot apply to a host for any other reason is declared
//! `not_applicable` with its reason in [`conformance_suite!`], which stamps it `#[ignore]` so the
//! report counts it as ignored; run with `--ignored`, it fails. A scenario a store should pass but
//! does not yet is declared `pending`, with the reason and the change that must un-ignore it; it is
//! ignored too, and fails the same way when run.
//!
//! | Scenario | Applies to |
//! | --- | --- |
//! | `a_connecting_create_is_retried_and_stops_on_permanent` | a host whose options make `Store::create_connects` true |
//! | `lazy_readiness_waits_for_the_first_ping` | a host whose options make `Store::create_connects` false and whose module takes `.lazy()` |
//! | `migrations_run_only_on_request`, `migrations_run_once_across_replicas`, `migrations_complete_on_one_thread` | a store offering `.migrate(..)` |
//! | every other | every store |
//!
//! A scenario asserts kinds, reasons and the bounds it waits within. It reads a message's text in
//! two places: every refusal it renders is checked for the absence of [`PASSWORD`], and on a host
//! whose `create` connects, the refusal of `.lazy()` must name the store. None passes on silence: a
//! timeout is the answer only in the scenario about the connect bound.
//!
//! The suite names no runtime: a host's [`Harness`] is its runtime half, as the RPC suite's is. It
//! shares that suite's pieces through `ulo-conformance-support`: [`Budget`] with its `stall`,
//! `block_on_one_thread`, [`startup_failed!`], [`report`], [`relay`] and the `not_applicable`
//! stamping rules. A host short of memory bounds how many scenarios hold a server at once with
//! [`Host::PARALLEL`] or [`PARALLEL_VAR`].
//!
//! ## Running one scenario alone
//!
//! Each scenario is a public `async fn` in [`cases`], generic over the host. A store crate debugging
//! one calls it inside its harness's `block_on`, in place of the stamped test:
//!
//! ```no_run
//! # struct MyHost;
//! # impl ulo_db_conformance::Host for MyHost {
//! #     type Harness = ulo_db_conformance::OnTokio;
//! #     type Store = Fake;
//! #     async fn start() -> Self { unimplemented!() }
//! #     fn options(&self) -> String { unimplemented!() }
//! #     fn unreachable_options(&self) -> String { unimplemented!() }
//! #     fn bad_credentials(&self) -> String { unimplemented!() }
//! #     fn malformed_options(&self, _: &str) -> String { unimplemented!() }
//! #     async fn cut(&self) {}
//! #     async fn restore(&self) {}
//! #     fn lazily(&self, m: ulo_db_conformance::StoreModule<Fake>) -> ulo_db_conformance::StoreModule<Fake> { m }
//! #     fn migrating(&self, m: ulo_db_conformance::StoreModule<Fake>, _: ulo_db_conformance::MigrationProbe) -> ulo_db_conformance::StoreModule<Fake> { m }
//! # }
//! # struct Fake;
//! # impl ulo_db_conformance::Store for Fake {
//! #     const NAME: &'static str = "fake";
//! #     type Options = String;
//! #     type Client = ();
//! #     fn create_connects(_: &String) -> bool { false }
//! #     fn validate(_: &String) -> Result<(), ulo_db::Problems> { Ok(()) }
//! #     fn create(_: &String) -> ulo::BoxFuture<'static, Result<(), ulo::BoxError>> { Box::pin(async { Ok(()) }) }
//! #     fn ping(_: &()) -> ulo::BoxFuture<'static, Result<(), ulo::BoxError>> { Box::pin(async { Ok(()) }) }
//! #     fn close(_: ()) -> ulo::BoxFuture<'static, ()> { Box::pin(async {}) }
//! # }
//! use ulo_db_conformance::{Harness, OnTokio, cases};
//!
//! OnTokio::block_on(cases::health::outage_and_recovery::<MyHost>());
//! ```

use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicUsize, Ordering};

/// What [`Host`]'s signatures name, so a store's crate writes its host with the suite alone.
pub use ulo_db::{Store, StoreModule};

pub mod cases;

#[cfg(feature = "tokio")]
pub use ulo_conformance_support::OnTokio;
pub use ulo_conformance_support::{Budget, Harness, PARALLEL_VAR, Slots, failures_dir, relay, report, skipped, startup_failed};

/// The password the suite asks a host to put in the URLs it plants, so a scenario can assert that no
/// refusal or error prints it.
pub const PASSWORD: &str = "hunter2";

/// What a store offers, read by the scenarios that need it.
///
/// Each capability is held from [`Capabilities::new`] and from `default`, the strict reading, so a
/// host that declares nothing is held to each and a scenario fails where the store cannot keep
/// one. A host declares one absent only through its `without_` setter, which takes the reason, and
/// the `why_not_` accessor answers it: a scenario needing the capability then skips, writing that
/// reason through [`skipped`].
///
/// ```
/// use ulo_db_conformance::Capabilities;
///
/// let declared = Capabilities::new();
/// assert!(declared.lazy_start() && declared.migrations());
/// let redis = declared.without_migrations("Redis has no migrator");
/// assert!(!redis.migrations());
/// assert_eq!(redis.why_not_migrations(), Some("Redis has no migrator"));
/// ```
///
/// The fields are private, so no host declares an absence without its reason:
///
/// ```compile_fail,E0616
/// use ulo_db_conformance::Capabilities;
///
/// let mut capabilities = Capabilities::new();
/// capabilities.migrations = Some("");
/// ```
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    lazy_start: Absent,
    migrations: Absent,
    close: Absent,
}

/// `None` where the store has the capability, and why it has not otherwise.
type Absent = Option<&'static str>;

impl Default for Capabilities {
    fn default() -> Self {
        Capabilities::new()
    }
}

impl Capabilities {
    /// A store holding every capability.
    pub const fn new() -> Self {
        Capabilities { lazy_start: None, migrations: None, close: None }
    }

    /// The host's options take `.lazy()`: `Store::create_connects` answers false for them, and
    /// `lazy_readiness_waits_for_the_first_ping` runs. On a host declared without it whose options
    /// make `create` connect, the scenario asserts the registration's refusal of `.lazy()` instead,
    /// and on any other host declared without it the scenario skips.
    pub const fn lazy_start(&self) -> bool {
        self.lazy_start.is_none()
    }

    /// Declares `.lazy()` absent, with the reason a skip prints: the declaration of a host whose
    /// options make `Store::create_connects` true, since registration refuses `.lazy()` there.
    pub const fn without_lazy_start(self, reason: &'static str) -> Self {
        Capabilities { lazy_start: Some(reason), ..self }
    }

    /// The reason `.lazy()` was declared absent, `None` while it is held.
    pub const fn why_not_lazy_start(&self) -> Option<&'static str> {
        self.lazy_start
    }

    /// The store offers `.migrate(..)`, and the three migration scenarios run.
    pub const fn migrations(&self) -> bool {
        self.migrations.is_none()
    }

    /// Declares `.migrate(..)` absent, with the reason a skip prints: the declaration of a store
    /// with no migrator. The three migration scenarios skip.
    pub const fn without_migrations(self, reason: &'static str) -> Self {
        Capabilities { migrations: Some(reason), ..self }
    }

    /// The reason migrations were declared absent, `None` while they are held.
    pub const fn why_not_migrations(&self) -> Option<&'static str> {
        self.migrations
    }

    /// The store's `close` closes the client, so `a_closed_pool_refuses_queries` runs: a query
    /// through the client after the app's close fails.
    pub const fn close(&self) -> bool {
        self.close.is_none()
    }

    /// Declares a closing `close` absent, with the reason a skip prints: the declaration of a store
    /// whose client has no close, such as a Redis `ConnectionManager`.
    pub const fn without_close(self, reason: &'static str) -> Self {
        Capabilities { close: Some(reason), ..self }
    }

    /// The reason a closing `close` was declared absent, `None` while it is held.
    pub const fn why_not_close(&self) -> Option<&'static str> {
        self.close
    }
}

/// A reader of the migrator's version table, as one replica's client sees it: what a migration
/// hands to [`MigrationProbe::reads_with`].
pub type Reader = Arc<dyn Fn() -> ulo::BoxFuture<'static, usize> + Send + Sync>;

/// What the lock scenario learns about the migrations a host supplies: how many replicas reached
/// them, and how many migrations the server's version table holds once they are done.
///
/// The count is read once, after the replicas have finished, and never by a replica around its own
/// run: two unlocked replicas both reading an empty table before their runs would each count the
/// other's application as theirs. A second application of the migration is caught by the
/// migration itself, which the host writes as a `CREATE TABLE` the server refuses to repeat, so
/// the replica that applied it second fails its start.
///
/// The suite builds one per migration scenario and hands it to [`Host::migrating`], whose
/// migrations call [`reads_with`](Self::reads_with) and then [`rendezvous`](Self::rendezvous)
/// before the store's migrator runs. Clones share their state.
#[derive(Clone, Default)]
pub struct MigrationProbe {
    arrivals: Arc<AtomicUsize>,
    reader: Arc<Mutex<Option<Reader>>>,
}

impl std::fmt::Debug for MigrationProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MigrationProbe").field("arrivals", &self.arrivals.load(Ordering::SeqCst)).finish()
    }
}

impl MigrationProbe {
    /// A probe no replica has reached and no migration has handed a reader.
    pub fn new() -> Self {
        MigrationProbe::default()
    }

    /// Counts a replica as having reached the migrations, and returns how many have, this one
    /// included. [`rendezvous`](Self::rendezvous) calls it, so a host's migrations call it directly
    /// only where they hold the replica in a way of their own; calling both counts a replica twice.
    pub fn arrive(&self) -> usize {
        self.arrivals.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Arrives, then waits until a second replica has, or half a second has passed on `H`'s clock.
    /// A yield, not a sleep, between looks: a polling interval would let the later arrival migrate
    /// alone for its length.
    ///
    /// # Panics
    ///
    /// Where [`Harness::runtime`] panics: for `OnTokio`, on a thread inside no tokio runtime.
    pub async fn rendezvous<H: Harness>(&self) {
        use ulo::Timer;
        self.arrive();
        let waiting = async {
            while self.arrivals.load(Ordering::SeqCst) < 2 {
                let mut yielded = false;
                std::future::poll_fn(|cx| {
                    if std::mem::replace(&mut yielded, true) {
                        return std::task::Poll::Ready(());
                    }
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                })
                .await;
            }
        };
        let deadline = H::runtime().sleep(std::time::Duration::from_millis(500));
        futures_util::pin_mut!(waiting, deadline);
        futures_util::future::select(waiting, deadline).await;
    }

    /// Called by the host's migrations with a reader of the version table through the replica's
    /// own client; the latest replaces the earlier. A migration scenario fails, naming this method,
    /// when no migration called it.
    ///
    /// The [`Reader`] answers how many rows the table holds, zero where it does not exist yet:
    ///
    /// ```
    /// use std::sync::Arc;
    /// use ulo_db_conformance::{Harness, MigrationProbe, OnTokio, Reader};
    ///
    /// let probe = MigrationProbe::new();
    /// let reader: Reader = Arc::new(|| -> ulo::BoxFuture<'static, usize> { Box::pin(async { 1 }) });
    /// probe.reads_with(reader);
    /// assert_eq!(OnTokio::block_on(probe.applied()), 1);
    /// ```
    pub fn reads_with(&self, reader: Reader) {
        *self.reader.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reader);
    }

    /// Whether a migration has handed over a reader through [`reads_with`](Self::reads_with).
    pub(crate) fn has_reader(&self) -> bool {
        self.reader.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_some()
    }

    /// The rows the version table holds now, zero while no replica has reached the migrations or
    /// the table does not exist.
    pub async fn applied(&self) -> usize {
        let reader = self.reader.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
        match reader {
            Some(reader) => reader().await,
            None => 0,
        }
    }
}

/// One store's environment for the suite: a server in a container, or for SQLite a file.
///
/// A store crate implements it once, in its own `tests/conformance.rs`, and hands the type to
/// [`conformance_suite!`]. Each scenario calls [`start`](Self::start) once, reads options and
/// capabilities from the environment it answers, calls [`cut`](Self::cut) and
/// [`restore`](Self::restore) only in the scenarios about an outage, and drops the environment when
/// it returns. `start`, `cut` and `restore` run unbounded: one that never returns hangs its
/// scenario. The README's first run implements it over an in-memory store.
///
/// A scenario may call the options methods more than once and in any order. The lazy scenario and
/// the one for a `create` that connects read [`options`](Self::options) after [`cut`](Self::cut), so
/// the options name an address that stays valid through an outage, a relay that keeps listening, and
/// not one the cut removes. A scenario that cuts calls [`restore`](Self::restore) before it returns;
/// one that fails first drops the environment still cut.
pub trait Host: Sized + Send + Sync + 'static {
    /// The runtime the scenarios run on: `OnTokio`, behind the `tokio` feature.
    type Harness: Harness;

    /// The store under test, whose `Options` every options method answers.
    type Store: Store;

    /// How many scenarios hold an environment at once; `None`, the default, leaves the scenarios to
    /// libtest's parallelism. [`PARALLEL_VAR`] bounds it further on one host.
    const PARALLEL: Option<NonZeroUsize> = None;

    /// Starts the environment for one scenario, so no state leaks between scenarios: a fresh
    /// container, or a fresh file. A container reached at a published port starts through
    /// [`relay::unshadowed`], and a start that fails does so through [`startup_failed!`].
    fn start() -> impl Future<Output = Self> + Send;

    /// Options that reach the server, through a relay the host cuts for the outage scenarios.
    fn options(&self) -> <Self::Store as Store>::Options;

    /// Options naming a host nothing answers at, whose connection attempts fail as unreachable and
    /// not as refused credentials. Each attempt ends within about a second, through the driver's own
    /// connect or acquire timeout where it has one: the scenario bounds the connect at three seconds
    /// and fails when fewer than two attempts fit, so a driver waiting out the operating system's
    /// connect timeout fails it.
    fn unreachable_options(&self) -> <Self::Store as Store>::Options;

    /// Options that reach the server with credentials it refuses, [`PASSWORD`] as the refused
    /// password, so a scenario can assert that the refusal does not print it.
    fn bad_credentials(&self) -> <Self::Store as Store>::Options;

    /// Options the store's `validate` refuses, with `password` as the URL's password.
    fn malformed_options(&self, password: &str) -> <Self::Store as Store>::Options;

    /// Begins the outage: the connections open through [`options`](Self::options) close, and every
    /// new one fails, until [`restore`](Self::restore). `Relay::cut_for` with an outage longer than
    /// any scenario does both.
    fn cut(&self) -> impl Future<Output = ()> + Send;

    /// Ends the outage: connections through [`options`](Self::options) succeed again from when it
    /// returns.
    fn restore(&self) -> impl Future<Output = ()> + Send;

    /// `module.lazy()`, or `module` unchanged for a store whose options make `create` connect, which
    /// refuses `.lazy()` at registration; that host declares its capabilities without `lazy_start`.
    fn lazily(&self, module: StoreModule<Self::Store>) -> StoreModule<Self::Store>;

    /// `module.migrate(..)` with one migration, a plain `CREATE TABLE`, for the three migration
    /// scenarios. Each run hands `run` a reader of the version table through
    /// [`MigrationProbe::reads_with`] and waits at [`MigrationProbe::rendezvous`], then calls the
    /// store's migrator. A store without a migrator returns `module` unchanged.
    ///
    /// Every call answers the same migrations, so two apps given them against one server race to
    /// apply one set.
    fn migrating(&self, module: StoreModule<Self::Store>, run: MigrationProbe) -> StoreModule<Self::Store>;

    /// What the store offers; every capability is held unless the host declares it absent with
    /// its reason.
    fn capabilities(&self) -> Capabilities {
        Capabilities::new()
    }

    /// How long this environment takes, which a slow server raises.
    fn budget(&self) -> Budget {
        Budget::default()
    }
}

/// Stamps every scenario as a `#[test]` for the host type `$host`, each running its scenario through
/// the host's [`Harness::block_on`].
///
/// Invoked once, at the top level of a store crate's `tests/conformance.rs`, in one of three forms:
/// `conformance_suite!(MyHost)`, `conformance_suite!(MyHost; not_applicable { .. })`, or
/// `conformance_suite!(MyHost; not_applicable { .. }; pending { .. })`. Each stamped test first
/// waits for a slot where [`Host::PARALLEL`] or [`PARALLEL_VAR`] bounds the suite, and holds it
/// until its scenario returns. The macro also defines a `static` and items named
/// `__ulo_db_conformance_*` in the invoking module, so a second invocation there fails to compile.
///
/// The tests are named after the scenarios, which are not always the names of their functions:
///
/// | Test | Scenario |
/// | --- | --- |
/// | `malformed_url_is_refused` | [`wire::malformed_url_is_refused`](crate::cases::wire::malformed_url_is_refused) |
/// | `unreachable_database_fails_at_the_bound` | [`connect::unreachable_fails_at_the_bound`](crate::cases::connect::unreachable_fails_at_the_bound) |
/// | `bad_credentials_fail_at_once` | [`connect::bad_credentials_are_permanent`](crate::cases::connect::bad_credentials_are_permanent) |
/// | `a_connecting_create_is_retried_and_stops_on_permanent` | [`connect::create_loop`](crate::cases::connect::create_loop) |
/// | `lazy_readiness_waits_for_the_first_ping` | [`lazy::waits_for_the_first_ping`](crate::cases::lazy::waits_for_the_first_ping) |
/// | `health_goes_down_in_an_outage_and_recovers` | [`health::outage_and_recovery`](crate::cases::health::outage_and_recovery) |
/// | `pool_closes_after_the_drain` | [`close::after_the_drain`](crate::cases::close::after_the_drain) |
/// | `a_closed_pool_refuses_queries` | [`close::refuses_queries_after_close`](crate::cases::close::refuses_queries_after_close) |
/// | `connecting_does_not_stall_the_thread` | [`stall::connecting_does_not_stall_the_thread`](crate::cases::stall::connecting_does_not_stall_the_thread), on one thread |
/// | `unsupported_runtime_is_refused` | [`runtime::unsupported_runtime_is_refused`](crate::cases::runtime::unsupported_runtime_is_refused) |
/// | `two_keyed_instances_stay_separate` | [`keyed::two_instances`](crate::cases::keyed::two_instances) |
/// | `migrations_run_only_on_request` | [`migrate::only_on_request`](crate::cases::migrate::only_on_request) |
/// | `migrations_run_once_across_replicas` | [`migrate::once_across_replicas`](crate::cases::migrate::once_across_replicas) |
/// | `migrations_complete_on_one_thread` | [`migrate::on_one_thread`](crate::cases::migrate::on_one_thread), its app on one thread |
///
/// "On one thread" marks the scenario run through [`Harness::block_on_one_thread`], and "its app on
/// one thread" the scenario that runs its app through it on a thread of its own.
///
/// A scenario that cannot apply to a store for a reason no [`Capabilities`] entry names is
/// declared with its reason, and stamped `#[ignore = "<reason>"]`, so the report prints the reason
/// as written:
///
/// ```ignore
/// # // reason: names a host type defined in the store crate's own tests/conformance.rs
/// ulo_db_conformance::conformance_suite!(RedisHost; not_applicable {
///     a_connecting_create_is_retried_and_stops_on_permanent: "`create` connects nothing; `.ready` is the retry loop",
/// });
/// ```
///
/// A scenario a store should pass and does not yet is declared `pending`, with the reason and the
/// change that must remove the line; it is stamped `#[ignore = "<reason>"]` (`not_applicable` is
/// for a scenario that cannot apply, not for a defect), and run with `--ignored` it fails until
/// the store is fixed:
///
/// ```ignore
/// # // reason: names a host type defined in the store crate's own tests/conformance.rs
/// ulo_db_conformance::conformance_suite!(MongoHost; not_applicable {}; pending {
///     unreachable_database_fails_at_the_bound: "pending the lazy-connect change, which must un-ignore this",
/// });
/// ```
///
/// A declared name that is no scenario fails to compile, and so does a name declared twice,
/// whether in one list or in both:
///
/// ```compile_fail,E0428
/// # struct MongoHost;
/// ulo_db_conformance::conformance_suite!(MongoHost; not_applicable {
///     unreachable_database_fails_at_the_bound: "the store connects nothing at `create`",
/// }; pending {
///     unreachable_database_fails_at_the_bound: "pending the lazy-connect change",
/// });
/// ```
///
/// ```compile_fail,E0428
/// # struct MongoHost;
/// ulo_db_conformance::conformance_suite!(MongoHost; not_applicable {
///     unreachable_database_fails_at_the_bound: "the store connects nothing at `create`",
///     unreachable_database_fails_at_the_bound: "a second reason for the same scenario",
/// });
/// ```
#[macro_export]
macro_rules! conformance_suite {
    ($host:ty $(,)?) => {
        $crate::conformance_suite!($host; not_applicable {}; pending {});
    };
    ($host:ty; not_applicable { $($skip:ident : $why:literal),* $(,)? } $(,)?) => {
        $crate::conformance_suite!($host; not_applicable { $($skip : $why),* }; pending {});
    };
    ($host:ty; not_applicable { $($skip:ident : $why:literal),* $(,)? }; pending { $($wait:ident : $because:literal),* $(,)? } $(,)?) => {
        $crate::conformance_suite!(@stamper [$] $host; [$($skip : $why),*] [$($wait : $because),*]);
    };
    (@stamper [$d:tt] $host:ty; [$($skip:ident : $why:literal),*] [$($wait:ident : $because:literal),*]) => {
        macro_rules! __ulo_db_conformance_stamp {
            $(
                ($skip, $d($d test:tt)*) => {
                    #[test]
                    // A literal: libtest prints an `ignore` reason only when it is one, and drops
                    // a `concat!`'s.
                    #[ignore = $why]
                    $d($d test)*
                };
            )*
            $(
                ($wait, $d($d test:tt)*) => {
                    #[test]
                    #[ignore = $because]
                    $d($d test)*
                };
            )*
            ($d other:ident, $d($d test:tt)*) => {
                #[test]
                $d($d test)*
            };
        }
        // A declared name that is no scenario names no constant in `__ulo_db_conformance_scenarios`,
        // a test build or any other: the stamped functions exist in a test build alone, and a
        // doctest is none.
        $(const _: () = __ulo_db_conformance_scenarios::$skip;)*
        $(const _: () = __ulo_db_conformance_scenarios::$wait;)*
        // A name declared twice, in one list or in both, is defined twice here (E0428). The
        // stamper would match the first declaration alone and drop the second's reason.
        #[allow(dead_code, non_upper_case_globals)]
        mod __ulo_db_conformance_declared {
            $(pub(super) const $skip: () = ();)*
            $(pub(super) const $wait: () = ();)*
        }
        $crate::conformance_suite!(@cases $host;
            malformed_url_is_refused => wire::malformed_url_is_refused,
            unreachable_database_fails_at_the_bound => connect::unreachable_fails_at_the_bound,
            bad_credentials_fail_at_once => connect::bad_credentials_are_permanent,
            a_connecting_create_is_retried_and_stops_on_permanent => connect::create_loop,
            lazy_readiness_waits_for_the_first_ping => lazy::waits_for_the_first_ping,
            health_goes_down_in_an_outage_and_recovers => health::outage_and_recovery,
            pool_closes_after_the_drain => close::after_the_drain,
            a_closed_pool_refuses_queries => close::refuses_queries_after_close,
            connecting_does_not_stall_the_thread => stall::connecting_does_not_stall_the_thread [block_on_one_thread],
            unsupported_runtime_is_refused => runtime::unsupported_runtime_is_refused,
            two_keyed_instances_stay_separate => keyed::two_instances,
            migrations_run_only_on_request => migrate::only_on_request,
            migrations_run_once_across_replicas => migrate::once_across_replicas,
            migrations_complete_on_one_thread => migrate::on_one_thread,
        );
    };
    (@cases $host:ty; $($name:ident => $module:ident :: $case:ident $([$runner:ident])?),* $(,)?) => {
        static __ULO_DB_CONFORMANCE_SLOTS: $crate::Slots = $crate::Slots::new();
        #[allow(dead_code, non_upper_case_globals)]
        mod __ulo_db_conformance_scenarios {
            $(pub(super) const $name: () = ();)*
        }
        $(
            __ulo_db_conformance_stamp!($name, fn $name() {
                let _slot = __ULO_DB_CONFORMANCE_SLOTS.hold(<$host as $crate::Host>::PARALLEL);
                $crate::conformance_suite!(@run $host, $crate::cases::$module::$case::<$host>() $(, $runner)?);
            });
        )*
    };
    // A case runs through `Harness::block_on` unless its entry names another runner.
    (@run $host:ty, $case:expr) => {
        $crate::conformance_suite!(@run $host, $case, block_on)
    };
    (@run $host:ty, $case:expr, $runner:ident) => {
        <<$host as $crate::Host>::Harness as $crate::Harness>::$runner($case)
    };
}
