//! The juniper engine for `ulo-graphql`: [`Juniper<Q, M, Sub>`], bound under the SPI key,
//! `Juniper<Query, Mutation, Subscription> as dyn Engine`, and served by `ulo-graphql-http` and
//! `ulo-graphql-ws`.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-graphql = "=0.1.0-alpha.5"
//! ulo-graphql-juniper = "=0.1.0-alpha.5"
//! ulo-runtime-tokio = "=0.1.0-alpha.5"
//! juniper = "0.16"
//! serde_json = "1"
//! tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
//! ```
//!
//! juniper's `Context` is a type the schema's root types name, so the adapter resolves
//! `Q::Context` in the call's execution and hands it over as the context. The application's
//! context holds an `ExecutionRef` field and implements `AsRef<ExecutionRef>`, through which
//! [`dep`] reads. `Engine::subscribe` is built on `resolve_into_stream`. juniper reads no request
//! extensions, and the adapter drops them.
//!
//! ```
//! use juniper::{EmptyMutation, EmptySubscription, RootNode, graphql_object};
//! use ulo::scope::PerExecution;
//! use ulo::{
//!     App, Construct, ConstructError, Dependencies, ExecOptions, ExecutionRef, FromContainer, Module, ModuleDef,
//!     ModuleIdentity, Resolver,
//! };
//! use ulo_graphql::{Engine, GqlRequest};
//! use ulo_graphql_juniper::Juniper;
//!
//! /// The context, built once per call, holding the call's execution for `dep`.
//! struct Ctx {
//!     exec: ExecutionRef,
//! }
//!
//! impl juniper::Context for Ctx {}
//!
//! impl AsRef<ExecutionRef> for Ctx {
//!     fn as_ref(&self) -> &ExecutionRef {
//!         &self.exec
//!     }
//! }
//!
//! impl Construct for Ctx {
//!     type Scope = PerExecution;
//!
//!     fn dependencies(d: &mut Dependencies) {
//!         d.add::<ExecutionRef>();
//!     }
//!
//!     async fn construct(r: &Resolver<'_>) -> Result<Self, ConstructError> {
//!         Ok(Ctx { exec: ExecutionRef::from_container(r).await? })
//!     }
//! }
//!
//! struct Query;
//!
//! #[graphql_object(context = Ctx)]
//! impl Query {
//!     fn answer() -> i32 {
//!         42
//!     }
//! }
//!
//! type Api = RootNode<'static, Query, EmptyMutation<Ctx>, EmptySubscription<Ctx>>;
//!
//! /// Binds the root node and the context, and exports the engine over both.
//! struct ApiSchemaModule;
//!
//! impl Module for ApiSchemaModule {
//!     fn identity(&self) -> ModuleIdentity {
//!         ModuleIdentity::of_type::<Self>()
//!     }
//!
//!     fn register(&self, m: &mut ModuleDef<'_>) {
//!         m.value(Api::new(Query, EmptyMutation::new(), EmptySubscription::new()));
//!         m.provide::<Ctx>();
//!         m.provide::<Juniper<Query, EmptyMutation<Ctx>, EmptySubscription<Ctx>>>().also_as::<dyn Engine>(|engine| engine);
//!         m.export::<dyn Engine>();
//!     }
//! }
//!
//! #[tokio::main(flavor = "current_thread")]
//! async fn main() {
//!     let app = App::builder(ApiSchemaModule)
//!         .runtime(ulo_runtime_tokio::Tokio::current())
//!         .wire()
//!         .expect("the application wires")
//!         .connect()
//!         .await
//!         .expect("the application connects");
//!     // A transport binding does this for each request it carries.
//!     let engine = app.get::<dyn Engine>().await.expect("the engine is bound");
//!     let response = app
//!         .execute(ExecOptions::new(), async |exec| engine.execute(GqlRequest::new("{ answer }"), exec.handle()).await)
//!         .await
//!         .expect("the app accepts work");
//!     assert_eq!(response.data(), Some(&serde_json::json!({ "answer": 42 })));
//!     let _ = app.close(ulo::Signal::new("done")).await;
//! }
//! ```
//!
//! A variable of the wrong type, an `Int` given a string, is a request error here, answered before
//! any field executes. `ulo-graphql-async-graphql` answers it as an executed result carrying the
//! error with a `path`: the two engines differ, and the difference is async-graphql's (see that
//! crate's documentation).

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

use std::any::Any;
use std::marker::PhantomData;
use std::sync::Arc;

use futures::channel::mpsc;
use futures::stream::{self, BoxStream as BorrowedStream};
use futures::{SinkExt, StreamExt, future};
use juniper::executor::get_operation;
use juniper::http::{GraphQLRequest, GraphQLResponse};
use juniper::parser::parse_document_source;
use juniper::validation::rules::disable_introspection;
use juniper::validation::{MultiVisitorNil, ValidatorContext, validate_input_values, visit, visit_all_rules};
use juniper::{
    DefaultScalarValue, ExecutionError, GraphQLError, GraphQLSubscriptionType, GraphQLTypeAsync, InputValue, OperationType, RootNode,
    RuleError, Value as JuniperValue,
};
use serde_json::{Map, Value};
use ulo::scope::Auto;
use ulo::{BoxFuture, Construct, ConstructError, Dep, Dependencies, ExecutionRef, LookupError, ModuleRef, Resolver};
use ulo_graphql::{BoxStream, Engine, GqlError, GqlRequest, GqlResponse, RequestFault};

/// The root node the engine reads.
type Root<Q, M, Sub> = RootNode<'static, Q, M, Sub>;

type SchemaMarker<Q, M, Sub> = PhantomData<fn() -> (Q, M, Sub)>;

/// The engine over the root node `RootNode<'static, Q, M, Sub>`, read as a `Dep`: the application
/// binds the root node, the context type `Q::Context`, and this, `.also_as::<dyn Engine>()`.
///
/// `Q::Context` is resolved with the visibility of the module that binds the engine, inside the
/// call's execution, so it need not be exported to the module serving the endpoint. Its binding is
/// read at each call, not checked when the application wires: a context that is not bound, or
/// whose construction fails, fails each call with
/// [`Outcome::Failed`](ulo_graphql::Outcome::Failed), a 500 over HTTP, and an `error` log line.
/// The request is read, parsed and validated, and its variables coerced, before the context is
/// resolved, so a request that is a request error answers as one whatever the context; only a
/// request that would have executed answers `Failed`. The document is parsed a second time when
/// the request executes.
///
/// A variable that does not coerce and a document that does not validate are both reported as
/// [`RequestFault::Validation`], juniper reporting them alike, and so is a mutation or subscription
/// beside `EmptyMutation` or `EmptySubscription`, which juniper's own validation passes. Variables
/// that are not a GraphQL value at all are [`RequestFault::Coercion`]. The playground is juniper's
/// GraphiQL page, which the browser loads from `unpkg.com`.
///
/// A subscription answers one response per event of its root field, and sent to `execute` it is
/// [`RequestFault::Operation`]; a query or mutation sent to `subscribe` answers one response.
pub struct Juniper<Q, M, Sub> {
    pub(crate) _schema: SchemaMarker<Q, M, Sub>,
    /// The `Arc<RootNode<'static, Q, M, Sub>>`, erased: a field naming `RootNode<'static, Q, M, Sub>`
    /// would need juniper's bounds on the struct itself.
    root: Arc<dyn Any + Send + Sync>,
    module: ModuleRef,
}

impl<Q, M, Sub> Construct for Juniper<Q, M, Sub>
where
    Q: GraphQLTypeAsync<DefaultScalarValue> + Send + Sync + 'static,
    Q::TypeInfo: Send + Sync,
    Q::Context: Send + Sync + 'static,
    M: GraphQLTypeAsync<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    M::TypeInfo: Send + Sync,
    Sub: GraphQLSubscriptionType<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    Sub::TypeInfo: Send + Sync,
{
    type Scope = Auto;

    fn dependencies(d: &mut Dependencies) {
        d.add::<Dep<Root<Q, M, Sub>>>().add::<ModuleRef>();
    }

    async fn construct(r: &Resolver<'_>) -> Result<Self, ConstructError> {
        let root: Arc<Root<Q, M, Sub>> = r.dep::<Root<Q, M, Sub>>().await?.into_arc();
        Ok(Juniper { _schema: PhantomData, root, module: r.module() })
    }
}

impl<Q, M, Sub> Engine for Juniper<Q, M, Sub>
where
    Q: GraphQLTypeAsync<DefaultScalarValue> + Send + Sync + 'static,
    Q::TypeInfo: Send + Sync,
    Q::Context: Send + Sync + 'static,
    M: GraphQLTypeAsync<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    M::TypeInfo: Send + Sync,
    Sub: GraphQLSubscriptionType<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    Sub::TypeInfo: Send + Sync,
{
    fn execute(&self, req: GqlRequest, exec: ExecutionRef) -> BoxFuture<'static, GqlResponse> {
        let root = self.root();
        let module = self.module.clone();
        Box::pin(async move {
            let Some(root) = root else { return unbuilt() };
            let request = match request_of(req) {
                Ok(request) => request,
                Err(response) => return *response,
            };
            if let Err(response) = precheck(&request, &root, Lane::Execute) {
                return *response;
            }
            let context = match context::<Q::Context>(&module, &exec).await {
                Ok(context) => context,
                Err(response) => return *response,
            };
            execute(&request, &root, &context).await
        })
    }

    fn subscribe(&self, req: GqlRequest, exec: ExecutionRef) -> BoxStream<'static, GqlResponse> {
        let root = self.root();
        let module = self.module.clone();
        // `resolve_into_stream`'s stream borrows the root node, the context and the request, so
        // one future owns all three and forwards each response through a channel; polling the
        // channel beside that future drives it, with no task spawned.
        let (sender, receiver) = mpsc::channel::<GqlResponse>(0);
        let driver = drive::<Q, M, Sub>(root, module, req, exec, sender);
        stream::select(receiver, stream::once(driver).filter_map(|()| future::ready(None::<GqlResponse>))).boxed()
    }

    fn sdl(&self) -> String {
        self.root().map(|root| root.as_sdl()).unwrap_or_default()
    }

    /// juniper's `graphiql_source`.
    fn playground_html(&self, endpoint: &str, subscriptions: Option<&str>) -> Option<String> {
        Some(juniper::http::graphiql::graphiql_source(endpoint, subscriptions))
    }
}

impl<Q, M, Sub> Juniper<Q, M, Sub>
where
    Q: GraphQLTypeAsync<DefaultScalarValue> + Send + Sync + 'static,
    Q::TypeInfo: Send + Sync,
    Q::Context: Send + Sync + 'static,
    M: GraphQLTypeAsync<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    M::TypeInfo: Send + Sync,
    Sub: GraphQLSubscriptionType<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    Sub::TypeInfo: Send + Sync,
{
    /// The root node `construct` stored. `None` is unreachable, `construct` storing nothing else.
    fn root(&self) -> Option<Arc<Root<Q, M, Sub>>> {
        Arc::clone(&self.root).downcast::<Root<Q, M, Sub>>().ok()
    }
}

/// `T` from the call's execution, through the context's `ExecutionRef`.
///
/// It resolves with the execution's visibility, which is that of the module serving the endpoint
/// or the gateway; a binding only the engine's module sees is read through a field of the context
/// instead, which is resolved in the context's own module.
///
/// # Errors
///
/// The `LookupError` when `T` cannot be resolved.
///
/// ```
/// use juniper::{FieldResult, graphql_object};
/// use ulo::ExecutionRef;
/// use ulo_graphql_juniper::dep;
///
/// struct Ctx { exec: ExecutionRef }
/// impl juniper::Context for Ctx {}
/// impl AsRef<ExecutionRef> for Ctx {
///     fn as_ref(&self) -> &ExecutionRef { &self.exec }
/// }
///
/// /// Bound in the module serving the endpoint.
/// struct Clock;
/// impl Clock {
///     fn now(&self) -> i32 { 0 }
/// }
///
/// struct Query;
///
/// #[graphql_object(context = Ctx)]
/// impl Query {
///     async fn now(ctx: &Ctx) -> FieldResult<i32> {
///         Ok(dep::<Clock>(ctx).await?.now())
///     }
/// }
/// ```
pub async fn dep<T: ?Sized + Send + Sync + 'static>(ctx: &impl AsRef<ExecutionRef>) -> Result<Dep<T>, LookupError> {
    ctx.as_ref().get::<T>().await
}

/// One subscription: the context, then `resolve_into_stream`, each event forwarded to `sender`
/// until the client stops reading.
async fn drive<Q, M, Sub>(
    root: Option<Arc<Root<Q, M, Sub>>>,
    module: ModuleRef,
    req: GqlRequest,
    exec: ExecutionRef,
    mut sender: mpsc::Sender<GqlResponse>,
) where
    Q: GraphQLTypeAsync<DefaultScalarValue> + Send + Sync + 'static,
    Q::TypeInfo: Send + Sync,
    Q::Context: Send + Sync + 'static,
    M: GraphQLTypeAsync<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    M::TypeInfo: Send + Sync,
    Sub: GraphQLSubscriptionType<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    Sub::TypeInfo: Send + Sync,
{
    let Some(root) = root else {
        let _ = sender.send(unbuilt()).await;
        return;
    };
    let request = match request_of(req) {
        Ok(request) => request,
        Err(response) => {
            let _ = sender.send(*response).await;
            return;
        }
    };
    if let Err(response) = precheck(&request, &root, Lane::Subscribe) {
        let _ = sender.send(*response).await;
        return;
    }
    let context = match context::<Q::Context>(&module, &exec).await {
        Ok(context) => context,
        Err(response) => {
            let _ = sender.send(*response).await;
            return;
        }
    };
    let resolved = juniper::http::resolve_into_stream(&request, &*root, &*context).await;
    let mut events = match resolved {
        Err(GraphQLError::NotSubscription) => {
            let response = execute(&request, &root, &context).await;
            let _ = sender.send(response).await;
            return;
        }
        Err(error) => {
            let _ = sender.send(response_of(Err(error))).await;
            return;
        }
        Ok((_, errors)) if !errors.is_empty() => {
            let errors = errors.iter().map(error_of).collect();
            let _ = sender.send(GqlResponse::executed(Value::Null, errors)).await;
            return;
        }
        Ok((JuniperValue::Object(fields), _)) => {
            let streams: Vec<BorrowedStream<'_, GqlResponse>> = fields
                .into_iter()
                .map(|(name, value)| match value {
                    JuniperValue::Scalar(values) => values.map(move |event| event_response(&name, event)).boxed(),
                    _ => stream::once(future::ready(GqlResponse::executed(field(&name, Value::Null), Vec::new()))).boxed(),
                })
                .collect();
            stream::select_all(streams)
        }
        Ok(_) => {
            let _ = sender.send(GqlResponse::executed(Value::Null, Vec::new())).await;
            return;
        }
    };
    while let Some(response) = events.next().await {
        if sender.send(response).await.is_err() {
            return;
        }
    }
}

/// The context, resolved in `exec` with the engine module's visibility. A context that cannot be
/// built is answered `Failed`: nothing executed, and the fault is the server's.
async fn context<C: Send + Sync + 'static>(module: &ModuleRef, exec: &ExecutionRef) -> Result<Dep<C>, Box<GqlResponse>> {
    module.with_execution(exec).get::<C>().await.map_err(|error| {
        tracing::error!(%error, "the GraphQL context could not be built");
        Box::new(GqlResponse::failed(vec![GqlError::new("the request's context could not be built")]))
    })
}

/// juniper's request for `req`. juniper reads no request extensions, and they are dropped.
fn request_of(req: GqlRequest) -> Result<GraphQLRequest<DefaultScalarValue>, Box<GqlResponse>> {
    let variables = match req.variables {
        Some(variables) => match serde_json::from_value::<InputValue<DefaultScalarValue>>(Value::Object(variables)) {
            Ok(variables) => Some(variables),
            // serde's text would quote the value refused; the caller is told which member failed.
            Err(_) => {
                let errors = vec![GqlError::new("`variables` is not a GraphQL value")];
                return Err(Box::new(GqlResponse::request_fault(RequestFault::Coercion, errors)));
            }
        },
        None => None,
    };
    Ok(GraphQLRequest::new(req.query, req.operation_name, variables))
}

/// Which engine call a request arrived through, which decides what [`precheck`] refuses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    /// `Engine::execute`, which `juniper::execute` serves and which refuses a subscription.
    Execute,
    /// `Engine::subscribe`, which runs a query or a mutation through `Engine::execute`'s path.
    Subscribe,
}

/// The checks `juniper::execute` and `juniper::resolve_into_stream` make before they touch the
/// context, run first and alone: the document parses and validates against the schema, selects one
/// operation, and the variables coerce. A request failing any of them is answered with its own
/// request fault, so a context that cannot be built answers `Failed` only for a request that would
/// have executed. The same document is parsed again when the request then executes.
///
/// Two refusals juniper makes only once it holds the context are made here too. On
/// [`Lane::Execute`] a subscription is refused as `juniper::execute` refuses it, an `Operation`
/// fault. And an operation whose root type the schema lacks, a mutation beside `EmptyMutation` or a
/// subscription beside `EmptySubscription`, is refused as a `Validation` fault: juniper's
/// validation lets it through and its executor then panics looking the root type up.
fn precheck<Q, M, Sub>(request: &GraphQLRequest<DefaultScalarValue>, root: &Root<Q, M, Sub>, lane: Lane) -> Result<(), Box<GqlResponse>>
where
    Q: GraphQLTypeAsync<DefaultScalarValue> + Send + Sync + 'static,
    Q::TypeInfo: Send + Sync,
    Q::Context: Send + Sync + 'static,
    M: GraphQLTypeAsync<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    M::TypeInfo: Send + Sync,
    Sub: GraphQLSubscriptionType<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    Sub::TypeInfo: Send + Sync,
{
    let refuse = |error| Box::new(response_of(Err::<(JuniperValue<DefaultScalarValue>, Vec<ExecutionError<DefaultScalarValue>>), _>(error)));
    let document = parse_document_source(&request.query, &root.schema).map_err(|error| refuse(GraphQLError::from(error)))?;
    {
        let mut rules = ValidatorContext::new(&root.schema, &document);
        visit_all_rules(&mut rules, &document);
        if root.introspection_disabled {
            visit(&mut MultiVisitorNil.with(disable_introspection::factory()), &mut rules, &document);
        }
        let errors = rules.into_errors();
        if !errors.is_empty() {
            return Err(refuse(GraphQLError::ValidationError(errors)));
        }
    }
    let operation = get_operation(&document, request.operation_name.as_deref()).map_err(refuse)?;
    let kind = operation.item.operation_type;
    if lane == Lane::Execute && kind == OperationType::Subscription {
        return Err(refuse(GraphQLError::IsSubscription));
    }
    let unsupported = match kind {
        OperationType::Query => None,
        OperationType::Mutation => root.schema.concrete_mutation_type().is_none().then_some("Schema is not configured for mutations."),
        OperationType::Subscription => root.schema.concrete_subscription_type().is_none().then_some("Schema is not configured for subscriptions."),
    };
    if let Some(message) = unsupported {
        return Err(refuse(GraphQLError::ValidationError(vec![RuleError::new(message, &[operation.span.start])])));
    }
    let errors = validate_input_values(&request.variables(), operation, &root.schema);
    if errors.is_empty() { Ok(()) } else { Err(refuse(GraphQLError::ValidationError(errors))) }
}

/// `request` executed through `juniper::execute`, whose `GraphQLError` names the fault that
/// `GraphQLResponse` keeps private.
async fn execute<Q, M, Sub>(request: &GraphQLRequest<DefaultScalarValue>, root: &Root<Q, M, Sub>, context: &Q::Context) -> GqlResponse
where
    Q: GraphQLTypeAsync<DefaultScalarValue> + Send + Sync + 'static,
    Q::TypeInfo: Send + Sync,
    Q::Context: Send + Sync + 'static,
    M: GraphQLTypeAsync<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    M::TypeInfo: Send + Sync,
    Sub: GraphQLSubscriptionType<DefaultScalarValue, Context = Q::Context> + Send + Sync + 'static,
    Sub::TypeInfo: Send + Sync,
{
    let variables = request.variables();
    response_of(juniper::execute(&request.query, request.operation_name.as_deref(), root, &variables, context).await)
}

/// The fault of a request juniper stopped before execution. juniper reports a variable that does
/// not coerce as a `ValidationError`, as it reports a document that does not validate, so
/// `Coercion` is not told apart here; the draft gives both 422.
fn fault_of(error: &GraphQLError) -> RequestFault {
    match error {
        GraphQLError::ParseError(_) => RequestFault::Syntax,
        GraphQLError::ValidationError(_) => RequestFault::Validation,
        _ => RequestFault::Operation,
    }
}

/// juniper's result as a `GqlResponse`: an `Err` is a request that failed before execution.
fn response_of(result: Result<(JuniperValue<DefaultScalarValue>, Vec<ExecutionError<DefaultScalarValue>>), GraphQLError>) -> GqlResponse {
    let fault = result.as_ref().err().map(fault_of);
    let response = GraphQLResponse::from_result(result);
    let mut json = serde_json::to_value(&response).unwrap_or(Value::Null);
    let errors: Vec<GqlError> = json
        .get_mut("errors")
        .map(Value::take)
        .and_then(|errors| serde_json::from_value(errors).ok())
        .unwrap_or_default();
    match fault {
        None => {
            let data = json.get_mut("data").map(Value::take).unwrap_or(Value::Null);
            GqlResponse::executed(data, errors)
        }
        Some(fault) if errors.is_empty() => GqlResponse::request_fault(fault, vec![GqlError::new("the request could not be executed")]),
        Some(fault) => GqlResponse::request_fault(fault, errors),
    }
}

/// One subscription event of the root field `name`.
fn event_response(name: &str, event: Result<JuniperValue<DefaultScalarValue>, ExecutionError<DefaultScalarValue>>) -> GqlResponse {
    match event {
        Ok(value) => GqlResponse::executed(field(name, serde_json::to_value(&value).unwrap_or(Value::Null)), Vec::new()),
        Err(error) => GqlResponse::executed(field(name, Value::Null), vec![error_of(&error)]),
    }
}

/// `{name: value}`.
fn field(name: &str, value: Value) -> Value {
    let mut data = Map::new();
    data.insert(name.to_owned(), value);
    Value::Object(data)
}

/// One error as the specification's response format writes it, which juniper's serialization of
/// `ExecutionError` follows.
fn error_of(error: &ExecutionError<DefaultScalarValue>) -> GqlError {
    serde_json::to_value(error)
        .and_then(serde_json::from_value::<GqlError>)
        .unwrap_or_else(|_| GqlError::new(error.error().message()))
}

/// The answer for a root node `construct` did not store, which cannot happen.
fn unbuilt() -> GqlResponse {
    GqlResponse::failed(vec![GqlError::new("the GraphQL engine is not built")])
}
