//! One gateway type registered by two modules, each under its own `.at(prefix)`: each
//! registration is a gateway of its own, its connect handler paired with the message handlers its
//! own registration mounted, so each path answers through its own module's handlers, and a
//! broadcast to the gateway type reaches the connections of both.

mod support;

use serde_json::json;
use ulo::{Dep, Module, ModuleDef, ModuleIdentity, controller, handlers};
use ulo_ws::{BroadcastError, Rooms, WsCx, WsModule};

use support::{Running, hang_up, next_json, send_json};

#[controller]
struct Chat;

#[handlers]
#[ulo_ws::gateway(path = "/chat")]
impl Chat {
    /// The module whose registration mounted the handler answering.
    #[ulo_ws::message("who")]
    fn who(&self, cx: WsCx) -> String {
        cx.exec().handler().map(|info| info.module_name().to_string()).unwrap_or_default()
    }

    /// To every connection of `Chat`, whichever registration it reached.
    #[ulo_ws::message("shout")]
    async fn shout(&self, rooms: Dep<Rooms>) -> Result<(), BroadcastError> {
        rooms.gateway::<Chat>().to_all().emit("heard", "shout").await
    }
}

struct Left;

impl Module for Left {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Chat>().at("/left");
    }
}

struct Right;

impl Module for Right {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Chat>().at("/right");
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.import(WsModule::for_root());
        m.import(Left);
        m.import(Right);
    }
}

#[tokio::test]
async fn each_registration_of_one_gateway_answers_through_its_own_module_s_handlers() {
    let app = Running::start(Root, ulo_http_hyper::Server::new("127.0.0.1:0")).await;
    for (path, module) in [("/left/chat", "Left"), ("/right/chat", "Right")] {
        let mut socket = app.connect(path, &[]).await;
        send_json(&mut socket, &json!({ "event": "who", "id": 1 })).await;
        assert_eq!(next_json(&mut socket).await, json!({ "id": 1, "data": module }), "{path}");
        hang_up(socket).await;
    }
    app.stop().await;
}

#[tokio::test]
async fn a_broadcast_to_the_gateway_type_reaches_every_registration() {
    let app = Running::start(Root, ulo_http_hyper::Server::new("127.0.0.1:0")).await;
    let mut left = app.connect("/left/chat", &[]).await;
    let mut right = app.connect("/right/chat", &[]).await;
    // A reply proves each connection is registered before the broadcast goes out.
    for socket in [&mut left, &mut right] {
        send_json(socket, &json!({ "event": "who", "id": 1 })).await;
        next_json(socket).await;
    }
    send_json(&mut left, &json!({ "event": "shout" })).await;
    for (path, socket) in [("/left/chat", &mut left), ("/right/chat", &mut right)] {
        assert_eq!(next_json(socket).await, json!({ "event": "heard", "data": "shout" }), "{path}");
    }
    hang_up(left).await;
    hang_up(right).await;
    app.stop().await;
}
