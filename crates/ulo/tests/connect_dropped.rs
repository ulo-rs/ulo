//! A `connect()` future dropped before it answers. The `App<Wired>` it consumed drops with it, so
//! the drop is the app's: the phase moves to `Closed`, a handle the walk handed out answers
//! `Closed` for a lookup and for an execution, and no hook runs, the destroy hooks of what had
//! initialized included.

#[macro_use]
mod common;

use std::sync::{Arc, Mutex, PoisonError};

use common::*;
use ulo::{App, ExecOptions, LookupError, ModuleRef};

struct A;
struct S1;
struct S2;

/// The `ModuleRef` a singleton was handed while the walk ran, kept past the drop.
type Kept = Arc<Mutex<Option<ModuleRef>>>;

#[tokio::test]
async fn a_dropped_connect_closes_the_app_and_runs_no_destroy_hook() {
    watchdog();
    let log = Log::new();
    let gate = Gate::new(false);
    let kept: Kept = Arc::new(Mutex::new(None));
    let (l, g, k) = (log.clone(), Arc::clone(&gate), Arc::clone(&kept));
    let app = App::builder(Mod::<A>::new(move |m| {
        let (init, destroy, held) = (l.clone(), l.clone(), l.clone());
        let k = Arc::clone(&k);
        m.singleton(move |here: ModuleRef| {
            *k.lock().unwrap_or_else(PoisonError::into_inner) = Some(here);
            async { S1 }
        })
        .on_init(move || {
            let log = init.clone();
            async move {
                log.push("s1 init");
                Ok::<(), Boom>(())
            }
        })
        .on_destroy(move || {
            let log = destroy.clone();
            async move { log.push("s1 destroy") }
        });
        let g = Arc::clone(&g);
        m.singleton(|| async { S2 }).on_init(move || {
            let (log, gate) = (held.clone(), Arc::clone(&g));
            async move {
                log.push("s2 init");
                gate.pass().await;
                Ok::<(), Boom>(())
            }
        });
    }))
    .wire()
    .expect("the graph wires");

    let mut connecting = Box::pin(app.connect());
    tokio::select! {
        _ = connecting.as_mut() => panic!("connect answered though `S2`'s init hook waits at its gate"),
        () = until(&log, "s2 init") => {}
    }
    drop(connecting);
    gate.open();

    let here = kept.lock().unwrap_or_else(PoisonError::into_inner).take().expect("`S1` was built and kept its `ModuleRef`");
    assert!(matches!(here.get::<S1>().await, Err(LookupError::Closed { .. })), "a lookup after the drop answers `Closed`");
    assert!(here.execute(ExecOptions::new(), async |_| ()).await.is_err(), "an execution after the drop is refused");
    assert_eq!(log.events(), ["s1 init", "s2 init"], "the drop runs no hook, `S1`'s destroy hook included");
}

/// Waits until `log` holds `event`, on the real clock.
async fn until(log: &Log, event: &str) {
    let deadline = std::time::Instant::now() + PATIENCE;
    while !log.has(event) {
        assert!(std::time::Instant::now() < deadline, "`{event}` was never logged: {:?}", log.events());
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}
