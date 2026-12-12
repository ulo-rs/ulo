//! A Postgres or MySQL store against a server that accepts connections and never answers: the
//! default acquire timeout ends the first attempt well inside `connect_within`, so `.retries` gets
//! a second attempt, which the server sees as a second connection.
//! Planted break: `create` leaving the acquire timeout at SQLx's 30 s, as long as the default bound.
#![cfg(any(feature = "postgres", feature = "mysql"))]

use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use ulo::{App, Module, ModuleDef, ModuleIdentity};
use ulo_db::{Store, StoreModule};
use ulo_db_conformance::{Harness, OnTokio};
use ulo_db_seaorm::{SeaOrm, SeaOrmOptions};

struct Root(SeaOrmOptions);

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_value(&self.0.url.expose().clone())
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        // The default connect bound, 30 s, spelled out: the test is about the attempts inside it.
        m.import(StoreModule::<SeaOrm>::from_options(self.0.clone()).connect_within(Duration::from_secs(30)));
    }
}

/// A listener that accepts and holds every connection without a byte, and the count of them.
fn silent_server() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let port = listener.local_addr().expect("an address").port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let held = Arc::new(Mutex::new(Vec::new()));
    let count = accepted.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            held.lock().expect("held").push(stream);
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    (port, accepted)
}

#[test]
fn an_unset_acquire_timeout_leaves_retries_a_second_attempt_inside_the_bound() {
    let (port, accepted) = silent_server();
    let scheme = if cfg!(feature = "postgres") { "postgres" } else { "mysql" };
    let options: SeaOrmOptions =
        serde_json::from_value(json!({ "url": format!("{scheme}://u:pw@127.0.0.1:{port}/app") })).expect("options");
    let began = Instant::now();
    let seen = <OnTokio as Harness>::block_on(async move {
        let app = App::builder(Root(options)).runtime(<OnTokio as Harness>::runtime()).wire().expect("wires");
        let start = tokio::spawn(async move { app.connect().await.map(drop) });
        // Two connections: the first attempt timed out and the second opened its own.
        let deadline = Instant::now() + Duration::from_secs(20);
        while accepted.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        start.abort();
        accepted.load(Ordering::SeqCst)
    });
    assert!(seen >= 2, "one attempt held the connection for {:?} and no second one was made", began.elapsed());
}

/// The wait the pool is built with: 5 s when `acquire_timeout_secs` is unset, the written value
/// otherwise. Planted break: `create` leaving an unset wait to SQLx.
#[test]
fn the_pool_waits_five_seconds_for_a_connection_unless_told_otherwise() {
    let scheme = if cfg!(feature = "postgres") { "postgres" } else { "mysql" };
    <OnTokio as Harness>::block_on(async move {
        for (written, expected) in [(None, 5), (Some(9), 9)] {
            let options: SeaOrmOptions = serde_json::from_value(
                json!({ "url": format!("{scheme}://u:pw@127.0.0.1:9/app"), "acquire_timeout_secs": written }),
            )
            .expect("options");
            let connection = SeaOrm::create(&options).await.expect("a lazy pool connects nothing");
            #[cfg(feature = "postgres")]
            let waits = connection.get_postgres_connection_pool().options().get_acquire_timeout();
            #[cfg(not(feature = "postgres"))]
            let waits = connection.get_mysql_connection_pool().options().get_acquire_timeout();
            assert_eq!(waits, Duration::from_secs(expected), "acquire_timeout_secs = {written:?}");
        }
    });
}
