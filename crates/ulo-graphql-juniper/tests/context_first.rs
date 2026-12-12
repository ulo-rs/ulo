//! A context the container cannot build does not hide what the request itself got wrong: a
//! document that does not parse, one the schema refuses, a variable that does not coerce and an
//! operation the call or the schema cannot run are answered as request errors, and only a request
//! that would have executed is `Failed`.

use std::time::Duration;

use futures::StreamExt;
use juniper::{EmptyMutation, EmptySubscription, RootNode, graphql_object};
use ulo::scope::PerExecution;
use ulo::{App, Construct, ConstructError, Dependencies, ExecOptions, Module, ModuleDef, ModuleIdentity, Resolver};
use ulo_graphql::{Engine, GqlRequest, GqlResponse, Outcome, RequestFault};
use ulo_graphql_juniper::Juniper;

const PATIENCE: Duration = Duration::from_secs(10);

/// A context the container cannot build.
struct Ctx;

impl juniper::Context for Ctx {}

impl Construct for Ctx {
    type Scope = PerExecution;

    fn dependencies(_: &mut Dependencies) {}

    async fn construct(_: &Resolver<'_>) -> Result<Self, ConstructError> {
        Err(ConstructError::failed(std::io::Error::other("no context")))
    }
}

struct Query;

#[graphql_object(context = Ctx)]
impl Query {
    fn answer() -> i32 {
        42
    }

    fn hello(name: String) -> String {
        name
    }
}

type Mutation = EmptyMutation<Ctx>;
type Subscription = EmptySubscription<Ctx>;
type Api = RootNode<'static, Query, Mutation, Subscription>;

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.value::<Api>(RootNode::new(Query, Mutation::new(), Subscription::new()));
        m.provide::<Ctx>();
        m.provide::<Juniper<Query, Mutation, Subscription>>().also_as::<dyn Engine>(|engine| engine);
    }
}

async fn within<F: std::future::Future>(what: &str, fut: F) -> F::Output {
    tokio::time::timeout(PATIENCE, fut).await.unwrap_or_else(|_| panic!("{what} did not finish within {PATIENCE:?}"))
}

async fn connected() -> App<ulo::Connected> {
    App::builder(Root)
        .runtime(ulo_runtime_tokio::Tokio::current())
        .wire()
        .unwrap_or_else(|error| panic!("the app wires: {error}"))
        .connect()
        .await
        .unwrap_or_else(|error| panic!("the app connects: {error}"))
}

async fn execute(app: &App<ulo::Connected>, request: GqlRequest) -> GqlResponse {
    let engine = app.get::<dyn Engine>().await.expect("the engine is bound");
    within("the execution", app.execute(ExecOptions::new(), async |exec| engine.execute(request, exec.handle()).await)).await.expect("an execution")
}

#[tokio::test]
async fn a_request_the_engine_refuses_is_not_hidden_by_a_context_that_cannot_be_built() {
    let app = connected().await;
    let cases = [
        ("a syntax error", GqlRequest::new("{ "), RequestFault::Syntax),
        ("an unknown field", GqlRequest::new("{ nope }"), RequestFault::Validation),
        ("a missing required variable", GqlRequest::new("query A($n: String!) { hello(name: $n) }"), RequestFault::Validation),
        (
            "an unknown operation",
            GqlRequest { operation_name: Some("Missing".into()), ..GqlRequest::new("query A { answer }") },
            RequestFault::Operation,
        ),
        ("a subscription sent to execute", GqlRequest::new("subscription { nope }"), RequestFault::Operation),
        ("a mutation the schema has no root for", GqlRequest::new("mutation { nope }"), RequestFault::Validation),
    ];
    for (what, request, fault) in cases {
        let response = execute(&app, request).await;
        assert_eq!(response.outcome(), Outcome::RequestError, "{what}");
        assert_eq!(response.fault(), Some(fault), "{what}");
    }
    let valid = execute(&app, GqlRequest::new("{ answer }")).await;
    assert_eq!(valid.outcome(), Outcome::Failed, "a request that would have executed is the server's fault");
    let _ = within("the app's close", app.close(ulo::Signal::new("test"))).await;
}

#[tokio::test]
async fn a_subscription_the_engine_refuses_is_not_hidden_by_a_context_that_cannot_be_built() {
    let app = connected().await;
    let engine = app.get::<dyn Engine>().await.expect("the engine is bound");
    for document in ["{ nope }", "subscription { nope }"] {
        let streamed: Vec<GqlResponse> = within("the stream", async {
            let stream = app.execute(ExecOptions::new(), async |exec| engine.subscribe(GqlRequest::new(document), exec.handle())).await.expect("an execution");
            stream.collect().await
        })
        .await;
        assert_eq!(streamed.len(), 1, "{document}");
        assert_eq!(streamed[0].outcome(), Outcome::RequestError, "{document}");
        assert_eq!(streamed[0].fault(), Some(RequestFault::Validation), "{document}");
    }
    let _ = within("the app's close", app.close(ulo::Signal::new("test"))).await;
}
