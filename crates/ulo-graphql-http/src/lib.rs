//! GraphQL over HTTP for `ulo`: the endpoint, a controller mounted `.at(config.path)`, so HTTP
//! guards, interceptors and pre-dispatch entries apply to it as to any route; the
//! GraphQL-over-HTTP status rules; the engine's playground; and, with
//! [`GraphqlConfig::subscriptions`], the graphql-transport-ws gateway of `ulo-graphql-ws`.
//!
//! Start from [`GraphqlModule::for_root`] and [`GraphqlConfig::at`]. The engine comes from an
//! engine crate, `ulo-graphql-async-graphql` or `ulo-graphql-juniper`, or an `ulo_graphql::Engine`
//! of the application's own:
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-graphql = "=0.1.0-alpha.5"
//! ulo-graphql-http = "=0.1.0-alpha.5"
//! # The engine; the example below stands one in.
//! ulo-graphql-async-graphql = "=0.1.0-alpha.5"
//! ulo-ws = "=0.1.0-alpha.5"
//! futures-util = "0.3"
//! ```
//!
//! # Cargo features
//!
//! - `subscriptions` (default): [`GraphqlConfig::subscriptions`] and
//!   [`GraphqlConfig::connection_init_timeout`], which bring `ulo-graphql-ws` and the WebSocket
//!   transport. `default-features = false` serves GraphQL over HTTP alone, with no WebSocket crate
//!   in the tree.
//!
//! # A first endpoint
//!
//! `GraphqlModule`'s controllers read the engine from their own module, which sees its imports'
//! exports and not its importer's bindings, so [`GraphqlConfig::engine_from`] names the module
//! binding the engine and `GraphqlModule` imports it. The gateway also needs `WsModule` imported
//! once by the application.
//!
//! ```
//! use ulo::{App, Module, ModuleDef, ModuleIdentity};
//! use ulo_graphql::Engine;
//! use ulo_graphql_http::{GraphqlConfig, GraphqlModule};
//! # use ulo::{BoxFuture, ExecutionRef};
//! # use ulo_graphql::{BoxStream, GqlRequest, GqlResponse};
//! # /// The engine an engine crate provides, `AsyncGraphql<ApiSchema, GqlContext>` for one.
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
//!
//! /// Binds the engine and exports it as `dyn Engine`.
//! struct ApiSchemaModule;
//!
//! impl Module for ApiSchemaModule {
//!     fn identity(&self) -> ModuleIdentity {
//!         ModuleIdentity::of_type::<Self>()
//!     }
//!
//!     fn register(&self, m: &mut ModuleDef<'_>) {
//!         m.value(ApiEngine).also_as::<dyn Engine>(|engine| engine);
//!         m.export::<dyn Engine>();
//!     }
//! }
//!
//! struct AppModule;
//!
//! impl Module for AppModule {
//!     fn identity(&self) -> ModuleIdentity {
//!         ModuleIdentity::of_type::<Self>()
//!     }
//!
//!     fn register(&self, m: &mut ModuleDef<'_>) {
//!         m.import(ulo_ws::WsModule::for_root());
//!         m.import(GraphqlModule::for_root(
//!             GraphqlConfig::at("/graphql").subscriptions("/graphql/ws").engine_from(ApiSchemaModule),
//!         ));
//!     }
//! }
//!
//! let app = App::builder(AppModule).wire().expect("the application wires");
//! # drop(app);
//! ```
//!
//! # Statuses
//!
//! The statuses follow the GraphQL-over-HTTP working draft (`spec/GraphQLOverHTTP.md` at
//! `d027fa2`, 2026-09-28), read as a shape rather than a contract: the draft is unfinished and
//! every status in it is a SHOULD. A request that executed answers 200, errors included. One that
//! failed before execution answers 400 when its JSON body or its document does not parse, and 422
//! when it is not a well-formed GraphQL request (JSON the server cannot accept, a number past
//! `f64` or nesting past 128, included, as `Json<T>` answers it), fails validation, names no
//! operation that can be determined, or carries variables that cannot be coerced. A request the
//! server could not run, its context failing to build, answers 500.
//!
//! The response media type is negotiated from `Accept`: a request with no `Accept` reads as
//! accepting `application/graphql-response+json`, and the statuses are the same under either JSON
//! type; a legacy client, one accepting `application/json` and not
//! `application/graphql-response+json`, gets `application/json` on a 2xx and
//! `application/graphql-response+json` otherwise, as the draft has it. An `Accept` naming neither
//! is refused 406, a POST whose body is not `application/json` 415, and a GET whose operation is a
//! mutation, or whose type the scan cannot tell, 405 with `Allow`, each through the error handlers as the router's refusals are. The
//! draft's 294 for a result with both `data` and `errors` is not used: an executed request answers
//! 200.
//!
//! The endpoint finds the mutation by scanning the document, not with the engine's parser, so a GET
//! executes only a document the scan positively reads as a query or subscription. One it cannot
//! classify is refused 405 as a mutation is, because an engine may read it as one: async-graphql
//! runs `mutationM{..}`, a keyword with no space before the name, as the mutation `M`. A valid
//! query the scan cannot read, one with a list of strings written `[""" "]`, needs a POST.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

mod controller;
mod module;
mod playground;

pub use module::{GraphqlConfig, GraphqlModule};
