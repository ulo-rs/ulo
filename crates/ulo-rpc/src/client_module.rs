//! `RpcClientModule`: binds an `RpcClient` over one link.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use ulo::{Bound, BoxError, Dep, Module, ModuleDef, ModuleIdentity, Runtime};
use ulo_transport::Count;

use crate::client::{RpcClient, UnusableLink, ZeroBytes, ZeroCount, ZeroTimeout};
use crate::link::Link;

/// The module that binds an [`RpcClient`] over link `L` in an app, exported to the importing
/// module. Use it to call another service from inside an app; outside one, build the client with
/// [`RpcClient::new`].
///
/// The client is a singleton under the module's qualifier: `.keyed::<Billing>()` binds it as
/// `Dep<RpcClient, Billing>`, so two clients of two services coexist. A handler or a provider
/// injects it as a dependency.
///
/// ```
/// # use std::time::Duration;
/// # use ulo::{Bound, module};
/// # use ulo_rpc::RpcClientModule;
/// # struct Billing;
/// #[module(imports = [RpcClientModule::for_root(ulo_rpc_tcp::Tcp::new("10.0.0.5:7000"))
///     .timeout(Bound::After(Duration::from_secs(2)))
///     .keyed::<Billing>()])]
/// pub struct OrdersModule;
/// ```
///
/// The link connects lazily, on the client's first call, so `connect` does no network I/O for it.
/// The module's init hook calls the link's [`Link::usable`], so a link that can never connect, a
/// tokio-based one with no runtime, given none and first used outside one, fails `connect` as
/// [`UnusableLink`] naming `.with_handle(..)`, as a server's link fails `listen()`. The client
/// spawns its tasks on the app's runtime, which also times its calls, reading it as `Dep<dyn
/// Runtime>`: an app without one, `.timer(..)` alone included, fails `wire()` naming the missing
/// binding and `.runtime(..)`. The binding's `on_destroy` hook closes the client as
/// [`RpcClient::close`] does, so the client's connection ends with the app rather than when the
/// runtime drops it, and a closed client stays closed: a call made after the hook fails
/// `Unavailable` with "client closed" and opens no connection, so a client that outlives its app
/// opens none to the broker.
///
/// Each `for_root` is its own module: two clients of one link type are two imports, never one
/// deduplicated, and diagnostics name either `RpcClientModule`.
pub struct RpcClientModule<L> {
    pub(crate) link: Arc<L>,
    pub(crate) timeout: Bound,
    pub(crate) idle: Bound,
    pub(crate) queued: Count,
    pub(crate) queued_bytes: u64,
    pub(crate) instance: u64,
}

/// What tells two `for_root` calls apart.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Instance(u64);

static INSTANCES: AtomicU64 = AtomicU64::new(0);

impl<L: Link> RpcClientModule<L> {
    /// A client module over `link`, with the client's defaults: a five-second timeout, no idle
    /// timeout, and 1,024 items or 4 MiB of reply items held unread per stream.
    pub fn for_root(link: L) -> Self {
        RpcClientModule {
            link: Arc::new(link),
            timeout: Bound::Default,
            idle: Bound::Default,
            queued: Count::Default,
            queued_bytes: crate::queue::DEFAULT_MAX_QUEUED_BYTES,
            instance: INSTANCES.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// The client's timeout, as [`RpcClient::timeout`] sets it: the whole-call bound of every
    /// `request` and `send_stream` that sets none of its own, sent as `deadline-ms`, and the bound
    /// on every `emit`'s publish. Five seconds at `Bound::Default`, `Bound::Unbounded` for none.
    /// A call made `.within` an execution is sent the shorter of the execution's remaining time
    /// and this timeout, so a caller with thirty seconds left reaches the callee with five at the
    /// default. It does not apply to a `stream` or `duplex` call, which is bounded only by its own
    /// `idle_timeout` and `deadline`. `Bound::After(Duration::ZERO)` is refused when the app wires,
    /// as [`ZeroTimeout`].
    pub fn timeout(mut self, timeout: Bound) -> Self {
        self.timeout = timeout;
        self
    }

    /// The client's idle timeout, as [`RpcClient::idle_timeout`] sets it: the longest silence
    /// between reply frames of every `stream` and `duplex` call that leaves its own at
    /// `Bound::Default`. None at `Bound::Default` and `Bound::Unbounded`. A lost connection fails
    /// a waiting stream `Unavailable` whatever the idle timeout. `Bound::After(Duration::ZERO)` is
    /// refused when the app wires, as [`ZeroTimeout`].
    pub fn idle_timeout(mut self, idle: Bound) -> Self {
        self.idle = idle;
        self
    }

    /// The client's queue limit, as [`RpcClient::max_queued_items`] sets it: the reply items of
    /// one `stream` or `duplex` call held unread for its caller, 1,024 at `Count::Default`, none at
    /// `Count::Unlimited`. The item past it ends the call `Unavailable` with the reason
    /// `"overflow"`, after the client sends its server `cancel`. `Count::Max(0)` is refused when the
    /// app wires, as [`ZeroCount`]. An item count is not a memory bound;
    /// [`max_queued_bytes`](Self::max_queued_bytes) is.
    pub fn max_queued_items(mut self, items: Count) -> Self {
        self.queued = items;
        self
    }

    /// The client's byte bound, as [`RpcClient::max_queued_bytes`] sets it: the bytes the reply
    /// items of one `stream` or `duplex` call held unread for its caller may carry, 4 MiB unset.
    /// The item that would take them past it ends the call `Unavailable` with the reason
    /// `"overflow"`, after the client sends its server `cancel`, and an item over it on its own
    /// `BadRequest` with the reason `"payload_too_large"`. `u64::MAX` removes it; `0` is
    /// refused when the app wires, as [`ZeroBytes`].
    pub fn max_queued_bytes(mut self, bytes: u64) -> Self {
        self.queued_bytes = bytes;
        self
    }
}

impl<L: Link> Module for RpcClientModule<L> {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_value(&Instance(self.instance)).label("RpcClientModule")
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        let zero = Bound::After(Duration::ZERO);
        let refused: Option<BoxError> = if self.timeout == zero {
            Some(ZeroTimeout::of_module("RpcClientModule::timeout", L::NAME, "every call").into())
        } else if self.idle == zero {
            Some(ZeroTimeout::of_module("RpcClientModule::idle_timeout", L::NAME, "every stream").into())
        } else if self.queued == Count::Max(0) {
            Some(ZeroCount::new("RpcClientModule::max_queued_items", L::NAME).into())
        } else if self.queued_bytes == 0 {
            Some(ZeroBytes::new("RpcClientModule::max_queued_bytes", L::NAME).into())
        } else {
            None
        };
        if let Some(refusal) = refused {
            // A module has no `prepare`; the refusal is recorded for `wire()` to report beside every
            // other wiring error.
            m.try_value::<RpcClient, _>(Err(refusal));
        } else {
            let link = Arc::clone(&self.link);
            let closing = Arc::clone(&self.link);
            let closed = Arc::new(AtomicBool::new(false));
            let closes = Arc::clone(&closed);
            let (timeout, idle, queued, queued_bytes) = (self.timeout, self.idle, self.queued, self.queued_bytes);
            let checked = Arc::clone(&self.link);
            m.singleton(move |runtime: Dep<dyn Runtime>| {
                let (link, closed) = (Arc::clone(&link), Arc::clone(&closed));
                async move { RpcClient::of_module_closed(link, timeout, idle, runtime.into_arc(), closed).with_queued(queued, queued_bytes) }
            })
            .on_destroy(move || {
                let link = Arc::clone(&closing);
                closes.store(true, Ordering::Release);
                async move {
                    if let Err(error) = link.close().await {
                        tracing::warn!(%error, link = L::NAME, "the RPC client's link did not close cleanly");
                    }
                }
            });
            m.on_init(move || {
                let usable = checked.usable().map_err(|source| UnusableLink::of_module(L::NAME, source));
                async move { usable }
            });
        }
        m.export::<RpcClient>();
    }
}
