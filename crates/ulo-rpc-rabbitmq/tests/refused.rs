//! A broker refusing the first connect fails the start as `Bind`, carrying the broker's error, in
//! the time the refusal takes: the first connection is made without lapin's auto-recovery, which
//! would retry it sixteen times on a backoff past 30 s. The address is a port that refuses
//! connections, so no broker is needed.

use std::error::Error;
use std::io::ErrorKind;
use std::time::{Duration, Instant};

use ulo::{App, Module, ModuleDef, ModuleIdentity, Signal, StartupError};
use ulo_rpc::Server;
use ulo_rpc_conformance::relay::refusing_addr;
use ulo_rpc_rabbitmq::RabbitMq;
use ulo_runtime_tokio::Tokio;

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        let _ = m;
    }
}

/// A loopback port that refuses connections for as long as the test runs.
fn refusing_port() -> u16 {
    refusing_addr().port()
}

/// How long a refusal may take to report; a refused loopback connect answers in milliseconds.
const PROMPT: Duration = Duration::from_secs(2);

/// The link's `connect_within`: a connect that is neither refused nor answered fails at it.
const WITHIN: Duration = Duration::from_secs(5);

#[tokio::test(flavor = "multi_thread")]
async fn a_broker_refusing_the_first_connect_fails_the_start_as_bind_at_once() {
    let app = App::builder(Root).runtime(Tokio::current()).wire().expect("the app wires").connect().await.expect("the app connects");
    let port = refusing_port();
    let serving = RabbitMq::url(format!("amqp://guest:guest@127.0.0.1:{port}/%2f")).connect_within(WITHIN);
    let started = Instant::now();
    // A wait past `connect_within` that `listen` does not end is the failure this bounds.
    let listened = tokio::time::timeout(WITHIN * 2, app.bind(Server::new(serving)).listen()).await;
    let elapsed = started.elapsed();
    let error = match listened {
        Err(_) => panic!("`listen` against a refusing port did not return within {:?}", WITHIN * 2),
        Ok(Ok(app)) => {
            let _ = app.handle().close(Signal::new("refused")).await;
            panic!("a server listened against a port that refuses connections");
        }
        Ok(Err(error)) => error,
    };
    assert!(!ulo::is_permanent(&error), "a refused broker is marked permanent, though a later start may reach it: {error}");
    let StartupError::Bind { source, .. } = error else { panic!("expected a `Bind` failure, got: {error}") };
    let cause = source.original();
    let mut link: Option<&(dyn Error + 'static)> = Some(cause);
    let refused = std::iter::from_fn(|| {
        let current = link?;
        link = current.source();
        Some(current)
    })
    .filter_map(|error| error.downcast_ref::<std::io::Error>())
    .any(|io| io.kind() == ErrorKind::ConnectionRefused);
    assert!(refused, "the `Bind` does not carry the broker's `ConnectionRefused`: {cause}");
    assert!(elapsed < PROMPT, "the refusal took {elapsed:?}, past {PROMPT:?}");
}
