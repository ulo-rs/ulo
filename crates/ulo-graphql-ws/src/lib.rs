//! GraphQL subscriptions over graphql-transport-ws: [`GraphqlWs`], one hand-written
//! `ulo_ws::Gateway` over `ulo_graphql::Engine::subscribe`, for every engine.
//!
//! `ulo-graphql-http`'s `GraphqlConfig::subscriptions(path)` mounts [`GraphqlWs`] at `path`, and
//! `GraphqlConfig::connection_init_timeout` sets its timeout, bound as an [`InitTimeout`], whose
//! constructor refuses a zero bound. That is the usual way to serve it, and an application then
//! names this crate only for [`ConnectionInit`]. A module mounts the gateway itself as a
//! controller, beside an import of `WsModule` and of the module exporting the engine:
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.3"
//! ulo-graphql = "=0.1.0-alpha.3"
//! ulo-graphql-ws = "=0.1.0-alpha.3"
//! ulo-ws = "=0.1.0-alpha.3"
//! futures-util = "0.3"
//! ```
//!
//! ```
//! use std::time::Duration;
//! use ulo::{App, Bound, Module, ModuleDef, ModuleIdentity};
//! use ulo_graphql_ws::{GraphqlWs, InitTimeout};
//! # use ulo::{BoxFuture, ExecutionRef};
//! # use ulo_graphql::{BoxStream, Engine, GqlRequest, GqlResponse};
//! # struct ApiEngine;
//! # impl Engine for ApiEngine {
//! #     fn execute(&self, _: GqlRequest, _: ExecutionRef) -> BoxFuture<'static, GqlResponse> {
//! #         Box::pin(async { GqlResponse::executed(ulo_graphql::json::Value::Null, Vec::new()) })
//! #     }
//! #     fn subscribe(&self, _: GqlRequest, _: ExecutionRef) -> BoxStream<'static, GqlResponse> {
//! #         Box::pin(futures_util::stream::empty())
//! #     }
//! #     fn sdl(&self) -> String { String::new() }
//! #     fn playground_html(&self, _: &str, _: Option<&str>) -> Option<String> { None }
//! # }
//! # /// Binds an engine and exports it as `dyn Engine`.
//! # struct ApiSchemaModule;
//! # impl Module for ApiSchemaModule {
//! #     fn identity(&self) -> ModuleIdentity { ModuleIdentity::of_type::<Self>() }
//! #     fn register(&self, m: &mut ModuleDef<'_>) {
//! #         m.value(ApiEngine).also_as::<dyn Engine>(|engine| engine);
//! #         m.export::<dyn Engine>();
//! #     }
//! # }
//!
//! struct Subscriptions;
//!
//! impl Module for Subscriptions {
//!     fn identity(&self) -> ModuleIdentity {
//!         ModuleIdentity::of_type::<Self>()
//!     }
//!
//!     fn register(&self, m: &mut ModuleDef<'_>) {
//!         m.import(ulo_ws::WsModule::for_root());
//!         m.import(ApiSchemaModule);
//!         m.try_value(InitTimeout::new(Bound::After(Duration::from_secs(10))));
//!         m.controller::<GraphqlWs>().at("/graphql/ws");
//!     }
//! }
//!
//! let app = App::builder(Subscriptions).wire().expect("the application wires");
//! # drop(app);
//! ```
//!
//! # The protocol
//!
//! The protocol's `connection_init`, `ping` and `pong` carry no `id` while expecting an answer, and
//! its `complete` from the client cancels an operation, so `#[ulo_ws::message]`'s envelope does
//! not fit. The gateway owns the subprotocol check (a handshake that echoed none closes 4406),
//! `connection_init` once (a second closes 4429) with its payload kept in the session,
//! `connection_ack`, a `subscribe` before the ack closing 4401, a duplicate `id` closing 4409, an
//! unparseable message closing 4400, an init missing `connection_init_timeout` closing 4408 (1001
//! when the timer refuses the wait, having shut down), `ping` answered with `pong`, one execution
//! per `subscribe` writing `next` items and `complete` or `error`, and `complete` from the client
//! cancelling that execution with `ClientCancelled`.
//!
//! Authorization happens at connect. A connect guard runs once per connection, the operations a
//! client subscribes afterwards run past it, and no `Ws` guard, interceptor or error handler runs
//! per `subscribe`; a resolver that needs authorization decides it for itself, from what its
//! execution carries, the `connection_init` payload in [`ConnectionInit`] included.

#![warn(missing_docs)]

mod gateway;

/// The JSON object [`ConnectionInit::payload`] answers, `serde_json`'s own types, re-exported so a
/// guard reading the payload names them with no `serde_json` dependency of its own.
pub mod json {
    #[doc(no_inline)]
    pub use serde_json::{Map, Value};
}

pub use gateway::{ConnectionInit, GraphqlWs, InitTimeout, InitTimeoutError};
