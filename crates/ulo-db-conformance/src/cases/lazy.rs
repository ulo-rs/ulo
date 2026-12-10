use std::time::Duration;

use ulo_db::Store;
use ulo_health::HealthModule;

use crate::cases::{PATIENT, Root, bounded, builder, closed, connecting, describe, readiness, readiness_reads, store, store_reads};
use crate::{Host, report};

/// How long a lazy start may take with the store out: it builds the client and waits for nothing.
const START: Duration = Duration::from_secs(5);

/// `.lazy()` keeps readiness false until the first ping. Planted break: readiness set true before
/// the first ping.
///
/// With the host's options cut, a lazy module and the health module start: the connect succeeds in
/// under five seconds, well inside the module's twenty-second bound, since a lazy start waits for
/// no ping. Readiness then reads false and the store's check reads down, at once and for as long as
/// the outage lasts, because no ping has succeeded. Restored, the store's check and readiness turn
/// up within the host's recovery budget. A check that answers up before its first successful ping
/// reads up during the outage.
pub async fn waits_for_the_first_ping<H: Host>() {
    let host = H::start().await;
    if let Some(reason) = host.capabilities().why_not_lazy_start() {
        if <H::Store as Store>::create_connects(&host.options()) {
            refuses_lazy::<H>(&host);
            return;
        }
        crate::skipped("lazy_readiness_waits_for_the_first_ping", "lazy_start", reason);
        return;
    }
    assert!(
        !<H::Store as Store>::create_connects(&host.options()),
        "the host declares `.lazy()` for `{}`, whose `create` connects for the host's options, and which therefore refuses it",
        <H::Store as Store>::NAME
    );
    let budget = host.budget();

    host.cut().await;
    let module = host.lazily(bounded::<H>(host.options(), PATIENT));
    let (outcome, took) =
        connecting(builder::<H>(Root::new().import(module).import(HealthModule::new())), "a lazy app with the store out").await;
    let app = outcome.unwrap_or_else(|error| {
        panic!("a lazy app with the store out was refused after {took:?}; a lazy start waits for no ping: {}", report(&error))
    });
    assert!(took < START, "a lazy app with the store out took {took:?} to connect: the start waited for the store");

    let readiness = readiness(&app).await;
    let first = readiness.readiness().await;
    assert!(!first.is_up(), "readiness read true before the store's first successful ping: {}", describe(&first));
    assert_eq!(
        store_reads::<H::Store>(&first, false),
        Some(true),
        "the store's check did not read down before its first successful ping: {}",
        describe(&first)
    );
    let (turned_up, during) = readiness_reads::<H>(&readiness, true, budget.settle).await;
    assert!(!turned_up, "readiness turned true with the store still out: {}", describe(&during));

    host.restore().await;
    let (up, after) = readiness_reads::<H>(&readiness, true, budget.recovery).await;
    assert!(up, "readiness did not turn true within {:?} of the store's restore: {}", budget.recovery, describe(&after));
    closed(app, "the lazy app").await;
}

/// On a host declared without `lazy_start` whose options make `create` connect, `.lazy()` is
/// refused at `wire`, naming the store. Planted break: the registration accepting `.lazy()` on such
/// options.
fn refuses_lazy<H: Host>(host: &H) {
    let name = <H::Store as Store>::NAME;
    match builder::<H>(Root::new().import(store::<H>(host.options()).lazy())).wire() {
        Ok(_) => panic!("`.lazy()` wired on `{name}` options whose `create` connects"),
        Err(error) => {
            let text = report(&error);
            assert!(
                text.contains(&format!("the {name} store module cannot be lazy")),
                "`.lazy()` on `{name}` options whose `create` connects was refused otherwise: {text}"
            );
        }
    }
}
