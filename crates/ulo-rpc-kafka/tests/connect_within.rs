//! `connect_within` bounds a server's `listen`. No broker is needed here: a zero bound is refused
//! by `prepare`, which reaches none, and a `listen` on a port nothing answers runs to its bound.
//! The link's own tests hold an assignment past the bound against a broker (`link.rs`,
//! `own_consumers`).

use std::time::Duration;

use ulo::{App, Module, ModuleDef, ModuleIdentity};
use ulo_rpc::{Link, Pattern, Subscription};
use ulo_rpc_kafka::{ConnectTimedOut, Kafka};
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

/// Planted break: `prepare` not reading `connect_within`.
#[tokio::test(flavor = "multi_thread")]
async fn a_zero_connect_within_is_refused_by_prepare() {
    let app = App::builder(Root).runtime(Tokio::current()).wire().expect("the app wires").connect().await.expect("the app connects");
    let mut zero = Kafka::brokers("127.0.0.1:1").connect_within(Duration::ZERO);
    let refused = zero.prepare(&app.handle()).await.err().unwrap_or_else(|| panic!("`prepare` accepted a zero `connect_within`"));
    assert!(refused.to_string().contains("`connect_within` is zero"), "the refusal names the setting: {refused}");

    let mut short = Kafka::brokers("127.0.0.1:1").connect_within(Duration::from_millis(1));
    short.prepare(&app.handle()).await.unwrap_or_else(|refused| panic!("`prepare` refused a nonzero `connect_within`: {refused}"));
}

/// A `listen` past its bound names the brokers as the setting is reported, an entry keeping the
/// scheme that the list librdkafka takes drops. Planted break: `listen` building
/// `ConnectTimedOut` from that list.
#[tokio::test(flavor = "multi_thread")]
async fn a_listen_past_connect_within_names_the_brokers_as_set() {
    let app = App::builder(Root).runtime(Tokio::current()).wire().expect("the app wires").connect().await.expect("the app connects");
    let within = Duration::from_millis(50);
    let mut link = Kafka::brokers("plaintext://127.0.0.1:1").connect_within(within);
    link.prepare(&app.handle()).await.unwrap_or_else(|refused| panic!("`prepare` refused the link: {refused}"));

    let error = match link.listen(&[Subscription::from(Pattern::from("orders"))]).await {
        Ok(_) => panic!("`listen` returned with no broker to answer it"),
        Err(error) => error,
    };
    let timed_out = error.downcast_ref::<ConnectTimedOut>().unwrap_or_else(|| panic!("`listen` failed otherwise: {error}"));
    assert_eq!((timed_out.link(), timed_out.within(), timed_out.address()), ("Kafka", within, "plaintext://127.0.0.1:1"), "{error}");
}
