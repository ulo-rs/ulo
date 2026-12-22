#![warn(missing_docs)]
#![doc = include_str!("../README.md")]
//!
//! ## What the scenarios assert
//!
//! A scenario asserts error kinds and reason strings, never message text, with two exceptions:
//! the spent-cap scenario compares the shutdown phrase, through the
//! `ulo_transport::SHUTDOWN_MESSAGE` constant, the only thing telling the server's `Unavailable`
//! from the client's own for a connection that closed; and the client-close scenario reads
//! `"client closed"`.
//!
//! A scenario a link's capabilities exclude asserts the refusal the capability declares instead:
//!
//! - a link whose `shapes` leave out a streamed shape refuses a streamed handler at startup, and
//!   its client refuses the call before any I/O; the scenarios below the server that open a
//!   streamed request are declared not applicable there;
//! - a link without `binary` refuses a binary payload before any I/O, `binary_unsupported`, and
//!   its handler at startup;
//! - a miss on a link without `miss_signal` is the client's own `Timeout`;
//! - on an `Addressed` link the one-instance event scenario runs one instance, a second being
//!   unable to share the address, and the two-instance request scenario runs two with the caller
//!   addressing the first, which alone runs each request;
//! - a request runs on both instances of a link without `single_delivery`;
//! - an event declared `every_instance` is refused at startup on a link without `every_instance`,
//!   the refusal naming the option and the link's reason.
//!
//! A scenario that needs a capability to run at all, `cancel_follows_its_request` on
//! `ordered_control` and `an_event_reaches_one_instance` on `single_delivery`, is skipped on a link
//! declared without it, writing the declared reason to standard error through [`skipped`].
//!
//! No scenario passes on silence. The client's own `Timeout` passes only where it is the declared
//! answer:
//!
//! - in a scenario about the client's timeout or `deadline-ms`;
//! - for a call nothing takes on a link without `miss_signal`;
//! - for a call reaching a draining server on a link that declares `unserved_hold`, where an
//!   event emitted then has to reach the next instance;
//! - for a call sent during the drain on a link declared without `confirmed_drain`, where a call
//!   sent once the server has closed still has to be refused `Unavailable`. A link holding
//!   `confirmed_drain` is held to `Unavailable` throughout.
//!
//! A scenario that cannot apply to a link for a reason no capability names is declared not
//! applicable in [`conformance_suite!`] and reported as ignored; run on that link, it fails.
//!
//! ## Runtimes and cargo features
//!
//! The suite names no runtime, and no feature is on by default. A broker's [`Harness`] is its
//! runtime half: the app's runtime, which every server and client in a scenario runs on and every
//! wait and task of the scenario's own goes through, and a `block_on` each scenario runs inside,
//! beside a one-thread `block_on` for the scenarios that show a link's connect does not stall its
//! thread.
//!
//! - `tokio`: `OnTokio`, the harness of a link built on tokio.
//! - `smol`: `OnSmol`, which runs the scenarios on an `async-executor` `Executor`.
//!
//! A link on another runtime implements [`Harness`] itself. The [`relay`] runs on threads of its
//! own, on `std` sockets, so it carries a link on any harness.
//!
//! A host short of memory bounds how many scenarios hold an environment at once by setting
//! [`PARALLEL_VAR`], `ULO_CONFORMANCE_PARALLEL`, to a positive integer: the bound is the smaller of
//! it and the broker's own [`Broker::PARALLEL`], or it alone when the broker declares none. Unset
//! or empty, it bounds nothing, and libtest's `--test-threads` still applies on top of either.
//!
//! ```text
//! ULO_CONFORMANCE_PARALLEL=6 cargo test -p ulo-rpc-rabbitmq --features integration --test conformance
//! ```

use std::future::Future;
use std::num::NonZeroUsize;

use ulo::BoundAddr;
use ulo_rpc::Link;
use ulo_rpc::link::ClientProbe;

pub mod cases;
mod forwards;
mod rt;

pub use cases::deadlines::Stamped;
pub use forwards::assert_forwards;
// The harness pieces live in `ulo-conformance-support`, shared with the database suite, and are
// re-exported here, so a link's `tests/conformance.rs` depends on this crate alone.
#[cfg(feature = "smol")]
pub use ulo_conformance_support::OnSmol;
#[cfg(feature = "tokio")]
pub use ulo_conformance_support::OnTokio;
pub use ulo_conformance_support::{Budget, Harness, PARALLEL_VAR, Slots, failures_dir, relay, report, skipped, startup_failed};

use crate::relay::Outage;

/// One link's environment for the suite: a broker, or, for TCP and UDP, the server's own socket,
/// bound at port 0 and read back.
///
/// A link crate implements it in its `tests/conformance.rs` and passes the type to
/// [`conformance_suite!`]; the crate's README shows a whole implementation. A scenario starts its
/// environment with [`start`](Self::start), calls [`link`](Self::link) for every server instance
/// it runs and whenever it reads the link's capabilities, calls
/// [`client_link`](Self::client_link) for every client once those servers are bound, and drops
/// the environment when it is done with it. The frame-bound scenario calls `start` a second time,
/// after stopping its first environment.
///
/// [`disrupt`](Self::disrupt) is called by the recovery scenario and the lost-caller scenario alone,
/// [`link_with_max_frame`](Self::link_with_max_frame) by the frame-bound scenario alone, and
/// [`client_connections`](Self::client_connections) by the client-close scenario alone.
pub trait Broker: Sized + Send + Sync + 'static {
    /// The runtime the scenarios run on: `OnTokio`, behind the `tokio` feature, for a link built on
    /// tokio, `OnSmol`, behind `smol`, for one on smol.
    type Harness: Harness;

    /// The link under test, which [`link`](Self::link) answers for the server and
    /// [`client_link`](Self::client_link) for the client.
    type Link: Link;

    /// How many scenarios hold an environment at once; `None`, the default, leaves the scenarios
    /// to libtest's parallelism. An environment heavy enough that starting one per scenario at
    /// once starves any host, such as a broker container per scenario, bounds it: the stamped
    /// tests then wait for a slot before `start` and keep it until the scenario has returned and
    /// dropped its environment. What one host's memory allows is not the broker's to declare;
    /// that host sets [`PARALLEL_VAR`], and the smaller of the two applies.
    const PARALLEL: Option<NonZeroUsize> = None;

    /// Starts the environment for one scenario, so no state leaks between scenarios. Every
    /// scenario uses the same patterns, and on a broker the same default group and control lane,
    /// and the stamped tests run in parallel, up to the bound [`PARALLEL`](Self::PARALLEL) and
    /// [`PARALLEL_VAR`] set, so each start answers a broker or a namespace no other scenario
    /// shares: a fresh container, or, on TCP and UDP, a server link on port 0, whose port the OS
    /// chooses at the server's bind and [`client_link`](Self::client_link) receives.
    ///
    /// A container reached at a port published on the host is started through
    /// [`relay::unshadowed`], so a host listener on the same port does not answer in its place, and
    /// a start that fails does so through [`startup_failed!`].
    fn start() -> impl Future<Output = Self> + Send;

    /// A link for the server, configured for this environment; called once per server instance,
    /// and for the link's `capabilities`, which the scenarios read to choose what they assert.
    /// Every link it answers declares the same capabilities. A link that binds a socket binds port
    /// 0, so no two servers, and no other process, contend for one the suite chose.
    fn link(&self) -> Self::Link;

    /// A link for a client, called once per client, after the servers it reaches are bound. The
    /// default is [`link`](Self::link)'s; an environment overrides it where it puts something
    /// between the two, such as a proxy `disrupt` cuts, or where the client has to be given the
    /// port the server's bind chose. It declares the capabilities `link` does.
    ///
    /// `server` holds the addresses the servers this client is to reach bound,
    /// `App<Bound>::addresses()` in the order they started, or `Link::bound` in the scenarios that
    /// run a server's link with no app above it. It is empty on a broker link, whose servers bind
    /// nothing. Where an `Addressed` link runs two servers, it holds the first's addresses alone.
    fn client_link(&self, server: &[BoundAddr]) -> Self::Link {
        let _ = server;
        self.link()
    }

    /// A server link as [`link`](Self::link) answers it, refusing frames over `bytes`, below the
    /// frame bound of [`client_link`](Self::client_link)'s, for the scenario in which the
    /// server's link refuses an item its caller's link carried: on TCP, `max_frame(bytes)`.
    /// `None`, the default, where the server's link has no frame bound of its own to set below
    /// its client's, a broker that enforces its bound on the publisher among them; such a link
    /// declares that scenario not applicable.
    fn link_with_max_frame(&self, bytes: u64) -> Option<Self::Link> {
        let _ = bytes;
        None
    }

    /// Severs the client's connection however the environment allows, for the recovery scenario:
    /// the calls waiting on it fail `Unavailable`, and the client connects again for the next. On
    /// a link declaring `durable_replies` the waiting call is answered instead, so a `disrupt` that
    /// severed nothing would pass unnoticed: there `disrupt` panics when it closed no connection
    /// ([`Relay::cut_for`](relay::Relay::cut_for) answers how many), and keeps the client out
    /// until the waiting call's reply is published, about three seconds after `disrupt` is called,
    /// which [`outage`](Self::outage) shows. The scenario waits [`Budget::recovery`] for it to
    /// return.
    fn disrupt(&self) -> impl Future<Output = ()> + Send;

    /// The client's outage from the last `disrupt`, observed: when its connections had closed, and
    /// when the environment first let one through again. A link declaring `durable_replies`
    /// reports it, and the recovery scenario requires the held call's answer to fall inside it, so
    /// the reply is shown to wait for a client that was gone. `None`, the default, elsewhere.
    fn outage(&self) -> Option<Outage> {
        None
    }

    /// How many connections the client's link holds open through the environment, for the
    /// client-close scenario, which requires them to end with the client's app and stay ended:
    /// `Relay::open` counts them where a relay carries the client. `None`, the default, where the
    /// environment cannot count them; UDP holds no connection to count.
    fn client_connections(&self) -> impl Future<Output = Option<usize>> + Send {
        async { None }
    }

    /// How long this environment takes, which a slow broker raises; [`Budget::default`] unless
    /// overridden.
    fn budget(&self) -> Budget {
        Budget::default()
    }

    /// The client side of `link` as the held-`cancel` scenarios read it, on a link that holds a
    /// streamed request's `cancel` until the server acknowledges its `open`: NATS, RabbitMQ, MQTT
    /// and Kafka answer the link's own probe. `None`, the default, elsewhere: a link carrying
    /// streamed requests and holding no `cancel` declares those scenarios not applicable, and so
    /// does one carrying none, whose streamed scenarios assert its startup refusal of a streamed
    /// handler.
    ///
    /// Hidden from the documentation and outside the crate's semver promise, as `ClientProbe` is:
    /// `ulo-rpc`'s test support under its `conformance-probe` feature, which the first-party broker
    /// links attach. A link that answers no probe declares the held-`cancel` scenarios not
    /// applicable.
    #[doc(hidden)]
    fn probe(link: &Self::Link) -> Option<&ClientProbe> {
        let _ = link;
        None
    }
}

/// Stamps every scenario as a `#[test]` for the broker type `$broker`, each running its scenario
/// through the broker's [`Harness::block_on`], or [`Harness::block_on_one_thread`] for the two
/// marked below.
///
/// Written once, at item level, in a test target: `conformance_suite!(Broker)` or
/// `conformance_suite!(Broker; not_applicable { test_name: "reason", .. })`. `Broker` is a type
/// implementing [`Broker`]; each reason is a string literal. Where [`Broker::PARALLEL`] or
/// [`PARALLEL_VAR`] bounds the suite, each stamped test waits for a slot before its scenario
/// starts and holds it until the scenario returns. Beside the
/// tests it defines a `static` and items named `__ulo_rpc_conformance_*`, so a second invocation
/// in the same module fails to compile.
///
/// A scenario that cannot apply to a link is declared with its reason, and stamped
/// `#[ignore = "<reason>"]`, so the test report counts it as ignored rather than passed and prints
/// the reason beside it:
///
/// ```ignore
/// # // reason: names a link type defined in the transport crate's own tests/conformance.rs
/// ulo_rpc_conformance::conformance_suite!(UdpLoopback; not_applicable {
///     recovery_after_disrupt: "UDP holds no connection to lose",
/// });
/// ```
///
/// A declared name that is no scenario fails to compile, and so does a name declared twice:
///
/// ```compile_fail
/// # use std::net::{Ipv4Addr, SocketAddr};
/// # use ulo_rpc_conformance::{Broker, OnTokio};
/// # use ulo_rpc_tcp::Tcp;
/// # struct Loopback;
/// # impl Broker for Loopback {
/// #     type Harness = OnTokio;
/// #     type Link = Tcp;
/// #     async fn start() -> Self { Loopback }
/// #     fn link(&self) -> Tcp { Tcp::new(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))) }
/// #     async fn disrupt(&self) {}
/// # }
/// ulo_rpc_conformance::conformance_suite!(Loopback; not_applicable {
///     recovery_after_disrupt: "TCP here holds no connection to lose",
///     recovery_after_disrupt: "a second reason for the same scenario",
/// });
/// ```
///
/// A scenario run on a link it does not apply to fails rather than passing, so a link leaving out
/// a declaration it needs fails too; `cargo test -- --ignored` runs the declared ones, which then
/// fail the same way.
///
/// The tests it stamps, each named on the left, and the scenario each runs:
///
/// | Test | Scenario |
/// | --- | --- |
/// | `unary_round_trip` | [`unary::round_trip`](cases::unary::round_trip) |
/// | `handler_takes_its_context` | [`unary::context_parameter`](cases::unary::context_parameter) |
/// | `domain_error_envelope` | [`errors::domain_error`](cases::errors::domain_error) |
/// | `error_handler_answers_its_own_value` | [`errors::substituted`](cases::errors::substituted) |
/// | `unencodable_reply_is_internal` | [`errors::unencodable_reply`](cases::errors::unencodable_reply) |
/// | `guard_refusal_is_forbidden` | [`errors::guard_refusal`](cases::errors::guard_refusal) |
/// | `panic_is_internal` | [`errors::panic`](cases::errors::panic) |
/// | `undecodable_payload_is_refused` | [`errors::undecodable_payload`](cases::errors::undecodable_payload) |
/// | `headers_reach_call_headers` | [`headers::reach_call_headers`](cases::headers::reach_call_headers) |
/// | `event_reaches_its_handler` | [`events::reaches_handler`](cases::events::reaches_handler) |
/// | `a_refused_event_is_never_redelivered` | [`events::refused_event_is_not_redelivered`](cases::events::refused_event_is_not_redelivered) |
/// | `an_event_carries_none_of_its_emitter_s_deadline` | [`events::emitter_s_deadline_is_not_the_event_s`](cases::events::emitter_s_deadline_is_not_the_event_s) |
/// | `an_event_emitted_in_a_cancelled_execution_is_not_sent` | [`events::cancelled_before_the_emit_is_not_sent`](cases::events::cancelled_before_the_emit_is_not_sent) |
/// | `an_event_sent_before_its_emitter_is_cancelled_is_handled` | [`events::cancelled_after_the_send_is_handled`](cases::events::cancelled_after_the_send_is_handled) |
/// | `unhandled_pattern` | [`misses::unhandled_pattern`](cases::misses::unhandled_pattern) |
/// | `unhandled_event_is_acknowledged` | [`misses::unhandled_event`](cases::misses::unhandled_event) |
/// | `server_stream_in_order` | [`streams::server_stream`](cases::streams::server_stream) |
/// | `client_stream` | [`streams::client_stream`](cases::streams::client_stream) |
/// | `client_stream_in_order` | [`streams::client_stream_in_order`](cases::streams::client_stream_in_order) |
/// | `bidi_stream` | [`streams::bidi_stream`](cases::streams::bidi_stream) |
/// | `cancel_mid_stream` | [`cancel::mid_stream`](cases::cancel::mid_stream) |
/// | `a_reply_to_a_caller_its_link_lost_cancels_disconnected` | [`cancel::reply_to_a_lost_caller`](cases::cancel::reply_to_a_lost_caller) |
/// | `a_parked_request_ends_cancelled_when_its_caller_cancels` | [`cancel::parked_request_after_cancel`](cases::cancel::parked_request_after_cancel) |
/// | `a_parked_request_ends_unavailable_when_its_handler_answers_first` | [`cancel::parked_request_after_the_answer`](cases::cancel::parked_request_after_the_answer) |
/// | `a_parked_request_ends_too_large_when_its_server_s_link_refuses_an_item` | [`cancel::parked_request_over_the_frame_bound`](cases::cancel::parked_request_over_the_frame_bound) |
/// | `a_reply_stream_its_caller_does_not_read_ends_overflow` | [`queues::reply_overflow`](cases::queues::reply_overflow) |
/// | `a_streamed_request_its_handler_does_not_read_ends_overflow` | [`queues::request_overflow`](cases::queues::request_overflow) |
/// | `deadline_ms_fires_deadline` | [`deadlines::deadline_ms`](cases::deadlines::deadline_ms) |
/// | `a_spent_deadline_ms_is_answered_timeout_with_no_handler_run` | [`deadlines::spent_deadline_ms`](cases::deadlines::spent_deadline_ms) |
/// | `client_timeout_is_timeout` | [`deadlines::client_timeout`](cases::deadlines::client_timeout) |
/// | `a_call_s_timeout_is_the_server_s_deadline` | [`deadlines::timeout_is_the_server_s_deadline`](cases::deadlines::timeout_is_the_server_s_deadline) |
/// | `a_stream_s_idle_timeout_is_per_frame` | [`deadlines::stream_idle_timeout_is_per_frame`](cases::deadlines::stream_idle_timeout_is_per_frame) |
/// | `a_stream_s_idle_timeout_ends_it_on_silence` | [`deadlines::idle_timeout_ends_a_silent_stream`](cases::deadlines::idle_timeout_ends_a_silent_stream) |
/// | `a_stream_s_deadline_is_the_server_s_deadline` | [`deadlines::stream_deadline_is_the_server_s`](cases::deadlines::stream_deadline_is_the_server_s) |
/// | `a_stream_with_neither_bound_runs_past_both` | [`deadlines::stream_with_neither_bound_runs_on`](cases::deadlines::stream_with_neither_bound_runs_on) |
/// | `a_stream_s_unbounded_idle_timeout_outlasts_the_client_s` | [`deadlines::unbounded_idle_timeout_outlasts_the_client_s`](cases::deadlines::unbounded_idle_timeout_outlasts_the_client_s) |
/// | `a_stream_s_default_idle_timeout_is_the_client_s` | [`deadlines::default_idle_timeout_is_the_client_s`](cases::deadlines::default_idle_timeout_is_the_client_s) |
/// | `a_stream_s_shorter_idle_timeout_replaces_the_client_s` | [`deadlines::shorter_idle_timeout_replaces_the_client_s`](cases::deadlines::shorter_idle_timeout_replaces_the_client_s) |
/// | `a_stream_s_zero_idle_timeout_is_refused_before_any_frame` | [`deadlines::zero_idle_timeout_is_refused_before_any_frame`](cases::deadlines::zero_idle_timeout_is_refused_before_any_frame) |
/// | `a_stream_s_longest_idle_timeout_does_not_panic` | [`deadlines::longest_idle_timeout_does_not_panic`](cases::deadlines::longest_idle_timeout_does_not_panic) |
/// | `a_call_s_zero_timeout_is_refused_before_the_server_sees_it` | [`deadlines::zero_call_timeout_is_refused_before_the_server_sees_it`](cases::deadlines::zero_call_timeout_is_refused_before_the_server_sees_it) |
/// | `a_stream_s_zero_deadline_is_refused_before_the_server_sees_it` | [`deadlines::zero_stream_deadline_is_refused_before_the_server_sees_it`](cases::deadlines::zero_stream_deadline_is_refused_before_the_server_sees_it) |
/// | `a_call_past_its_execution_s_deadline_is_refused_before_the_server_sees_it` | [`deadlines::passed_deadline_is_refused_before_the_server_sees_it`](cases::deadlines::passed_deadline_is_refused_before_the_server_sees_it) |
/// | `a_call_in_a_cancelled_execution_is_refused_before_the_server_sees_it` | [`deadlines::cancelled_execution_s_call_is_refused_before_the_server_sees_it`](cases::deadlines::cancelled_execution_s_call_is_refused_before_the_server_sees_it) |
/// | `a_call_s_deadline_is_measured_once_its_connection_is_made` | [`deadlines::measured_once_connected`](cases::deadlines::measured_once_connected) |
/// | `a_call_whose_connect_outlasts_its_deadline_is_refused_before_the_server_sees_it` | [`deadlines::connect_past_the_deadline_is_refused_before_the_server_sees_it`](cases::deadlines::connect_past_the_deadline_is_refused_before_the_server_sees_it) |
/// | `a_call_s_timer_ends_with_its_bound_after_a_blocked_connect` | [`deadlines::blocked_connect_s_timer_ends_with_its_bound`](cases::deadlines::blocked_connect_s_timer_ends_with_its_bound) |
/// | `connecting_does_not_stall_the_thread` | [`threads::connecting_does_not_stall_the_thread`](cases::threads::connecting_does_not_stall_the_thread) on one thread |
/// | `binary_payload` | [`payloads::binary`](cases::payloads::binary) |
/// | `oversized_payload` | [`payloads::oversized`](cases::payloads::oversized) |
/// | `drain` | [`drain::drain`](cases::drain::drain) |
/// | `drain_window` | [`drain::window`](cases::drain::window) |
/// | `a_call_held_past_a_spent_cap_is_answered_unavailable` | [`drain::spent_cap`](cases::drain::spent_cap) |
/// | `a_call_held_past_a_spent_cap_is_answered_unavailable_on_one_thread` | [`drain::spent_cap`](cases::drain::spent_cap) on one thread |
/// | `recovery_after_disrupt` | [`recovery::after_disrupt`](cases::recovery::after_disrupt) |
/// | `client_close` | [`client_close::client_close`](cases::client_close::client_close) |
/// | `an_event_reaches_one_instance` | [`delivery::one_instance`](cases::delivery::one_instance) |
/// | `an_every_instance_event_reaches_each_instance` | [`delivery::every_instance`](cases::delivery::every_instance) |
/// | `two_instances_answering_requests` | [`delivery::requests_across_two_instances`](cases::delivery::requests_across_two_instances) |
/// | `over_the_bound` | [`admission::over_the_bound`](cases::admission::over_the_bound) |
/// | `client_on_a_thread_without_a_runtime` | [`threads::plain_thread`](cases::threads::plain_thread) |
/// | `cancel_follows_its_request` | [`order::cancel_follows_its_request`](cases::order::cancel_follows_its_request) |
/// | `cancel_before_opened` | [`order::cancel_before_opened`](cases::order::cancel_before_opened) |
/// | `a_late_opened_releases_the_held_cancel` | [`order::late_opened`](cases::order::late_opened) |
/// | `a_held_cancel_is_dropped_when_its_hold_runs_out` | [`order::hold_runs_out`](cases::order::hold_runs_out) |
/// | `a_held_cancel_lasts_until_its_call_s_deadline` | [`order::held_until_deadline`](cases::order::held_until_deadline) |
#[macro_export]
macro_rules! conformance_suite {
    ($broker:ty $(,)?) => {
        $crate::conformance_suite!($broker; not_applicable {});
    };
    ($broker:ty; not_applicable { $($skip:ident : $why:literal),* $(,)? } $(,)?) => {
        $crate::conformance_suite!(@stamper [$] $broker; $($skip : $why),*);
    };
    (@stamper [$d:tt] $broker:ty; $($skip:ident : $why:literal),*) => {
        macro_rules! __ulo_rpc_conformance_stamp {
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
        // A declared name that is no scenario names no constant in `__ulo_rpc_conformance_scenarios`,
        // a test build or any other: the stamped functions exist in a test build alone, and a
        // doctest is none.
        $(const _: () = __ulo_rpc_conformance_scenarios::$skip;)*
        // A name declared twice is defined twice here (E0428). The stamper would match the first
        // declaration alone and drop the second's reason.
        #[allow(dead_code, non_upper_case_globals)]
        mod __ulo_rpc_conformance_declared {
            $(pub(super) const $skip: () = ();)*
        }
        $crate::conformance_suite!(@cases $broker;
            unary_round_trip => unary::round_trip,
            handler_takes_its_context => unary::context_parameter,
            domain_error_envelope => errors::domain_error,
            error_handler_answers_its_own_value => errors::substituted,
            unencodable_reply_is_internal => errors::unencodable_reply,
            guard_refusal_is_forbidden => errors::guard_refusal,
            panic_is_internal => errors::panic,
            undecodable_payload_is_refused => errors::undecodable_payload,
            headers_reach_call_headers => headers::reach_call_headers,
            event_reaches_its_handler => events::reaches_handler,
            a_refused_event_is_never_redelivered => events::refused_event_is_not_redelivered,
            an_event_carries_none_of_its_emitter_s_deadline => events::emitter_s_deadline_is_not_the_event_s,
            an_event_emitted_in_a_cancelled_execution_is_not_sent => events::cancelled_before_the_emit_is_not_sent,
            an_event_sent_before_its_emitter_is_cancelled_is_handled => events::cancelled_after_the_send_is_handled,
            unhandled_pattern => misses::unhandled_pattern,
            unhandled_event_is_acknowledged => misses::unhandled_event,
            server_stream_in_order => streams::server_stream,
            client_stream => streams::client_stream,
            client_stream_in_order => streams::client_stream_in_order,
            bidi_stream => streams::bidi_stream,
            cancel_mid_stream => cancel::mid_stream,
            a_reply_to_a_caller_its_link_lost_cancels_disconnected => cancel::reply_to_a_lost_caller,
            a_parked_request_ends_cancelled_when_its_caller_cancels => cancel::parked_request_after_cancel,
            a_parked_request_ends_unavailable_when_its_handler_answers_first => cancel::parked_request_after_the_answer,
            a_parked_request_ends_too_large_when_its_server_s_link_refuses_an_item => cancel::parked_request_over_the_frame_bound,
            a_reply_stream_its_caller_does_not_read_ends_overflow => queues::reply_overflow,
            a_streamed_request_its_handler_does_not_read_ends_overflow => queues::request_overflow,
            deadline_ms_fires_deadline => deadlines::deadline_ms,
            a_spent_deadline_ms_is_answered_timeout_with_no_handler_run => deadlines::spent_deadline_ms,
            client_timeout_is_timeout => deadlines::client_timeout,
            a_call_s_timeout_is_the_server_s_deadline => deadlines::timeout_is_the_server_s_deadline,
            a_stream_s_idle_timeout_is_per_frame => deadlines::stream_idle_timeout_is_per_frame,
            a_stream_s_idle_timeout_ends_it_on_silence => deadlines::idle_timeout_ends_a_silent_stream,
            a_stream_s_deadline_is_the_server_s_deadline => deadlines::stream_deadline_is_the_server_s,
            a_stream_with_neither_bound_runs_past_both => deadlines::stream_with_neither_bound_runs_on,
            a_stream_s_unbounded_idle_timeout_outlasts_the_client_s => deadlines::unbounded_idle_timeout_outlasts_the_client_s,
            a_stream_s_default_idle_timeout_is_the_client_s => deadlines::default_idle_timeout_is_the_client_s,
            a_stream_s_shorter_idle_timeout_replaces_the_client_s => deadlines::shorter_idle_timeout_replaces_the_client_s,
            a_stream_s_zero_idle_timeout_is_refused_before_any_frame => deadlines::zero_idle_timeout_is_refused_before_any_frame,
            a_stream_s_longest_idle_timeout_does_not_panic => deadlines::longest_idle_timeout_does_not_panic,
            a_call_s_zero_timeout_is_refused_before_the_server_sees_it => deadlines::zero_call_timeout_is_refused_before_the_server_sees_it,
            a_stream_s_zero_deadline_is_refused_before_the_server_sees_it => deadlines::zero_stream_deadline_is_refused_before_the_server_sees_it,
            a_call_past_its_execution_s_deadline_is_refused_before_the_server_sees_it => deadlines::passed_deadline_is_refused_before_the_server_sees_it,
            a_call_in_a_cancelled_execution_is_refused_before_the_server_sees_it => deadlines::cancelled_execution_s_call_is_refused_before_the_server_sees_it,
            a_call_s_deadline_is_measured_once_its_connection_is_made => deadlines::measured_once_connected,
            a_call_whose_connect_outlasts_its_deadline_is_refused_before_the_server_sees_it => deadlines::connect_past_the_deadline_is_refused_before_the_server_sees_it,
            a_call_s_timer_ends_with_its_bound_after_a_blocked_connect => deadlines::blocked_connect_s_timer_ends_with_its_bound,
            connecting_does_not_stall_the_thread => threads::connecting_does_not_stall_the_thread [block_on_one_thread],
            binary_payload => payloads::binary,
            oversized_payload => payloads::oversized,
            drain => drain::drain,
            drain_window => drain::window,
            a_call_held_past_a_spent_cap_is_answered_unavailable => drain::spent_cap,
            a_call_held_past_a_spent_cap_is_answered_unavailable_on_one_thread => drain::spent_cap [block_on_one_thread],
            recovery_after_disrupt => recovery::after_disrupt,
            client_close => client_close::client_close,
            an_event_reaches_one_instance => delivery::one_instance,
            an_every_instance_event_reaches_each_instance => delivery::every_instance,
            two_instances_answering_requests => delivery::requests_across_two_instances,
            over_the_bound => admission::over_the_bound,
            client_on_a_thread_without_a_runtime => threads::plain_thread,
            cancel_follows_its_request => order::cancel_follows_its_request,
            cancel_before_opened => order::cancel_before_opened,
            a_late_opened_releases_the_held_cancel => order::late_opened,
            a_held_cancel_is_dropped_when_its_hold_runs_out => order::hold_runs_out,
            a_held_cancel_lasts_until_its_call_s_deadline => order::held_until_deadline,
        );
    };
    (@cases $broker:ty; $($name:ident => $module:ident :: $case:ident $([$runner:ident])?),* $(,)?) => {
        static __ULO_RPC_CONFORMANCE_SLOTS: $crate::Slots = $crate::Slots::new();
        #[allow(dead_code, non_upper_case_globals)]
        mod __ulo_rpc_conformance_scenarios {
            $(pub(super) const $name: () = ();)*
        }
        $(
            __ulo_rpc_conformance_stamp!($name, fn $name() {
                let _slot = __ULO_RPC_CONFORMANCE_SLOTS.hold(<$broker as $crate::Broker>::PARALLEL);
                $crate::conformance_suite!(@run $broker, $crate::cases::$module::$case::<$broker>() $(, $runner)?);
            });
        )*
    };
    // A case runs through `Harness::block_on` unless its entry names another runner.
    (@run $broker:ty, $case:expr) => {
        $crate::conformance_suite!(@run $broker, $case, block_on)
    };
    (@run $broker:ty, $case:expr, $runner:ident) => {
        <<$broker as $crate::Broker>::Harness as $crate::Harness>::$runner($case)
    };
}
