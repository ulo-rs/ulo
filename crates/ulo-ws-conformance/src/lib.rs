#![warn(missing_docs)]
#![doc = include_str!("../README.md")]
//!
//! ## What the scenarios assert
//!
//! One scenario list, stamped per server by [`ws_conformance_suite!`] from a [`Host`] the server's
//! crate implements in its `tests/`. `ulo-ws-hyper`'s standalone server runs it, and so does the
//! upgrade hand-off on the HTTP server's port, served by `ulo-http-hyper` and inside each framework
//! an `Embed` adapter hosts the app in, which serves the app on its own listener through
//! [`Host::serve`]. Unlike the HTTP suite, no scenario compares a server's answer with another
//! server's: each asserts the answer itself.
//!
//! The suite names no runtime and depends on none. A scenario runs inside [`Host::block_on`] on
//! the app's runtime, [`Host::runtime`], whose `Timer` bounds every wait, and speaks to the server
//! as a client over the byte stream [`Host::connect`] opens: it writes the upgrade request itself
//! and reads the answer as the server wrote it, then runs `async-tungstenite`'s client on the same
//! stream. A server on smol answers an `async-net` stream; one on tokio wraps its `TcpStream` in a
//! `futures-io` adapter.
//!
//! The suite's application declares every gateway twice, once per [`Port`], and serves the set
//! [`Host::PORT`] names, so a standalone server and a host serving the HTTP server's port run the
//! same scenarios against the same gateways.
//!
//! A scenario asserts an answer it can observe: a status and its headers, an envelope, a Close
//! frame's code and reason, a Ping, or what the application's hooks recorded. None passes on
//! silence. A wait that runs out fails the scenario after [`PATIENCE`], and a scenario about an
//! absence first waits for a positive signal that the moment has passed: a stream that reports
//! nothing is read once its execution has ended, and a message the server must not read yet is
//! checked after a round trip on another connection.
//!
//! A scenario that cannot apply to a host is declared not applicable in [`ws_conformance_suite!`]
//! and reported as ignored. `handshake_refuses_during_the_drain` fails at once on a host whose
//! [`Host::connections_read`] answers `None`; any other declared scenario, run with `--ignored`,
//! passes or fails on what the server does.
//!
//! A host short of memory bounds how many scenarios of one suite run at once by setting
//! [`PARALLEL_VAR`], `ULO_CONFORMANCE_PARALLEL`, to a positive integer, as the HTTP and RPC suites
//! read it. Unset or empty, it bounds nothing, and libtest's `--test-threads` still applies on top
//! of it.

use std::future::Future;
use std::io;
use std::time::Duration;

use futures_io::{AsyncRead, AsyncWrite};
use ulo::app::{Bound, Connected};
use ulo::{App, BoundAddr, BoxFuture, Runtime, Signal};

mod app;
pub mod cases;
mod client;

pub use ulo_conformance_support::{PARALLEL_VAR, Slots, failures_dir, report, skipped, startup_failed};
/// What [`Host::PORT`] names, so a host's crate writes it without depending on `ulo-ws`.
pub use ulo_ws::Port;

/// How long a scenario waits for anything it expects before failing: five seconds, on the app's
/// clock.
pub const PATIENCE: Duration = Duration::from_secs(5);

/// The suite app's drain window, four seconds: long enough for a scenario to act while the drain
/// runs.
pub const DRAIN: Duration = Duration::from_secs(4);

/// One WebSocket server as the suite drives it. A server crate implements it in
/// `tests/conformance.rs` and passes the type to [`ws_conformance_suite!`]; the crate root shows a
/// complete one over `ulo-ws-hyper`'s standalone server.
///
/// Each scenario builds its own app, binds it through [`bind`], which hands back the host value
/// that scenario reads the server through, runs `listen()`, serves the app through [`serve`], and
/// connects through [`connect`] to the addresses `serve` answered. At its end the scenario closes
/// the app and waits for [`Serving::until_closed`].
///
/// A setup failure is reported through [`startup_failed!`], which writes it to a file before it
/// panics.
///
/// [`bind`]: Host::bind
/// [`serve`]: Host::serve
/// [`connect`]: Host::connect
pub trait Host: Sized + 'static {
    /// The app's runtime, on which the server's connections and the scenario's own waits run.
    type Runtime: Runtime;

    /// The client end of one connection to the server, on `futures-io`'s traits.
    type Stream: AsyncRead + AsyncWrite + Unpin + 'static;

    /// The gateways this server serves: `Port::Own` for a standalone server, `Port::Http` for one
    /// serving the HTTP server's port through the hand-off `WsModule` registers.
    const PORT: Port;

    /// Whether the server closes a connection that is idle between requests when its drain
    /// begins, rather than keeping it open and answering a request that arrives on it after.
    /// hyper's graceful shutdown closes it. `false` unless a host declares it.
    ///
    /// `handshake_refuses_during_the_drain` reads it for its connection idle between requests: on
    /// a host keeping it, an upgrade request sent on it during the drain must be answered 503; on
    /// one closing it, the connection must end with nothing written.
    const CLOSES_IDLE_AT_DRAIN: bool = false;

    /// Why the server cannot hand a gateway on its port the connection a 101 upgrades, or `None`
    /// where it can: `None`, the default, for the standalone server and an HTTP server serving the
    /// hand-off, and for an `Embed` host what its adapter's `EmbedLimits::why_not_upgrades`
    /// answers, read from the adapter rather than written again.
    ///
    /// `handshake_upgrades_as_the_host_declares` asserts it both ways: on a host that has
    /// upgrades, an upgrade to a gateway switches protocols and its message is answered; on one
    /// declared without them, `listen()` refuses the suite's app, which serves gateways on the
    /// host's port, naming the declaration. On that host every other scenario is skipped, the
    /// declared reason written to standard error, since no gateway is served on its port.
    fn why_not_upgrades() -> Option<&'static str> {
        None
    }

    /// A runtime value; each scenario takes its own, built inside the future [`block_on`] runs, so
    /// a runtime that captures the executor it runs on finds it.
    ///
    /// [`block_on`]: Host::block_on
    fn runtime() -> Self::Runtime;

    /// Runs `fut` to its end from a plain `#[test]` thread, on an executor that runs the tasks the
    /// runtime spawns while `fut` waits. Each scenario calls it once.
    fn block_on<F: Future>(fut: F) -> F::Output;

    /// Binds the server under test to the suite's app, connected and not yet listening, on a port
    /// the OS chooses, so no two scenarios contend for one, and hands back the host value
    /// [`connections_read`] reads that server through. The suite runs `listen()`, serves, and
    /// closes the app.
    ///
    /// [`connections_read`]: Host::connections_read
    fn bind(app: App<Connected>) -> (App<Connected>, Self);

    /// How many connections the server has accepted and read from so far, each counted at its
    /// first read, or `None` from a server that cannot count them.
    ///
    /// `handshake_refuses_during_the_drain` reads it to know the server has begun reading a
    /// connection carrying half an upgrade request before the drain begins: a server stops
    /// accepting at its drain and drops what it has not accepted, and hyper's graceful shutdown
    /// closes as idle a connection it has read nothing from. On a host answering `None` the
    /// scenario fails; such a host declares it not applicable, with the reason its server cannot
    /// count.
    fn connections_read(&self) -> Option<usize>;

    /// Serves `app`, which has listened, until it closes, and answers where a client reaches it.
    ///
    /// The default is for a server the app binds: the addresses `App<Bound>::addresses()` reports,
    /// in the order the servers started, and `App::serve` until a close. An `Embed` host binds its
    /// own listener here, answers that listener's address and serves through its adapter's `run`,
    /// which owns the host's server and the app's shutdown together.
    fn serve(&self, app: App<Bound>) -> impl Future<Output = Serving> {
        let addresses = app.addresses();
        let until_closed: BoxFuture<'static, ()> = Box::pin(async move {
            let _ = app.serve(std::future::pending::<Signal>()).await;
        });
        std::future::ready(Serving { addresses, until_closed })
    }

    /// Opens a connection to the server: `addresses` holds what [`serve`](Host::serve) answered,
    /// never empty. Every request and frame of a scenario goes over a stream this opens; the
    /// suite writes the upgrade request on it itself.
    fn connect(addresses: &[BoundAddr]) -> impl Future<Output = io::Result<Self::Stream>>;
}

/// Where a client reaches a served app, and the serving, as [`Host::serve`] answers them.
pub struct Serving {
    /// Every address a client may connect to, the first the one a request's `Host` header names.
    /// An empty list fails the scenario through [`startup_failed!`].
    pub addresses: Vec<BoundAddr>,
    /// Ends once the app's serving has ended, after a close; the suite runs it on the app's
    /// runtime and awaits it when it stops the app.
    pub until_closed: BoxFuture<'static, ()>,
}

/// Stamps one `#[test]` per scenario in [`cases`] for the host type `$host`, each running its
/// scenario through [`Host::block_on`].
///
/// Written once, at module level, in a server crate's `tests/conformance.rs`:
///
/// - `ws_conformance_suite!(MyServer)`, or
/// - `ws_conformance_suite!(MyServer; not_applicable { scenario: "reason", .. })`.
///
/// `$host` is a type implementing [`Host`], named as the invoking module names it. Each scenario
/// becomes a test named after it at the invoking module's level. The macro also defines a
/// `static`, a local `macro_rules!` and two modules named `__ulo_ws_conformance_*`, so it is
/// written once per module. The scenarios a test binary runs at once are bounded by
/// `ULO_CONFORMANCE_PARALLEL`, read through [`Slots`].
///
/// A scenario that cannot apply to a host is declared with its reason, and stamped
/// `#[ignore = "<reason>"]`, so the test report counts it as ignored rather than passed and prints
/// the reason beside it. The reason is a string literal:
///
/// ```ignore
/// # // reason: names a host type defined in the server crate's own tests/conformance.rs
/// ulo_ws_conformance::ws_conformance_suite!(SmolServer; not_applicable {
///     subprotocol_choice: "the server drops `Sec-WebSocket-Protocol` from the 101",
/// });
/// ```
///
/// A declared name that is no scenario fails to compile, and so does a name declared twice:
///
/// ```compile_fail,E0428
/// # struct SmolServer;
/// ulo_ws_conformance::ws_conformance_suite!(SmolServer; not_applicable {
///     subprotocol_choice: "the server drops `Sec-WebSocket-Protocol` from the 101",
///     subprotocol_choice: "a second reason for the same scenario",
/// });
/// ```
///
/// The four scenarios of a handshake's head hold every server and cannot be declared:
/// `handshake_refuses_a_missing_host`, `handshake_refuses_two_host_lines`,
/// `handshake_refuses_transfer_encoding` and
/// `handshake_refuses_content_length_beside_transfer_encoding`. Naming one fails to compile:
///
/// ```compile_fail
/// # struct SmolServer;
/// ulo_ws_conformance::ws_conformance_suite!(SmolServer; not_applicable {
///     handshake_refuses_two_host_lines: "the server admits two `Host` lines",
/// });
/// ```
///
/// `close_ends_the_stream_with_an_end_of_file` holds every server too: after a close handshake
/// `Switch::serve` shuts the upgraded I/O down, and a server's I/O whose shutdown does not reach
/// its transport sends no TLS `close_notify` and fails it. Naming it fails to compile as well:
///
/// ```compile_fail
/// # struct SmolServer;
/// ulo_ws_conformance::ws_conformance_suite!(SmolServer; not_applicable {
///     close_ends_the_stream_with_an_end_of_file: "the server's I/O does not shut down",
/// });
/// ```
///
/// `cargo test -- --ignored` runs the declared scenarios. `handshake_refuses_during_the_drain`
/// fails at once there on a host whose [`Host::connections_read`] answers `None`; any other
/// scenario passes or fails on what the server does.
///
/// On a host whose [`Host::why_not_upgrades`] names a reason, every scenario but
/// `handshake_upgrades_as_the_host_declares`, which requires `listen()`'s refusal of the suite's
/// app, is skipped at run time, writing the reason to standard error through [`skipped`], since no
/// gateway is served on its port. libtest counts a skipped scenario as passed.
#[macro_export]
macro_rules! ws_conformance_suite {
    ($host:ty $(,)?) => {
        $crate::ws_conformance_suite!($host; not_applicable {});
    };
    ($host:ty; not_applicable { $($skip:ident : $why:literal),* $(,)? } $(,)?) => {
        $crate::ws_conformance_suite!(@stamper [$] $host; $($skip : $why),*);
    };
    (@declarable handshake_refuses_a_missing_host) => {
        $crate::ws_conformance_suite!(@holds_every_server handshake_refuses_a_missing_host);
    };
    (@declarable handshake_refuses_two_host_lines) => {
        $crate::ws_conformance_suite!(@holds_every_server handshake_refuses_two_host_lines);
    };
    (@declarable handshake_refuses_transfer_encoding) => {
        $crate::ws_conformance_suite!(@holds_every_server handshake_refuses_transfer_encoding);
    };
    (@declarable handshake_refuses_content_length_beside_transfer_encoding) => {
        $crate::ws_conformance_suite!(@holds_every_server handshake_refuses_content_length_beside_transfer_encoding);
    };
    (@declarable close_ends_the_stream_with_an_end_of_file) => {
        ::std::compile_error!(
            "`close_ends_the_stream_with_an_end_of_file` holds every server and cannot be declared not applicable: \
             `Switch::serve` shuts the upgraded I/O down after a close handshake, and the server's I/O must carry that shutdown to its transport"
        );
    };
    (@declarable $scenario:ident) => {};
    (@holds_every_server $scenario:ident) => {
        ::std::compile_error!(::std::concat!(
            "`", ::std::stringify!($scenario), "` holds every server and cannot be declared not applicable: ",
            "`GatewayTable::handshake` refuses the head, and the server closes the connection after writing the refusal"
        ));
    };
    (@stamper [$d:tt] $host:ty; $($skip:ident : $why:literal),*) => {
        $($crate::ws_conformance_suite!(@declarable $skip);)*
        macro_rules! __ulo_ws_conformance_stamp {
            $(
                ($skip, $d($d test:tt)*) => {
                    #[test]
                    // A literal: libtest prints an `ignore` reason only when it is one, and drops
                    // a `concat!`'s.
                    #[ignore = $why]
                    $d($d test)*
                };
            )*
            ($d other:ident, $d($d test:tt)*) => {
                #[test]
                $d($d test)*
            };
        }
        // A declared name that is no scenario names no constant in `__ulo_ws_conformance_scenarios`,
        // a test build or any other: the stamped functions exist in a test build alone, and a
        // doctest is none.
        $(const _: () = __ulo_ws_conformance_scenarios::$skip;)*
        // A name declared twice is defined twice here (E0428). The stamper would match the first
        // declaration alone and drop the second's reason.
        #[allow(dead_code, non_upper_case_globals)]
        mod __ulo_ws_conformance_declared {
            $(pub(super) const $skip: () = ();)*
        }
        $crate::ws_conformance_suite!(@list $host);
    };
    (@list $host:ty) => {
        $crate::ws_conformance_suite!(@cases $host; handshake_upgrades_as_the_host_declares;
            handshake_upgrades_as_the_host_declares => handshake::as_declared,
            handshake_switches_with_the_accept_key => handshake::switches,
            handshake_refuses_a_path_without_a_gateway => handshake::no_gateway,
            handshake_refuses_a_missing_host => handshake::missing_host,
            handshake_refuses_two_host_lines => handshake::two_host_lines,
            handshake_refuses_transfer_encoding => handshake::transfer_encoding,
            handshake_refuses_content_length_beside_transfer_encoding => handshake::content_length_beside_transfer_encoding,
            handshake_checks_origin => handshake::origin,
            handshake_refuses_a_method_other_than_get => handshake::method,
            handshake_refuses_http_1_0 => handshake::http_1_0,
            handshake_refuses_a_malformed_upgrade => handshake::malformed,
            handshake_refuses_another_version => handshake::version,
            handshake_refuses_during_the_drain => handshake::draining,
            subprotocol_choice => handshake::subprotocol,
            extension_offer_is_declined => handshake::extension_declined,
            refuse_handshake_answers_401_or_403 => handshake::refused_before_upgrade,
            refuse_handshake_answers_the_error_s_http_status => handshake::refused_by_status,
            event_round_trip => messages::round_trip,
            unknown_event_is_unimplemented => messages::unknown_event,
            frame_naming_no_event_is_bad_request => messages::no_event,
            control_frame_is_answered_with_nothing => messages::control_frame,
            max_message_closes_with_1009 => messages::max_message,
            reply_stream_is_written_whole => messages::reply_stream,
            close_is_echoed => protocol::close_echo,
            no_pong_after_a_close => protocol::no_pong_after_close,
            reserved_opcode_closes_with_1002 => protocol::reserved_opcode,
            unmasked_frame_closes_with_1002 => protocol::unmasked_frame,
            oversized_control_frame_closes_with_1002 => protocol::oversized_ping,
            fragments_reassemble_around_a_ping => protocol::fragments_around_a_ping,
            no_data_after_the_server_s_close => protocol::no_data_after_close,
            close_ends_the_stream_with_an_end_of_file => protocol::close_ends_the_stream_cleanly,
            connect_guard_refusal_closes_with_3003 => close_codes::guard_refusal,
            connect_refusal_closes_by_kind => close_codes::by_kind,
            rate_limited_connect_closes_with_1013 => close_codes::rate_limited,
            faulted_connect_closes_with_1011 => close_codes::faulted,
            connect_refusal_closes_with_its_own_code => close_codes::own_code,
            drain_closes_with_1001 => close_codes::drain,
            ping_interval_sends_pings => keep_alive::pings,
            pong_timeout_ends_the_connection_as_lost => keep_alive::pong_timeout,
            on_connect_refusal_never_reaches_on_disconnect => hooks::on_connect_refusal,
            on_disconnect_fires_once => hooks::on_disconnect_once,
            max_connections_closes_the_next_with_1013 => limits::max_connections,
            max_inflight_stops_reading => limits::max_inflight,
            max_outbound_closes_a_slow_consumer => limits::max_outbound,
            max_outbound_holds_a_reply_stream => limits::max_outbound_stream,
            written_stream_reports_completed => stream_end::written,
            discarded_stream_reports_nothing => stream_end::discarded,
        );
    };
    (@cases $host:ty; $declaration:ident; $($name:ident => $module:ident :: $case:ident),* $(,)?) => {
        static __ULO_WS_CONFORMANCE_SLOTS: $crate::Slots = $crate::Slots::new();
        #[allow(dead_code, non_upper_case_globals)]
        mod __ulo_ws_conformance_scenarios {
            $(pub(super) const $name: () = ();)*
        }
        // `skips` never skips `$declaration`, the scenario asserting the upgrades declaration, so
        // the list must name it: a list without it fails to compile here.
        const _: () = __ulo_ws_conformance_scenarios::$declaration;
        $(
            __ulo_ws_conformance_stamp!($name, fn $name() {
                if $crate::skips(::std::stringify!($name), ::std::stringify!($declaration), <$host as $crate::Host>::why_not_upgrades()) {
                    return;
                }
                let _slot = __ULO_WS_CONFORMANCE_SLOTS.hold(None);
                <$host as $crate::Host>::block_on($crate::cases::$module::$case::<$host>());
            });
        )*
    };
}

/// Whether the stamped `scenario` is skipped on a host whose [`Host::why_not_upgrades`] answered
/// `why_not`, writing the skip's line through [`skipped`] when it is: on such a host every
/// scenario is skipped but `declaration`, the one asserting the declaration itself.
/// [`ws_conformance_suite!`] calls it at the start of every scenario; a host crate has no reason to
/// call it.
pub fn skips(scenario: &str, declaration: &str, why_not: Option<&'static str>) -> bool {
    match why_not {
        Some(reason) if scenario != declaration => {
            skipped(scenario, "upgrades", reason);
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::skips;

    const DECLARATION: &str = "handshake_upgrades_as_the_host_declares";

    #[test]
    fn a_host_declared_without_upgrades_skips_every_scenario_but_the_declaration_s() {
        assert!(skips("event_round_trip", DECLARATION, Some("the host hands over no upgraded I/O")));
        assert!(!skips(DECLARATION, DECLARATION, Some("the host hands over no upgraded I/O")));
    }

    #[test]
    fn a_host_that_has_upgrades_skips_nothing() {
        assert!(!skips("event_round_trip", DECLARATION, None));
        assert!(!skips(DECLARATION, DECLARATION, None));
    }
}
