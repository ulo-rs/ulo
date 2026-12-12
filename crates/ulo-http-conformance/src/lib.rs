#![warn(missing_docs)]
#![doc = include_str!("../README.md")]
//!
//! ## What the scenarios assert
//!
//! One scenario list, stamped per host by [`http_conformance_suite!`] in both [`Mode`]s, nested
//! and fallback. [`HyperHost`], the hyper backend, is the reference every other [`Host`] is
//! compared with.
//!
//! The scenarios of [`cases::routing`], [`cases::extraction::failures`], [`cases::errors`],
//! [`cases::pre_dispatch`] and [`cases::sse::error_event`] send each request to the host and to
//! the reference in the same mode on the same runtime, and require the two responses to be equal
//! in status, body and the headers the app writes (`content-type`, `allow`, `cache-control`,
//! `retry-after`, `www-authenticate`, the three `access-control-allow-*` headers and `vary`).
//! Headers a host adds, such as `date` and `server`, and the body's framing are not compared. The
//! other scenarios read the raw exchange and assert it directly. `Routing` is asserted apart,
//! through the header [`ROUTING_HEADER`] a host's test middleware writes.
//!
//! A host is held to what its [`EmbedLimits`] declare, both ways: a host declaring `upgrades`
//! absent that then switches protocols fails `upgrade_echoes_a_frame`, as one declaring it that
//! does not switch. The declarations read this way are `upgrades`, `pending_close`,
//! `pending_reset`, `disconnect`, `drain_pending`, `drain_abandoned` and `drain_http2`.
//! `host_extensions` is read only to name, in a failure message, which way the host passed
//! [`HostValue`]. No scenario reads `peer_addr`, `forward_miss`, `tls_info`, `strips_prefix` or
//! `request_body`.
//!
//! No scenario passes on silence. A request the client's own timeout ends fails the scenario,
//! since it is neither an answer nor a refusal, and so does a wait for a close or a frame that
//! does not arrive in time.
//!
//! A scenario that cannot apply to a host is declared not applicable in
//! [`http_conformance_suite!`] and reported as ignored. Run with `--ignored`, these fail on a host
//! they cannot apply to: `routing_extension` on the reference, `missing_host_refused` on any host
//! but the reference, `drain_http1` on a host whose [`Host::connections_read`] answers `None`, and
//! `drain_http2`, `drain_goaway` and `reset_before_head` on a host that serves no HTTP/2 without
//! TLS, each naming the scenario to declare. Any other declared scenario passes or fails on what
//! the host does. A scenario that cannot apply in one mode alone is declared for that mode, as
//! `nested::<scenario>` or `fallback::<scenario>`, and runs in the other.
//!
//! ## Runtimes
//!
//! The suite names no runtime. A host's [`Harness`] is its runtime half, as the runtime suite's
//! and the WebSocket suite's are: the app's runtime, a `block_on` each scenario runs inside, the
//! listener the reference host accepts on, and the client's connection. Every wait a scenario
//! makes is bounded by the app's `Timer`, every task it starts is spawned on the app's `Runtime`,
//! and its client speaks HTTP/1.1 and HTTP/2 through hyper's and `h2`'s client connections over
//! the stream the harness opens. `OnTokio`, behind the `tokio` feature, is the harness of every
//! host whose framework runs on tokio; `OnSmol`, behind `smol`, runs the hyper backend's scenarios
//! on smol with smol's sockets.
//!
//! A host short of memory bounds how many scenarios of one suite run at once by setting
//! [`PARALLEL_VAR`], `ULO_CONFORMANCE_PARALLEL`, to a positive integer, as the RPC suite reads it.
//! Unset or empty, it bounds nothing, and libtest's `--test-threads` still applies on top of it.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use futures_io::{AsyncRead, AsyncWrite};
use ulo::app::Connected;
use ulo::{App, Runtime};
use ulo_http::Routing;
use ulo_http::embed::EmbedLimits;

mod app;
pub mod cases;
mod count;
mod reference;
#[cfg(feature = "smol")]
mod smol_harness;
#[cfg(feature = "tokio")]
mod tokio_harness;
mod wire;

#[cfg(feature = "rocket")]
pub mod rocket_fairing;

pub use app::{HOST_VALUE_HEADER, HostValue, ORIGIN};
#[cfg(feature = "tokio")]
pub use count::Counted;
pub use count::ReadCount;
pub use reference::HyperHost;
pub use ulo_conformance_support::{PARALLEL_VAR, Slots, failures_dir, report, startup_failed};
#[cfg(feature = "smol")]
pub use smol_harness::OnSmol;
#[cfg(feature = "tokio")]
pub use tokio_harness::OnTokio;

/// Where the host mounts the app. [`http_conformance_suite!`] runs every scenario once in each,
/// and passes the mode to [`Host::start`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    /// Under [`PREFIX`], the host answering everything else. The scenarios send every request
    /// under the prefix, except to the reference host, which serves the app at its root.
    Nested,
    /// As the host's fallback, answering whatever the host did not match.
    Fallback,
}

/// The suite app's drain window, which the hosts that take a stop bound are given by their `run`.
/// Short, since a host declaring `DrainAbandoned::Window` takes all of it, and long enough that
/// half of it covers a `Released` host dropping a response at its next write.
const DRAIN: Duration = Duration::from_secs(4);

/// The prefix a host mounts the app under in [`Mode::Nested`], `/api`, passed to the adapter's
/// `.nested_at(PREFIX)`.
pub const PREFIX: &str = "/api";

/// The response header a host's test middleware writes from the `Routing` in the app's response,
/// `x-ulo-routing`, as [`routing_label`] spells it. The suite's client reads responses off the
/// wire and sees no response extensions, so the header carries the value to it.
pub const ROUTING_HEADER: &str = "x-ulo-routing";

/// The runtime half of a host: the app's runtime, the executor each scenario is run to its end on,
/// the listener the reference host accepts on, and a client connection to a host.
///
/// A host names one as [`Host::Harness`]. `OnTokio` (feature `tokio`) and `OnSmol` (feature
/// `smol`) are the two the crate ships; a host on another runtime implements this trait. The
/// stamped test calls [`block_on`](Harness::block_on) once per scenario, and the scenario calls
/// [`runtime`](Harness::runtime) and [`connect`](Harness::connect) inside it.
pub trait Harness: Send + Sync + 'static {
    /// The app's runtime, on which the host's connections and the scenario's own waits and tasks
    /// run.
    type Runtime: Runtime;

    /// The listener the reference host, the hyper backend, accepts on: this runtime's sockets,
    /// so a host is compared with the reference on the runtime it runs on.
    type Listener: ulo_server_hyper::Listener;

    /// The client end of one connection to a host, on `futures-io`'s traits.
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// A runtime value; each scenario takes its own, built inside the future [`block_on`] runs, so
    /// a runtime that captures the executor it runs on finds it.
    ///
    /// [`block_on`]: Harness::block_on
    fn runtime() -> Self::Runtime;

    /// Runs `fut` to its end from a plain `#[test]` thread, on an executor that runs the tasks the
    /// runtime spawns while `fut` waits. Each scenario calls it once.
    fn block_on<F: Future>(fut: F) -> F::Output;

    /// Opens a TCP connection to `addr`. Every request a scenario sends, and the reference host's
    /// too, goes over a stream this opens.
    fn connect(addr: SocketAddr) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

/// One host the suite runs against: the hyper backend, or a web framework an embedding adapter
/// hosts the app in. A host crate implements it in `tests/conformance.rs` and passes the type to
/// [`http_conformance_suite!`].
///
/// Each scenario builds the suite's app with [`app_for`]`(H::limits(), ..)`, hands it to
/// [`start`](Host::start), sends its requests to [`base_url`](Host::base_url), and calls
/// [`stop`](Host::stop) at its end. What `start` sets up, beyond serving the app:
///
/// - in [`Mode::Nested`], the app mounted under [`PREFIX`] with `.nested_at(PREFIX)`; in
///   [`Mode::Fallback`], mounted as the host's fallback with no `.nested_at`;
/// - a [`HostValue`] from the [`HOST_VALUE_HEADER`] request header, where the request carries it:
///   on a host declaring `host_extensions`, written into the host's own request store by a
///   host middleware; on one declaring it absent, copied by `Embedded::forward::<HostValue>(..)`;
/// - on every response carrying a `Routing`, the header [`ROUTING_HEADER`] holding
///   [`routing_label`] of it, written by a host middleware, or on rocket by
///   `rocket_fairing::RoutingFairing`;
/// - the host served through the adapter's `run`, so the app owns the shutdown.
///
/// A scenario that panics fails the test; `start` and the others report a setup failure through
/// [`startup_failed!`], which writes it to a file before it panics.
///
/// ```ignore
/// # // reason: needs a host framework and its adapter, which this crate does not depend on
/// use ulo::App;
/// use ulo::app::Connected;
/// use ulo_http::embed::{Embed, EmbedLimits};
/// use ulo_http_conformance::{Host, Mode, OnTokio, PREFIX, ReadCount, report, startup_failed};
///
/// struct MyHost {
///     base_url: String,
///     read_count: ReadCount,
///     stop: tokio::sync::oneshot::Sender<()>,
///     serving: tokio::task::JoinHandle<()>,
/// }
///
/// impl Host for MyHost {
///     type Harness = OnTokio;
///
///     async fn start(app: App<Connected>, mode: Mode) -> Self {
///         let server = match mode {
///             Mode::Nested => my_adapter::Embedded::new().nested_at(PREFIX),
///             Mode::Fallback => my_adapter::Embedded::new(),
///         };
///         let handle = server.handle();
///         let app = app.bind(server).listen().await.unwrap_or_else(|error| startup_failed!("{}", report(&error)));
///         // Bind a listener on port 0, serve the framework on it through the adapter's `run`
///         // with `read_count.wrap(stream)` around each accepted stream, and stop on `stop`.
///         # todo!()
///     }
///
///     fn base_url(&self) -> String {
///         self.base_url.clone()
///     }
///
///     fn limits() -> EmbedLimits {
///         <my_adapter::MyFramework as Embed>::limits()
///     }
///
///     fn connections_read(&self) -> Option<usize> {
///         Some(self.read_count.get())
///     }
///
///     async fn stop(self) {
///         let _ = self.stop.send(());
///         let _ = self.serving.await;
///     }
/// }
///
/// ulo_http_conformance::http_conformance_suite!(MyHost; not_applicable {
///     missing_host_refused: "the host owns its wire policy, a request without `Host` among it",
/// });
/// ```
pub trait Host: Sized + Send + Sync + 'static {
    /// The runtime the host's scenarios run on; the reference host it is compared with runs on the
    /// same one.
    type Harness: Harness;

    /// Binds the suite's app, connected and not yet bound, into this host in `mode`, runs
    /// `listen()`, and starts serving it on a port the OS chooses. Returns once the host accepts
    /// connections.
    fn start(app: App<Connected>, mode: Mode) -> impl Future<Output = Self> + Send;

    /// The URL the host serves on, without a trailing slash: `http://127.0.0.1:41823`. The
    /// authority must parse as a socket address, since the harness connects to it.
    fn base_url(&self) -> String;

    /// What the host declares, which decides the app the scenarios build, through [`app_for`],
    /// and the behaviour they hold the host to. A host passes its adapter's `Embed::limits()`.
    fn limits() -> EmbedLimits;

    /// How many connections the host's server has accepted and read from so far, each counted at
    /// its first read, or `None` from a server that cannot count them. An embedding host on tokio
    /// wraps what its listener accepts with `ReadCount::wrap` (feature `tokio`) and answers
    /// [`ReadCount::get`].
    ///
    /// `drain_http1` reads it to know the host has begun reading a connection carrying half a
    /// request before the drain begins: a host closing its listener at the drain resets a
    /// connection still in the backlog, and hyper's graceful shutdown closes as idle a connection
    /// it has read nothing from. On a host answering `None` the scenario fails; such a host
    /// declares it not applicable, with the reason its server cannot count.
    fn connections_read(&self) -> Option<usize>;

    /// Shuts the app and the host down, and returns once both have stopped.
    fn stop(self) -> impl Future<Output = ()> + Send;
}

/// The suite's application as a host that can do everything takes it, on `runtime`:
/// [`app_for`]`(EmbedLimits::NONE, runtime)`.
///
/// # Panics
///
/// Through [`startup_failed!`], when the app does not wire or connect.
pub async fn app(runtime: impl Runtime) -> App<Connected> {
    app_for(EmbedLimits::NONE, runtime).await
}

/// The application every scenario runs, as a host declaring `limits` takes it, on `runtime`,
/// connected and not yet bound: one controller, a global error handler, a CORS pre-dispatch entry
/// admitting [`ORIGIN`], a scoped entry over `/guarded/*`, and an upgrade handler at `/echo`. The
/// upgrade handler is left out where `limits` declares `upgrades` absent, since `prepare` refuses
/// one on such a host. The app's drain window is four seconds.
///
/// # Panics
///
/// Through [`startup_failed!`], when the app does not wire or connect.
pub async fn app_for(limits: EmbedLimits, runtime: impl Runtime) -> App<Connected> {
    App::builder(app::SuiteModule { limits })
        .runtime(runtime)
        .drain_timeout(DRAIN)
        .wire()
        .unwrap_or_else(|error| crate::startup_failed!("the suite's app did not wire: {}", report(&error)))
        .connect()
        .await
        .unwrap_or_else(|error| crate::startup_failed!("the suite's app did not connect: {}", report(&error)))
}

/// How [`ROUTING_HEADER`] spells a `Routing`: `matched <route>`, `options <route>`, `not-found`,
/// `method-not-allowed`, `method-not-implemented` or `unrouted`, and `other` for a variant added
/// after these. A host's test middleware writes the header's value with it.
pub fn routing_label(routing: &Routing) -> String {
    match routing {
        Routing::Matched { route, .. } => format!("matched {route}"),
        Routing::Options { route } => format!("options {route}"),
        Routing::NotFound => "not-found".to_owned(),
        Routing::MethodNotAllowed => "method-not-allowed".to_owned(),
        Routing::MethodNotImplemented => "method-not-implemented".to_owned(),
        Routing::Unrouted => "unrouted".to_owned(),
        _ => "other".to_owned(),
    }
}

/// Stamps every scenario in both modes as a `#[test]` for the host type `$host`, each running its
/// scenario through the host's [`Harness::block_on`].
///
/// Written once, at module level, in a host crate's `tests/conformance.rs`:
///
/// - `http_conformance_suite!(MyHost)`, or
/// - `http_conformance_suite!(MyHost; not_applicable { scenario: "reason", nested::scenario: "reason", .. })`.
///
/// `$host` is a type implementing [`Host`], named as the invoking module names it. Each scenario
/// becomes a test `nested::<scenario>` and a test `fallback::<scenario>`, run in [`Mode::Nested`]
/// and [`Mode::Fallback`]. The macro also defines a `static`, two local `macro_rules!` and the
/// modules `nested`, `fallback` and two named `__ulo_http_conformance_*`, so it is written once per
/// module and the module holds no items of those names. The scenarios a test binary runs at once
/// are bounded by `ULO_CONFORMANCE_PARALLEL`, read through [`Slots`].
///
/// A scenario that cannot apply to a host is declared with its reason and stamped
/// `#[ignore = "<reason>"]`, so the test report counts it as ignored rather than passed and prints
/// the reason beside it. A bare name declares the scenario in both modes; `nested::<scenario>` or
/// `fallback::<scenario>`, the name of the stamped test, declares it in that mode alone, and the
/// other mode runs it. The reason is a string literal:
///
/// ```ignore
/// # // reason: names a host type defined in the adapter crate's own tests/conformance.rs
/// ulo_http_conformance::http_conformance_suite!(AxumHost; not_applicable {
///     missing_host_refused: "the host owns its wire policy, a request without `Host` among it",
///     nested::double_slash_is_no_route: "`nest_service` hands the app `/api//hit` as `/hit`",
/// });
/// ```
///
/// A declared name that is no scenario fails to compile, and so does a scenario declared twice
/// for one mode, a bare name and the same name prefixed included:
///
/// ```compile_fail,E0428
/// # struct HyperHost;
/// ulo_http_conformance::http_conformance_suite!(HyperHost; not_applicable {
///     routing_extension: "the reference has no host around the app to read `Routing`",
///     routing_extension: "a second reason for the same scenario",
/// });
/// ```
///
/// ```compile_fail,E0428
/// # struct HyperHost;
/// ulo_http_conformance::http_conformance_suite!(HyperHost; not_applicable {
///     routing_extension: "the reference has no host around the app to read `Routing`",
///     fallback::routing_extension: "a second reason for the fallback mode",
/// });
/// ```
///
/// `cargo test -- --ignored` runs the declared scenarios. `routing_extension` on the reference,
/// `missing_host_refused` on any other host, `drain_http1` on a host whose
/// [`Host::connections_read`] answers `None`, and `drain_http2`, `drain_goaway` and
/// `reset_before_head` on a host serving no HTTP/2 without TLS fail there, naming the scenario to
/// declare; any other scenario passes or fails on what the host does.
#[macro_export]
macro_rules! http_conformance_suite {
    ($host:ty $(,)?) => {
        $crate::http_conformance_suite!($host; not_applicable {});
    };
    ($host:ty; not_applicable { $($declared:tt)* } $(,)?) => {
        $crate::http_conformance_suite!(@declared [$] $host; [] []; $($declared)*);
    };
    // Sorts the declarations into the two modes' lists: `nested::` or `fallback::` to that mode's
    // alone, a bare name to both.
    (@declared [$d:tt] $host:ty; [$($nested:tt)*] [$($fallback:tt)*]; nested :: $skip:ident : $why:literal $(, $($rest:tt)*)?) => {
        $crate::http_conformance_suite!(@declared [$d] $host; [$($nested)* ($skip $why)] [$($fallback)*]; $($($rest)*)?);
    };
    (@declared [$d:tt] $host:ty; [$($nested:tt)*] [$($fallback:tt)*]; fallback :: $skip:ident : $why:literal $(, $($rest:tt)*)?) => {
        $crate::http_conformance_suite!(@declared [$d] $host; [$($nested)*] [$($fallback)* ($skip $why)]; $($($rest)*)?);
    };
    (@declared [$d:tt] $host:ty; [$($nested:tt)*] [$($fallback:tt)*]; $skip:ident : $why:literal $(, $($rest:tt)*)?) => {
        $crate::http_conformance_suite!(@declared [$d] $host; [$($nested)* ($skip $why)] [$($fallback)* ($skip $why)]; $($($rest)*)?);
    };
    (@declared [$d:tt] $host:ty; [$($nested:tt)*] [$($fallback:tt)*];) => {
        $crate::http_conformance_suite!(@stamper [$d] $host; [$($nested)*] [$($fallback)*]);
    };
    (@stamper [$d:tt] $host:ty; [$(($nested:ident $nested_why:literal))*] [$(($fallback:ident $fallback_why:literal))*]) => {
        macro_rules! __ulo_http_conformance_stamp_nested {
            $(
                ($nested, $d($d test:tt)*) => {
                    #[test]
                    // A literal: libtest prints an `ignore` reason only when it is one, and drops
                    // a `concat!`'s.
                    #[ignore = $nested_why]
                    $d($d test)*
                };
            )*
            ($d other:ident, $d($d test:tt)*) => {
                #[test]
                $d($d test)*
            };
        }
        macro_rules! __ulo_http_conformance_stamp_fallback {
            $(
                ($fallback, $d($d test:tt)*) => {
                    #[test]
                    #[ignore = $fallback_why]
                    $d($d test)*
                };
            )*
            ($d other:ident, $d($d test:tt)*) => {
                #[test]
                $d($d test)*
            };
        }
        // A declared name that is no scenario names no constant in `__ulo_http_conformance_scenarios`,
        // a test build or any other: the stamped functions exist in a test build alone, and a
        // doctest is none.
        $(const _: () = __ulo_http_conformance_scenarios::$nested;)*
        $(const _: () = __ulo_http_conformance_scenarios::$fallback;)*
        // A name declared twice for one mode, bare and prefixed included, is defined twice here
        // (E0428). The stamper would match the first declaration alone and drop the second's reason.
        #[allow(dead_code, non_upper_case_globals)]
        mod __ulo_http_conformance_declared {
            mod nested {
                $(const $nested: () = ();)*
            }
            mod fallback {
                $(const $fallback: () = ();)*
            }
        }
        $crate::http_conformance_suite!(@cases $host;
            routing_hit => routing::hit,
            not_found_with_no_route => routing::not_found,
            method_not_allowed_with_allow => routing::method_not_allowed,
            method_not_implemented_501 => routing::method_not_implemented,
            options_answered_204 => routing::options,
            head_answered_from_get => routing::head,
            extraction_failures => extraction::failures,
            chunked_body_over_the_limit => extraction::chunked_over_the_limit,
            path_parameter_percent_decoded => routing::percent_decoded,
            dot_segment_refused => routing::dot_segment,
            backslash_refused => routing::backslash,
            trailing_slash_insignificant => routing::trailing_slash,
            two_set_cookie_lines => wire_table::two_set_cookie_lines,
            no_content_carries_no_body => wire_table::no_content_carries_no_body,
            unregistered_status_unchanged => wire_table::unregistered_status_unchanged,
            crlf_header_value_refused => wire_table::crlf_header_value_refused,
            obs_text_header_value_unchanged => wire_table::obs_text_header_value_unchanged,
            double_slash_is_no_route => wire_table::double_slash_is_no_route,
            unknown_method_not_implemented => wire_table::unknown_method_not_implemented,
            agreed_wire_floor => wire_table::agreed_floor,
            informational_status_refused => wire_table::informational_status_refused,
            missing_host_refused => wire_table::missing_host_refused,
            duplicate_host_refused => wire_table::duplicate_host_refused,
            duplicate_host_closes_an_http10_keep_alive => wire_table::duplicate_host_closes_an_http10_keep_alive,
            content_length_beside_transfer_encoding_refused => wire_table::content_length_beside_transfer_encoding_refused,
            handshake_with_transfer_encoding_refused => wire_table::handshake_with_transfer_encoding_refused,
            reset_content_carries_no_body => wire_table::reset_content_carries_no_body,
            reshaped_error => errors::reshaped,
            recovered_error => errors::recovered,
            unscoped_entry_answers_preflight => pre_dispatch::preflight,
            scoped_entry_answers_an_unrouted_path => pre_dispatch::scoped_unrouted,
            sse_error_event => sse::error_event,
            sse_delivered_as_produced => sse::delivered_as_produced,
            disconnect_mid_stream => disconnect::mid_stream,
            disconnect_before_head => disconnect::before_head,
            reset_before_head => disconnect::reset_before_head,
            upgrade_echoes_a_frame => upgrade::echo,
            host_value_present_and_absent => host_values::present_and_absent,
            routing_extension => routing_ext::routing,
            unavailable_before_listen_and_after_close => lifecycle::unavailable,
            drain_http1 => drain::http1,
            drain_http2 => drain::http2,
            drain_goaway => drain::goaway,
            drain_abandoned => drain::abandoned,
        );
    };
    (@cases $host:ty; $($name:ident => $module:ident :: $case:ident),* $(,)?) => {
        static __ULO_HTTP_CONFORMANCE_SLOTS: $crate::Slots = $crate::Slots::new();
        #[allow(dead_code, non_upper_case_globals)]
        mod __ulo_http_conformance_scenarios {
            $(pub(super) const $name: () = ();)*
        }
        mod nested {
            use super::*;
            $(
                __ulo_http_conformance_stamp_nested!($name, fn $name() {
                    let _slot = super::__ULO_HTTP_CONFORMANCE_SLOTS.hold(None);
                    <<$host as $crate::Host>::Harness as $crate::Harness>::block_on(
                        $crate::cases::$module::$case::<$host>($crate::Mode::Nested),
                    );
                });
            )*
        }
        mod fallback {
            use super::*;
            $(
                __ulo_http_conformance_stamp_fallback!($name, fn $name() {
                    let _slot = super::__ULO_HTTP_CONFORMANCE_SLOTS.hold(None);
                    <<$host as $crate::Host>::Harness as $crate::Harness>::block_on(
                        $crate::cases::$module::$case::<$host>($crate::Mode::Fallback),
                    );
                });
            )*
        }
    };
}
