//! A refused connect fails `listen` and a client's call as refused whenever lapin records the
//! refusal. lapin connects on its `lapin-io-loop` thread while the caller marks the connection
//! `Connecting` and then queues the protocol header with the reply it waits for; a refusal that
//! thread records between those two steps rejects no reply, and lapin's own connect then waits
//! forever. A subscriber on lapin's trace events builds that interleaving: it holds the TCP
//! connect until the caller is about to queue the header, and holds the header until the
//! `io_loop` span has ended, which is after the refusal is recorded. The address is a port that
//! refuses connections, so no broker is needed.

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::io::ErrorKind;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use ulo::{App, Module, ModuleDef, ModuleIdentity, Signal, StartupError};
use ulo_rpc::{RpcClient, Server};
use ulo_rpc_conformance::relay::refusing_addr;
use ulo_rpc_rabbitmq::RabbitMq;
use ulo_runtime_tokio::Tokio;

/// The lapin and amq-protocol trace messages the gate holds at. A lapin that renames one leaves
/// the interleaving unbuilt, which each test reports.
const CONNECTING: &str = "Connecting.";
const QUEUING_HEADER: &str = "Sending protocol header to server";
const IO_LOOP: &str = "io_loop";

/// How long the gate holds a thread for the other to reach its step before letting it go.
const HOLD: Duration = Duration::from_secs(10);

/// The link's bound: past it a hung connect fails as `ConnectTimedOut`, not as refused. It is
/// under the client's 5 s call timeout, so a hung client connect fails as the link's.
const WITHIN: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Step {
    /// No test is running; nothing is held.
    #[default]
    Idle,
    /// The next connect is held at its TCP connect.
    Armed,
    /// The caller is held at queuing the header until the connect thread has ended.
    Queuing,
    /// The connect thread ended while the header was held.
    Built,
}

#[derive(Default)]
struct Gate {
    next_span: AtomicU64,
    io_loops: Mutex<HashSet<u64>>,
    step: Mutex<Step>,
    moved: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Gate {
    fn step(&self) -> Step {
        *lock(&self.step)
    }

    fn set(&self, step: Step) {
        *lock(&self.step) = step;
        self.moved.notify_all();
    }

    /// Holds the calling thread while the step is `held`, for up to `HOLD`.
    fn hold_while(&self, held: Step) {
        let step = lock(&self.step);
        let _ = self.moved.wait_timeout_while(step, HOLD, |step| *step == held);
    }
}

struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl Subscriber for &'static Gate {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        let id = self.next_span.fetch_add(1, Ordering::SeqCst) + 1;
        if span.metadata().name() == IO_LOOP {
            lock(&self.io_loops).insert(id);
        }
        Id::from_u64(id)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        match message.0.as_str() {
            CONNECTING => self.hold_while(Step::Armed),
            QUEUING_HEADER if self.step() == Step::Armed => {
                self.set(Step::Queuing);
                self.hold_while(Step::Queuing);
            }
            _ => {}
        }
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, span: &Id) {
        if self.step() == Step::Queuing && lock(&self.io_loops).contains(&span.into_u64()) {
            self.set(Step::Built);
        }
    }
}

/// The process's gate, installed as the global subscriber at first use: lapin's connect thread is
/// one it starts, so a subscriber scoped to the test's thread would not see it.
fn gate() -> &'static Gate {
    static GATE: OnceLock<&'static Gate> = OnceLock::new();
    GATE.get_or_init(|| {
        let gate: &'static Gate = Box::leak(Box::default());
        tracing::subscriber::set_global_default(gate).expect("no other subscriber is installed in this test binary");
        gate
    })
}

/// Runs `test` with the next connect held into the interleaving, one test at a time, and answers
/// its output once the interleaving is seen to have been built.
fn interleaved<T, F: Future<Output = T>>(test: impl FnOnce() -> F) -> T {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _one = lock(&ONE_AT_A_TIME);
    let gate = gate();
    gate.set(Step::Armed);
    // Two workers: the gate holds one inside lapin's connect while another drives the IO that
    // lapin's connect thread waits on.
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("a tokio runtime");
    let output = runtime.block_on(test());
    let reached = gate.step();
    gate.set(Step::Idle);
    assert_eq!(reached, Step::Built, "the refusal was not recorded while the header was held, so the interleaving was not built");
    output
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        let _ = m;
    }
}

fn refusing() -> RabbitMq {
    RabbitMq::url(format!("amqp://guest:guest@{}/%2f", refusing_addr())).connect_within(WITHIN)
}

/// Whether `error`'s chain holds an `io::Error` of kind `ConnectionRefused`.
fn refused(error: &(dyn Error + 'static)) -> bool {
    let mut link = Some(error);
    std::iter::from_fn(|| {
        let current = link?;
        link = current.source();
        Some(current)
    })
    .filter_map(|error| error.downcast_ref::<std::io::Error>())
    .any(|io| io.kind() == ErrorKind::ConnectionRefused)
}

/// How long lapin's own connect is given to answer in the interleaving; one that answers does so
/// as the held caller is let go, in milliseconds.
const UNANSWERED: Duration = Duration::from_secs(2);

/// lapin's own connect, in the interleaving the tests below build, does not answer. Where it
/// answers, the tests below pass without the link's own connect and no longer show that it is
/// needed: a lapin that rejects the queued header, or traces the header before it marks the
/// connection `Connecting`, fails this test instead.
#[test]
fn lapin_s_own_connect_does_not_answer_in_the_interleaving() {
    let answered = interleaved(|| async {
        let uri = format!("amqp://guest:guest@{}/%2f", refusing_addr());
        tokio::time::timeout(UNANSWERED, lapin::Connection::connect(&uri, lapin::ConnectionProperties::default())).await.ok()
    });
    if let Some(answer) = answered {
        panic!("lapin's own connect answered in the interleaving, so the tests below do not show the link's connect is needed: {answer:?}");
    }
}

#[test]
fn a_refusal_recorded_while_the_header_is_queued_fails_listen_as_refused() {
    let error = interleaved(|| async {
        let app = App::builder(Root).runtime(Tokio::current()).wire().expect("the app wires").connect().await.expect("the app connects");
        match app.bind(Server::new(refusing())).listen().await {
            Ok(app) => {
                let _ = app.handle().close(Signal::new("refused")).await;
                panic!("a server listened against a port that refuses connections");
            }
            Err(error) => error,
        }
    });
    let StartupError::Bind { source, .. } = error else { panic!("expected a `Bind` failure, got: {error}") };
    let cause = source.original();
    assert!(refused(cause), "the `Bind` does not carry the broker's `ConnectionRefused`: {cause}");
}

#[test]
fn a_refusal_recorded_while_the_header_is_queued_fails_a_client_call_as_refused() {
    let failed = interleaved(|| async {
        let client = RpcClient::new(refusing(), Arc::new(Tokio::current())).expect("the link is usable");
        client.request::<_, u32>("refused.call", &()).await.expect_err("a call answered against a port that refuses connections")
    });
    // The call carries the link's error as text: the operating system's own for a refusal.
    assert_eq!(failed.kind(), ulo_rpc::ErrorKind::Unavailable, "{failed:?}");
    assert!(failed.message().contains("Connection refused"), "the call does not carry the broker's refusal: {failed:?}");
}
