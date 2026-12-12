//! The async-graphql engine behind `ulo_graphql::Engine`: a query's round trip, the three outcomes
//! a response carries, the per-execution context, a subscription's responses, and the schema and
//! playground the HTTP binding serves.
//!
//! The outcome decides the HTTP status, so each test asserts it, with the fields of the errors and
//! not their text. Every call runs under a real-clock deadline.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_graphql::{Context, EmptyMutation, Object, Schema, Subscription};
use futures_util::StreamExt;
use futures_util::stream;
use serde_json::{Map, Value, json};
use ulo::scope::PerExecution;
use ulo::{App, Construct, ConstructError, Dep, Dependencies, ExecOptions, Module, ModuleDef, ModuleIdentity, Resolver};
use ulo_graphql::{Engine, GqlRequest, GqlResponse, Location, Outcome, PathSegment, RequestFault};
use ulo_graphql_async_graphql::AsyncGraphql;

const PATIENCE: Duration = Duration::from_secs(10);

static NEXT_CONTEXT: AtomicU32 = AtomicU32::new(1);

/// Built once per execution; the number says which execution a resolver ran in.
struct Gql {
    id: u32,
}

impl Construct for Gql {
    type Scope = PerExecution;

    fn dependencies(_: &mut Dependencies) {}

    async fn construct(_: &Resolver<'_>) -> Result<Self, ConstructError> {
        Ok(Gql { id: NEXT_CONTEXT.fetch_add(1, Ordering::SeqCst) })
    }
}

/// A context the container cannot build.
struct Broken;

impl Construct for Broken {
    type Scope = PerExecution;

    fn dependencies(_: &mut Dependencies) {}

    async fn construct(_: &Resolver<'_>) -> Result<Self, ConstructError> {
        Err(ConstructError::failed(std::io::Error::other("no context")))
    }
}

struct Query;

#[Object]
impl Query {
    async fn hello(&self, name: Option<String>) -> String {
        format!("hello {}", name.unwrap_or_else(|| "world".into()))
    }

    async fn answer(&self) -> i32 {
        42
    }

    /// A non-null field that fails: the error nulls the whole `data`.
    async fn fail(&self) -> async_graphql::Result<i32> {
        Err("refused".into())
    }

    /// A nullable field that fails: the rest of `data` survives.
    async fn soft_fail(&self) -> async_graphql::Result<Option<i32>> {
        Err("refused".into())
    }

    async fn context_id(&self, ctx: &Context<'_>) -> async_graphql::Result<u32> {
        Ok(ctx.data::<Dep<Gql>>()?.id)
    }
}

struct Subscriptions;

#[Subscription]
impl Subscriptions {
    async fn ticks(&self) -> impl futures_util::Stream<Item = i32> {
        stream::iter(1..=3)
    }

    async fn countdown(&self, from: i32) -> impl futures_util::Stream<Item = i32> {
        stream::iter((1..=from).rev())
    }
}

type Api = Schema<Query, EmptyMutation, Subscriptions>;

fn schema() -> Api {
    Schema::new(Query, EmptyMutation, Subscriptions)
}

/// Binds the schema, the context `C` and the engine over both, as `dyn Engine`.
struct Root<C>(std::marker::PhantomData<fn() -> C>);

impl<C: Construct> Module for Root<C> {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.value(schema());
        m.provide::<C>();
        m.provide::<AsyncGraphql<Api, C>>().also_as::<dyn Engine>(|engine| engine);
    }
}

async fn within<F: std::future::Future>(what: &str, fut: F) -> F::Output {
    tokio::time::timeout(PATIENCE, fut).await.unwrap_or_else(|_| panic!("{what} did not finish within {PATIENCE:?}"))
}

/// Connects an app over context `C`, runs `f` against the engine inside a fresh execution each
/// time it asks for one, and closes the app.
async fn with_engine<C, F>(f: F)
where
    C: Construct,
    F: AsyncFnOnce(&App<ulo::Connected>, Dep<dyn Engine>),
{
    let app = App::builder(Root::<C>(std::marker::PhantomData))
        .runtime(ulo_runtime_tokio::Tokio::current())
        .wire()
        .unwrap_or_else(|error| panic!("the app wires: {error}"))
        .connect()
        .await
        .unwrap_or_else(|error| panic!("the app connects: {error}"));
    let engine = app.get::<dyn Engine>().await.expect("the engine is bound");
    within("the test body", f(&app, engine)).await;
    let _ = within("the app's close", app.close(ulo::Signal::new("test"))).await;
}

async fn execute(app: &App<ulo::Connected>, engine: &Dep<dyn Engine>, request: GqlRequest) -> GqlResponse {
    within("the execution", app.execute(ExecOptions::new(), async |exec| engine.execute(request, exec.handle()).await)).await.expect("the app accepts an execution")
}

fn vars(value: Value) -> Option<Map<String, Value>> {
    value.as_object().cloned()
}

#[tokio::test]
async fn a_query_round_trips_with_its_variables_and_the_named_operation() {
    with_engine::<Gql, _>(async |app, engine| {
        let request = GqlRequest {
            query: "query Greet($n: String) { hello(name: $n) } query Other { answer }".into(),
            operation_name: Some("Greet".into()),
            variables: vars(json!({ "n": "ulo" })),
            extensions: None,
        };
        let response = execute(app, &engine, request).await;
        assert_eq!(response.outcome(), Outcome::Executed);
        assert_eq!(response.data(), Some(&json!({ "hello": "hello ulo" })));
        assert!(response.errors().is_empty());

        let other = GqlRequest { operation_name: Some("Other".into()), ..GqlRequest::new("query Greet { hello } query Other { answer }") };
        let response = execute(app, &engine, other).await;
        assert_eq!(response.data(), Some(&json!({ "answer": 42 })), "the operation name picks which of two runs");
    })
    .await;
}

/// A field that fails after execution began is an executed response: its error names the field
/// by `path` and the document by `location`.
#[tokio::test]
async fn a_field_error_is_an_executed_response_naming_its_path_and_location() {
    with_engine::<Gql, _>(async |app, engine| {
        let response = execute(app, &engine, GqlRequest::new("{ answer softFail }")).await;
        assert_eq!(response.outcome(), Outcome::Executed);
        assert_eq!(response.errors().len(), 1);
        assert_eq!(response.errors()[0].path, [PathSegment::Field("softFail".into())]);
        assert_eq!(response.errors()[0].locations, [Location { line: 1, column: 10 }]);

        let response = execute(app, &engine, GqlRequest::new("{ answer fail }")).await;
        assert_eq!(response.outcome(), Outcome::Executed, "a non-null field's failure nulls `data` and is still an executed request");
        assert_eq!(response.data(), Some(&Value::Null));
        assert_eq!(response.errors()[0].path, [PathSegment::Field("fail".into())]);
    })
    .await;
}

/// A document that does not parse or validate, or an operation name it does not hold, fails before
/// execution: `RequestError`, no `data`, and errors that name no field.
#[tokio::test]
async fn a_request_that_fails_before_execution_is_a_request_error_with_no_data() {
    with_engine::<Gql, _>(async |app, engine| {
        let cases = [
            ("a syntax error", GqlRequest::new("{ answer"), RequestFault::Syntax),
            ("an unknown field", GqlRequest::new("{ nope }"), RequestFault::Validation),
            (
                "an unknown operation",
                GqlRequest { operation_name: Some("Missing".into()), ..GqlRequest::new("query A { answer }") },
                RequestFault::Operation,
            ),
            ("two operations and no name", GqlRequest::new("query A { answer } query B { answer }"), RequestFault::Operation),
        ];
        for (what, request, fault) in cases {
            let response = execute(app, &engine, request).await;
            assert_eq!(response.outcome(), Outcome::RequestError, "{what}");
            assert_eq!(response.fault(), Some(fault), "{what}");
            assert_eq!(response.data(), None, "{what}: no `data` key at all");
            assert!(!response.errors().is_empty(), "{what}");
            assert!(response.errors().iter().all(|error| error.path.is_empty()), "{what}: a request error names no field");
        }
    })
    .await;
}

/// A required variable the request leaves out is a fault in the request, which GraphQL's
/// variable coercion raises before execution begins: `RequestError`, no `data`. async-graphql
/// reports it at the field that reads the variable, with a `path`, so the adapter checks the
/// operation's variable definitions itself.
#[tokio::test]
async fn a_missing_required_variable_is_a_request_error() {
    with_engine::<Gql, _>(async |app, engine| {
        let response = execute(app, &engine, GqlRequest::new("query A($n: String!) { hello(name: $n) }")).await;
        assert_eq!(response.outcome(), Outcome::RequestError);
        assert_eq!(response.fault(), Some(RequestFault::Coercion));
        assert_eq!(response.data(), None);
        assert!(response.errors().iter().all(|error| error.path.is_empty()));
    })
    .await;
}

/// What tells a request error from an executed response is where the fault was raised, not whether
/// its error names a field: a validation error is a request error, a resolver's error with a
/// `path` is executed, and the three ways a variable fails coercion before execution are request
/// errors in a query and in a subscription alike, while a variable with a default, or a supplied
/// one, is not.
#[tokio::test]
async fn a_fault_is_a_request_error_by_where_it_was_raised_not_by_its_path() {
    with_engine::<Gql, _>(async |app, engine| {
        let unknown = execute(app, &engine, GqlRequest::new("{ nope }")).await;
        assert_eq!(unknown.outcome(), Outcome::RequestError, "a validation error");

        let resolver = execute(app, &engine, GqlRequest::new("{ softFail }")).await;
        assert_eq!(resolver.outcome(), Outcome::Executed, "a resolver's error");
        assert_eq!(resolver.fault(), None, "an executed request names no fault");
        assert_eq!(resolver.errors()[0].path, [PathSegment::Field("softFail".into())]);

        let null = GqlRequest { variables: vars(json!({ "n": null })), ..GqlRequest::new("query A($n: String!) { hello(name: $n) }") };
        assert_eq!(execute(app, &engine, null).await.outcome(), Outcome::RequestError, "null for a non-null type");

        let defaulted = execute(app, &engine, GqlRequest::new("query A($n: String! = \"x\") { hello(name: $n) }")).await;
        assert_eq!(defaulted.outcome(), Outcome::Executed, "a default covers an absent variable");
        let nullable = execute(app, &engine, GqlRequest::new("query A($n: String) { hello(name: $n) }")).await;
        assert_eq!(nullable.outcome(), Outcome::Executed, "a nullable variable may be absent");
        let given = GqlRequest { variables: vars(json!({ "n": "ada" })), ..GqlRequest::new("query A($n: String!) { hello(name: $n) }") };
        assert_eq!(execute(app, &engine, given).await.data(), Some(&json!({ "hello": "hello ada" })));

        let named = GqlRequest {
            operation_name: Some("B".into()),
            ..GqlRequest::new("query A($n: String!) { hello(name: $n) } query B { answer }")
        };
        assert_eq!(execute(app, &engine, named).await.outcome(), Outcome::Executed, "only the selected operation's variables count");

        let missing = GqlRequest::new("subscription S($from: Int!) { countdown(from: $from) }");
        let events = app
            .execute(ExecOptions::new(), async |exec| within("the stream", engine.subscribe(missing, exec.handle()).collect::<Vec<_>>()).await)
            .await
            .expect("an execution");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].outcome(), Outcome::RequestError, "a missing variable in a subscription");
        assert_eq!(events[0].fault(), Some(RequestFault::Coercion));
        assert_eq!(events[0].data(), None);

        let supplied = GqlRequest { variables: vars(json!({ "from": 2 })), ..GqlRequest::new("subscription S($from: Int!) { countdown(from: $from) }") };
        let events = app
            .execute(ExecOptions::new(), async |exec| within("the stream", engine.subscribe(supplied, exec.handle()).collect::<Vec<_>>()).await)
            .await
            .expect("an execution");
        assert_eq!(events.iter().map(GqlResponse::data).collect::<Vec<_>>(), [Some(&json!({ "countdown": 2 })), Some(&json!({ "countdown": 1 }))]);
    })
    .await;
}

/// The context is built in the call's execution, once, and shared by every resolver in it; a
/// second call is a second execution with a context of its own.
#[tokio::test]
async fn the_context_is_built_per_execution_and_read_through_the_resolver() {
    with_engine::<Gql, _>(async |app, engine| {
        let both = app
            .execute(ExecOptions::new(), async |exec| {
                let first = engine.execute(GqlRequest::new("{ contextId }"), exec.handle()).await;
                let second = engine.execute(GqlRequest::new("{ contextId }"), exec.handle()).await;
                (first, second)
            })
            .await
            .expect("an execution");
        let id = |response: &GqlResponse| response.data().and_then(|data| data["contextId"].as_u64()).expect("a context id");
        assert_eq!(id(&both.0), id(&both.1), "one execution, one context");

        let other = execute(app, &engine, GqlRequest::new("{ contextId }")).await;
        assert_ne!(id(&other), id(&both.0), "another execution builds its own");
    })
    .await;
}

/// A context the container cannot build is the server's fault: `Failed`, no `data`, and the
/// message does not carry the cause.
#[tokio::test]
async fn a_context_that_cannot_be_built_is_failed_and_not_a_request_error() {
    with_engine::<Broken, _>(async |app, engine| {
        let response = execute(app, &engine, GqlRequest::new("{ answer }")).await;
        assert_eq!(response.outcome(), Outcome::Failed);
        assert_eq!(response.data(), None);
        assert_eq!(response.errors().len(), 1);
        assert!(!response.errors()[0].message.contains("no context"), "the construction's own message stays out of the response");

        let streamed: Vec<GqlResponse> = within("the stream", async {
            let stream = app.execute(ExecOptions::new(), async |exec| engine.subscribe(GqlRequest::new("subscription { ticks }"), exec.handle())).await.expect("an execution");
            stream.collect().await
        })
        .await;
        assert_eq!(streamed.len(), 1);
        assert_eq!(streamed[0].outcome(), Outcome::Failed, "a subscription fails the same way");
    })
    .await;
}

/// A subscription answers one executed response per event; a query sent to `subscribe` answers
/// once, and a request that fails before execution answers one `RequestError` and ends.
#[tokio::test]
async fn a_subscription_yields_one_response_per_event() {
    with_engine::<Gql, _>(async |app, engine| {
        let collect = |request: GqlRequest| {
            let engine = engine.clone();
            async move {
                within("the stream", async {
                    app.execute(ExecOptions::new(), async |exec| engine.subscribe(request, exec.handle()).collect::<Vec<_>>().await).await.expect("an execution")
                })
                .await
            }
        };

        let events = collect(GqlRequest::new("subscription { ticks }")).await;
        let data: Vec<Option<&Value>> = events.iter().map(GqlResponse::data).collect();
        assert_eq!(data, [Some(&json!({ "ticks": 1 })), Some(&json!({ "ticks": 2 })), Some(&json!({ "ticks": 3 }))]);
        assert!(events.iter().all(|event| event.outcome() == Outcome::Executed));

        let once = collect(GqlRequest::new("{ answer }")).await;
        assert_eq!(once.len(), 1);
        assert_eq!(once[0].data(), Some(&json!({ "answer": 42 })));

        let refused = collect(GqlRequest::new("subscription { nope }")).await;
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].outcome(), Outcome::RequestError);
        assert_eq!(refused[0].fault(), Some(RequestFault::Validation), "an unknown field in a subscription");
        assert_eq!(refused[0].data(), None);
    })
    .await;
}

/// The schema as SDL names what the application declared, and the playground page is given the
/// endpoint and, when there is one, the subscription path.
#[tokio::test]
async fn the_sdl_names_the_schema_and_the_playground_is_given_both_paths() {
    with_engine::<Gql, _>(async |_app, engine| {
        let sdl = engine.sdl();
        assert!(sdl.contains("type Query") && sdl.contains("contextId") && sdl.contains("type Subscriptions"), "{sdl}");

        // Neither path contains the other, so each is found only where the page was given it.
        let page = engine.playground_html("/query-endpoint", Some("/live-endpoint")).expect("async-graphql has a playground");
        assert!(page.contains("/query-endpoint") && page.contains("/live-endpoint"), "the page connects to both paths");
        let without = engine.playground_html("/query-endpoint", None).expect("a playground without subscriptions");
        assert!(without.contains("/query-endpoint") && !without.contains("/live-endpoint"));
    })
    .await;
}

/// A request the engine can refuse from the document alone is answered as that refusal when the
/// context cannot be built: a syntax error, a missing required variable and an operation name the
/// document does not hold are the client's fault and say so, where a valid request is the server's
/// and is `Failed`.
#[tokio::test]
async fn a_request_refused_by_its_document_is_not_hidden_by_a_context_that_cannot_be_built() {
    with_engine::<Broken, _>(async |app, engine| {
        let syntax = execute(app, &engine, GqlRequest::new("{ ")).await;
        assert_eq!(syntax.outcome(), Outcome::RequestError);
        assert_eq!(syntax.fault(), Some(RequestFault::Syntax));
        assert_eq!(syntax.data(), None);

        let missing = execute(app, &engine, GqlRequest::new("query A($n: String!) { hello(name: $n) }")).await;
        assert_eq!(missing.outcome(), Outcome::RequestError);
        assert_eq!(missing.fault(), Some(RequestFault::Coercion));

        let unknown = execute(app, &engine, GqlRequest { operation_name: Some("Missing".into()), ..GqlRequest::new("query A { answer }") }).await;
        assert_eq!(unknown.outcome(), Outcome::RequestError);
        assert_eq!(unknown.fault(), Some(RequestFault::Operation));

        let valid = execute(app, &engine, GqlRequest::new("{ answer }")).await;
        assert_eq!(valid.outcome(), Outcome::Failed, "a request that would have executed is the server's fault");
    })
    .await;
}
