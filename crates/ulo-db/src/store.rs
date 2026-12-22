use std::hash::Hash;

use serde::de::DeserializeOwned;
use ulo::{BoxError, BoxFuture, Secret};
use ulo_config::Problems;

/// What a driver crate supplies so [`StoreModule`](crate::StoreModule) can connect, check and close
/// its client. No macro is involved: the store is a unit type, every method an associated
/// function, and `StoreModule<S>` calls them at the phases the crate documentation lists.
///
/// Every fallible method returns a [`BoxError`]. A store marks an error permanent, so no further
/// attempt is made, by returning `Err(`[`Permanent::new(e)`](ulo::Permanent::new)`.into())` from
/// [`ping`](Self::ping), or from [`create`](Self::create) when
/// [`create_connects`](Self::create_connects) answers true. Any other error is retried under the
/// module's bound, so an error the store cannot classify costs the whole of `connect_within`
/// before the start fails.
///
/// Every future is run on the app's runtime through `spawn_with`, after the module has checked
/// that the runtime is tokio's, inside a task that is aborted when the module's bound drops it.
/// While one of them is polled, [`given_runtime`](crate::given_runtime) answers that runtime, so a
/// store that needs to run work on it reads it there and never asks the thread which runtime it is
/// on.
///
/// ```
/// use ulo::{BoxError, BoxFuture, Permanent};
/// use ulo_db::{Problems, Store, StoreModule};
///
/// #[derive(Clone)]
/// pub struct Client {
///     url: String,
/// }
///
/// pub struct Memory;
///
/// impl Store for Memory {
///     const NAME: &'static str = "memory";
///     type Options = String;
///     type Client = Client;
///
///     fn create_connects(_: &String) -> bool {
///         false
///     }
///
///     fn validate(url: &String) -> Result<(), Problems> {
///         let mut problems = Problems::new();
///         if !url.starts_with("memory://") {
///             // Written from the category, never from the URL.
///             problems.at("", "expected a URL starting with `memory://`");
///         }
///         problems.into_result()
///     }
///
///     fn create(url: &String) -> BoxFuture<'static, Result<Client, BoxError>> {
///         let url = url.clone();
///         Box::pin(async move { Ok(Client { url }) })
///     }
///
///     fn ping(client: &Client) -> BoxFuture<'static, Result<(), BoxError>> {
///         let reachable = !client.url.is_empty();
///         Box::pin(async move {
///             if reachable { Ok(()) } else { Err(Permanent::new("no address to reach").into()) }
///         })
///     }
///
///     fn close(_: Client) -> BoxFuture<'static, ()> {
///         Box::pin(async {})
///     }
/// }
///
/// let module = StoreModule::<Memory>::from_options("memory://local".to_owned());
/// # drop(module);
/// ```
pub trait Store: Send + Sync + 'static {
    /// `"postgres"`, `"mongodb"`: the health check's name, and the store's name in every message
    /// and log line the module writes.
    const NAME: &'static str;

    /// What the store is configured with, read from a configuration section by
    /// [`StoreModule::from_config`](crate::StoreModule::from_config) or given whole to
    /// [`from_options`](crate::StoreModule::from_options). The module's identity is by value, so
    /// equal options are one module. A URL with a password is held as a
    /// [`Secret`], so the section read registers it and `Debug` redacts it.
    type Options: DeserializeOwned + Clone + Eq + Hash + Send + Sync;

    /// The library's own pool or client, bound bare so a consumer writes `Dep<sqlx::PgPool>`.
    type Client: Clone + Send + Sync + 'static;

    /// True when `create` cannot build the client for `o` without connecting or resolving a name
    /// over the network. `ulo-db` then retries `create` in a loop of its own under `connect_within`,
    /// and `.lazy()` on that module is refused at registration. A store answers from its nature,
    /// the same for every `o`, unless the options decide it: MongoDB's `mongodb+srv://` URI
    /// resolves DNS in `create` and a plain `mongodb://` URI does not.
    fn create_connects(o: &Self::Options) -> bool;

    /// What the registration refusal of `.lazy()` says about why `create` connects for `o`, naming
    /// what in the options decides it. Read only when [`create_connects`](Self::create_connects)
    /// answers true.
    fn connects_because(o: &Self::Options) -> &'static str {
        let _ = o;
        "its `create` connects"
    }

    /// Checks the options at registration, which does no I/O. A failure is recorded through
    /// `try_value` with every other configuration problem, so `wire()` reports it before anything
    /// connects. Each problem's path is relative to the options, `url` or `max_connections`, and
    /// the module prefixes the section's path. A message is written from the failure's category
    /// and never from text that may echo the URL.
    fn validate(o: &Self::Options) -> Result<(), Problems>;

    /// The secrets `o` holds beyond the `Secret` leaves the section read already registered, such as
    /// a URL's password component, for [`ModuleDef::secret`](ulo::ModuleDef::secret). A library
    /// error that prints the password alone is then scrubbed wherever the core stores it. None by
    /// default.
    fn secrets(o: &Self::Options) -> Vec<Secret<String>> {
        let _ = o;
        Vec::new()
    }

    /// Builds the client at `connect`. Run through `spawn_with` on the app's runtime, so whatever
    /// the library spawns at creation runs there. Connects only where `create_connects` answers
    /// true; otherwise it returns at once and the first [`ping`](Self::ping) makes the connection.
    fn create(o: &Self::Options) -> BoxFuture<'static, Result<Self::Client, BoxError>>;

    /// One round trip to the server: each `.ready` attempt at `connect`, and each run of the health
    /// check, which pings afresh every time. Classifies its error as described on the trait.
    fn ping(c: &Self::Client) -> BoxFuture<'static, Result<(), BoxError>>;

    /// Closes the client in its binding's `on_destroy`, after every transport has drained, through
    /// `spawn_with` under the hook's bound. An execution the drain abandoned may still hold a
    /// connection, so a close that waits for checked-out connections is cut by that bound.
    fn close(c: Self::Client) -> BoxFuture<'static, ()>;
}
