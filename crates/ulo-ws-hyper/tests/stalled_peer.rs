//! A client over TCP that stops reading while its answers are written: once the socket's buffers
//! are full and the peer has taken nothing for `pong_timeout`, the connection ends as `Lost`, and
//! its slot under `max_connections` goes to the next connection.

mod support;

use std::time::Duration;

use serde_json::json;
use ulo::{Dep, Module, ModuleDef, ModuleIdentity, controller, handlers};
use ulo_ws::{Connection, DisconnectReason, OnDisconnect, Payload};

use support::{Record, Running, hang_up, next_json, send_json};

/// Why each connection ended.
#[derive(Clone)]
struct Ended(Record<DisconnectReason>);

#[controller]
struct Stall {
    ended: Dep<Ended>,
}

#[handlers]
#[ulo_ws::gateway(
    path = "/stall",
    port = own,
    max_connections = 1,
    ping_interval = ulo::Bound::Unbounded,
    pong_timeout = ulo::Bound::After(Duration::from_millis(300))
)]
impl Stall {
    /// `n` bytes of text.
    #[ulo_ws::message("large")]
    fn large(&self, n: Payload<usize>) -> String {
        "x".repeat(n.0)
    }

    #[ulo_ws::message("echo")]
    fn echo(&self, text: Payload<String>) -> String {
        text.0
    }
}

impl OnDisconnect for Stall {
    async fn on_disconnect(&self, _: &Connection, why: DisconnectReason) {
        self.ended.0.push(why);
    }
}

struct Root(Ended);

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.value(self.0.clone());
        m.controller::<Stall>();
    }
}

/// 32 MiB of answers, past what loopback's send and receive buffers hold together, so the
/// server's write is left pending for as long as the client does not read.
#[tokio::test]
async fn a_peer_that_stops_reading_ends_as_lost_at_pong_timeout_and_frees_its_slot() {
    let ended = Ended(Record::new());
    let app = Running::start(Root(ended.clone()), ulo_ws_hyper::Server::new("127.0.0.1:0")).await;
    let mut stalled = app.connect("/stall", &[]).await;
    for id in 1..=8 {
        send_json(&mut stalled, &json!({ "event": "large", "id": id, "data": 4 * 1024 * 1024 })).await;
    }
    assert_eq!(ended.0.at_least(1, "the stalled connection's end").await, vec![DisconnectReason::Lost]);

    let mut next = app.connect("/stall", &[]).await;
    send_json(&mut next, &json!({ "event": "echo", "id": 1, "data": "admitted" })).await;
    assert_eq!(next_json(&mut next).await, json!({ "id": 1, "data": "admitted" }));
    hang_up(next).await;
    drop(stalled);
    app.stop().await;
}
