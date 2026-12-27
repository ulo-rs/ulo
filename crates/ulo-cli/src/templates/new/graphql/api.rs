//! The GraphQL schema and the module that binds its engine. A project has one schema: a feature
//! adds its query object to `Query`.

use async_graphql::{EmptyMutation, EmptySubscription, MergedObject, Schema};
use ulo::{injectable, module};
use ulo_graphql::Engine;
use ulo_graphql_async_graphql::AsyncGraphql;

use crate::greetings::graphql::GreetingsQuery;
use crate::greetings::{GreetingsModule, GreetingsService};

#[derive(Default, MergedObject)]
pub struct Query(GreetingsQuery);

pub type Api = Schema<Query, EmptyMutation, EmptySubscription>;

/// Built once per GraphQL request, and read by a resolver as `ctx.data::<Dep<Gql>>()`.
#[injectable(execution)]
pub struct Gql;

/// A resolver reaches what this module exports and nothing else, so a service a query looks up is
/// re-exported here; one that is missing fails the field at run time.
#[module(
    imports = [GreetingsModule],
    providers = [
        Gql,
        with = || -> Api { Schema::new(Query::default(), EmptyMutation, EmptySubscription) },
        AsyncGraphql<Api, Gql> as dyn Engine,
    ],
    exports = [dyn Engine, reexport GreetingsService],
)]
pub struct ApiModule;
