//! The async-graphql engine for `ulo-graphql`: [`AsyncGraphql<S, C>`], bound under the SPI key,
//! `AsyncGraphql<ApiSchema, GqlContext> as dyn Engine`, and served by `ulo-graphql-http` and
//! `ulo-graphql-ws`.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.6"
//! ulo-graphql = "=0.1.0-alpha.6"
//! ulo-graphql-async-graphql = "=0.1.0-alpha.6"
//! ulo-runtime-tokio = "=0.1.0-alpha.6"
//! async-graphql = "7"
//! serde_json = "1"
//! tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
//! ```
//!
//! The context type is a parameter of the adapter, since async-graphql takes context as
//! `Request::data(D)` for any `D` and no adapter can know the application's by convention. Per
//! call the adapter resolves `C` in the call's execution and inserts it as `Dep<C>` with
//! `Request::data`, and inserts the `ExecutionRef` itself as a second `data`, which [`dep`] reads.
//! A resolver reads the context with `ctx.data::<Dep<GqlContext>>()`. Request extensions are
//! handed to async-graphql as the request's extensions.
//!
//! ```
//! use async_graphql::{Context, EmptyMutation, EmptySubscription, Object, Schema};
//! use ulo::scope::PerExecution;
//! use ulo::{App, Construct, ConstructError, Dep, Dependencies, ExecOptions, Module, ModuleDef, ModuleIdentity, Resolver};
//! use ulo_graphql::{Engine, GqlRequest};
//! use ulo_graphql_async_graphql::AsyncGraphql;
//!
//! /// The context, built once per call.
//! struct GqlContext {
//!     tenant: String,
//! }
//!
//! impl Construct for GqlContext {
//!     type Scope = PerExecution;
//!
//!     fn dependencies(_: &mut Dependencies) {}
//!
//!     async fn construct(_: &Resolver<'_>) -> Result<Self, ConstructError> {
//!         Ok(GqlContext { tenant: "acme".to_owned() })
//!     }
//! }
//!
//! struct Query;
//!
//! #[Object]
//! impl Query {
//!     async fn tenant(&self, ctx: &Context<'_>) -> async_graphql::Result<String> {
//!         Ok(ctx.data::<Dep<GqlContext>>()?.tenant.clone())
//!     }
//! }
//!
//! type ApiSchema = Schema<Query, EmptyMutation, EmptySubscription>;
//!
//! /// Binds the schema, the context and the engine over both, and exports the engine.
//! struct ApiSchemaModule;
//!
//! impl Module for ApiSchemaModule {
//!     fn identity(&self) -> ModuleIdentity {
//!         ModuleIdentity::of_type::<Self>()
//!     }
//!
//!     fn register(&self, m: &mut ModuleDef<'_>) {
//!         m.value(Schema::new(Query, EmptyMutation, EmptySubscription));
//!         m.provide::<GqlContext>();
//!         m.provide::<AsyncGraphql<ApiSchema, GqlContext>>().also_as::<dyn Engine>(|engine| engine);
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
//!         .execute(ExecOptions::new(), async |exec| engine.execute(GqlRequest::new("{ tenant }"), exec.handle()).await)
//!         .await
//!         .expect("the app accepts work");
//!     assert_eq!(response.data(), Some(&serde_json::json!({ "tenant": "acme" })));
//!     let _ = app.close(ulo::Signal::new("done")).await;
//! }
//! ```
//!
//! # Variables of the wrong type
//!
//! A required variable that is absent or `null` is answered before the schema runs, as a request
//! error, as `ulo-graphql-juniper` answers it. A variable of the wrong type is not: an `Int`
//! given a string, say. async-graphql coerces a variable when the field reading it resolves, so
//! the request executes and the response is an executed result whose error carries the `path` of
//! that field, where `ulo-graphql-juniper` answers a request error with no `data`. The two
//! engines differ here, and a client that branches on `Outcome::RequestError` sees the fault only
//! from juniper. Closing the gap in this adapter means coercing every supplied variable against
//! the declared types, which is async-graphql's own job.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

// `ulo-graphql-http`'s README serves this engine. It compiles here because that crate's Rust floor
// is below this one's, so it cannot name this crate even as a dev-dependency.
#[cfg(doctest)]
#[doc = include_str!("../../ulo-graphql-http/README.md")]
struct HttpReadmeDoctests;

use std::marker::PhantomData;
use std::sync::Arc;

use async_graphql::http::GraphiQLSource;
use async_graphql::parser::types::DocumentOperations;
use async_graphql::{ObjectType, Schema, ServerError, SubscriptionType, Variables};
use futures_util::{StreamExt, future, stream};
use serde_json::{Map, Value};
use ulo::scope::Auto;
use ulo::{BoxFuture, Construct, ConstructError, Dep, Dependencies, ExecutionRef, ModuleRef, Resolver};
use ulo_graphql::{BoxStream, Engine, GqlError, GqlRequest, GqlResponse, Location, RequestFault};

/// The engine over schema `S`, read as `Dep<S>`, with context type `C`, resolved per call from the
/// execution: `C` is typically an execution-scoped `#[injectable]` reading
/// `Option<Ext<CurrentUser>>`, `Dep<Loaders>` and `Option<Dep<RequestHead>>`, the last `Some`
/// over HTTP alone. It implements [`Engine`] for `S = async_graphql::Schema<Q, M, Sub>`.
///
/// `C` is resolved with the visibility of the module that binds the engine, inside the call's
/// execution, so it need not be exported to the module serving the endpoint. Its binding is read
/// at each call, not checked when the application wires: a context that is not bound, or whose
/// construction fails, fails each call with [`Outcome::Failed`](ulo_graphql::Outcome::Failed), a
/// 500 over HTTP, and an `error` log line. A document that does not parse, an operation name that
/// selects no operation, a variable of a required type that is not supplied and an extension that
/// is not a GraphQL value are answered as request errors before the context is resolved. The
/// schema validates inside its own `execute`, which takes the request with the context already in
/// its data, so a document the schema refuses, an unknown field for one, also answers `Failed`
/// while the context cannot be built. That `Failed` is the answer to the context's failure, which
/// is what stops the call: async-graphql validates only inside `execute`, and a run without the
/// context to reach validation would run the schema's extensions and its `visible` callbacks,
/// which may read the context and assume it is there.
///
/// The document is parsed before the schema's extensions run, so an extension that supplies the
/// document has no effect: under `ApolloPersistedQueries` a request with an empty `query` and only
/// the hash answers [`RequestFault::Syntax`]. A subscription sent to `execute` answers
/// [`RequestFault::Validation`], where `ulo-graphql-juniper` answers [`RequestFault::Operation`].
///
/// The playground is async-graphql's GraphiQL page, which the browser loads from `unpkg.com`. The
/// crate documentation has an example.
pub struct AsyncGraphql<S, C> {
    pub(crate) schema: Dep<S>,
    pub(crate) _context: PhantomData<fn() -> C>,
    module: ModuleRef,
}

impl<S: Send + Sync + 'static, C: Send + Sync + 'static> Construct for AsyncGraphql<S, C> {
    type Scope = Auto;

    fn dependencies(d: &mut Dependencies) {
        d.add::<Dep<S>>().add::<ModuleRef>();
    }

    async fn construct(r: &Resolver<'_>) -> Result<Self, ConstructError> {
        Ok(AsyncGraphql { schema: r.dep::<S>().await?, _context: PhantomData, module: r.module() })
    }
}

impl<Q, M, Sub, C> Engine for AsyncGraphql<Schema<Q, M, Sub>, C>
where
    Q: ObjectType + 'static,
    M: ObjectType + 'static,
    Sub: SubscriptionType + 'static,
    C: Send + Sync + 'static,
{
    fn execute(&self, req: GqlRequest, exec: ExecutionRef) -> BoxFuture<'static, GqlResponse> {
        let schema = (*self.schema).clone();
        let module = self.module.clone();
        Box::pin(async move {
            match request::<C>(&module, req, exec).await {
                Ok((request, fault)) => response_of(schema.execute(request).await, fault),
                Err(response) => *response,
            }
        })
    }

    fn subscribe(&self, req: GqlRequest, exec: ExecutionRef) -> BoxStream<'static, GqlResponse> {
        let schema = (*self.schema).clone();
        let module = self.module.clone();
        stream::once(async move { request::<C>(&module, req, exec).await })
            .flat_map(move |prepared| match prepared {
                // `execute_stream` borrows the schema for its stream; the session-data form owns a
                // clone, which a stream outliving this closure needs.
                Ok((request, fault)) => {
                    schema.execute_stream_with_session_data(request, Default::default()).map(move |response| response_of(response, fault)).boxed()
                }
                Err(response) => stream::once(future::ready(*response)).boxed(),
            })
            .boxed()
    }

    fn sdl(&self) -> String {
        self.schema.sdl()
    }

    /// async-graphql's `GraphiQLSource`.
    fn playground_html(&self, endpoint: &str, subscriptions: Option<&str>) -> Option<String> {
        let source = GraphiQLSource::build().endpoint(endpoint);
        let source = match subscriptions {
            Some(subscriptions) => source.subscription_endpoint(subscriptions),
            None => source,
        };
        Some(source.finish())
    }
}

/// `T` from the call's execution, inside a resolver: `ctx.data::<ExecutionRef>()?.get::<T>()`.
///
/// It resolves with the execution's visibility, which is that of the module serving the endpoint
/// or the gateway; a binding only the engine's module sees is read through a field of the context
/// instead.
///
/// # Errors
///
/// An `async_graphql::Error` with the message `internal error` and the lookup error as its source
/// when `T` cannot be resolved, logged at `error`; one naming the missing data when the context
/// carries no `ExecutionRef`, which the adapter always inserts.
///
/// ```
/// use async_graphql::{Context, Object};
/// use ulo_graphql_async_graphql::dep;
///
/// /// Bound in the module serving the endpoint.
/// struct Clock;
/// impl Clock {
///     fn now(&self) -> u64 { 0 }
/// }
///
/// struct Query;
///
/// #[Object]
/// impl Query {
///     async fn now(&self, ctx: &Context<'_>) -> async_graphql::Result<u64> {
///         Ok(dep::<Clock>(ctx).await?.now())
///     }
/// }
/// ```
pub async fn dep<T: ?Sized + Send + Sync + 'static>(ctx: &async_graphql::Context<'_>) -> async_graphql::Result<Dep<T>> {
    let exec = ctx.data::<ExecutionRef>()?;
    exec.get::<T>().await.map_err(|error| {
        tracing::error!(%error, "a resolver's dependency could not be resolved");
        let mut withheld = async_graphql::Error::new("internal error");
        withheld.source = Some(Arc::new(error));
        withheld
    })
}

/// The async-graphql request for `req`, carrying the call's context and its execution, and the
/// fault a request error the schema answers for it would be.
///
/// A document that does not parse, an operation name that selects nothing, a variable of a
/// required type that is not supplied and an extension that is not a GraphQL value are answered
/// before the context is built, so a context that cannot be built never hides them. The schema
/// validates inside `Schema::execute`, which takes the request with the context already in its
/// data, so a document the schema refuses, an unknown field for one, is reached only with the
/// context built. A context that cannot be built is answered `Failed`:
/// nothing executed, and the fault is the server's. The document is not validated without the
/// context, since validation runs only inside `execute`, where the extensions and the `visible`
/// callbacks run too and may read the context.
async fn request<C: Send + Sync + 'static>(
    module: &ModuleRef,
    req: GqlRequest,
    exec: ExecutionRef,
) -> Result<(async_graphql::Request, RequestFault), Box<GqlResponse>> {
    let supplied = req.variables.unwrap_or_default();
    let mut request = async_graphql::Request::new(req.query);
    if let Some(name) = req.operation_name {
        request = request.operation_name(name);
    }
    if let Err(error) = request.parsed_query() {
        return Err(Box::new(GqlResponse::request_fault(RequestFault::Syntax, vec![error_of(&error)])));
    }
    let fault = fault_before_execution(&mut request);
    if fault == RequestFault::Operation {
        let message = match &request.operation_name {
            Some(name) => format!("Unknown operation named \"{name}\""),
            None => "Operation name required in request.".to_owned(),
        };
        return Err(Box::new(GqlResponse::request_fault(RequestFault::Operation, vec![GqlError::new(message)])));
    }
    if let Some(errors) = missing_variables(&mut request, &supplied) {
        return Err(Box::new(GqlResponse::request_fault(RequestFault::Coercion, errors)));
    }
    request = request.variables(Variables::from_json(Value::Object(supplied)));
    for (name, value) in req.extensions.unwrap_or_default() {
        match async_graphql::Value::from_json(value) {
            Ok(value) => {
                request.extensions.0.insert(name, value);
            }
            Err(_) => {
                return Err(Box::new(GqlResponse::request_fault(
                    RequestFault::NotWellFormed,
                    vec![GqlError::new(format!("the extension `{name}` is not a GraphQL value"))],
                )));
            }
        }
    }
    let context = match module.with_execution(&exec).get::<C>().await {
        Ok(context) => context,
        Err(error) => {
            tracing::error!(%error, "the GraphQL context could not be built");
            return Err(Box::new(GqlResponse::failed(vec![GqlError::new("the request's context could not be built")])));
        }
    };
    Ok((request.data(context).data(exec), fault))
}

/// The fault a request error the schema answers before execution is, told from the document:
/// `Syntax` when it does not parse, `Operation` when it selects no single operation by
/// `operationName`, and `Validation` otherwise. An `Operation` fault is answered from here, with
/// async-graphql's own message, before the schema runs or the context is built, so a document that
/// also fails validation answers the selection error. The parse is cached on the request, which the
/// schema reuses.
fn fault_before_execution(request: &mut async_graphql::Request) -> RequestFault {
    let operation_name = request.operation_name.clone();
    let Ok(document) = request.parsed_query() else { return RequestFault::Syntax };
    let selected = match (&document.operations, operation_name.as_deref()) {
        (DocumentOperations::Single(_), None) => true,
        (DocumentOperations::Multiple(operations), Some(name)) => operations.contains_key(name),
        (DocumentOperations::Multiple(operations), None) => operations.len() == 1,
        (DocumentOperations::Single(_), Some(_)) => false,
    };
    if selected { RequestFault::Validation } else { RequestFault::Operation }
}

/// The errors of GraphQL's variable coercion (CoerceVariableValues) that `supplied` fails against
/// the operation `request` selects: a variable of a non-null type with no default that is absent
/// or `null`. `None` when coercion passes, or when the document does not parse or select one
/// operation, which the schema reports itself.
///
/// async-graphql coerces a variable when the field reading it resolves, so it reports the fault
/// with that field's `path` and nothing in the error tells it from a resolver's. The document is
/// parsed here once and cached on the request, which the schema then reuses.
fn missing_variables(request: &mut async_graphql::Request, supplied: &Map<String, Value>) -> Option<Vec<GqlError>> {
    let operation_name = request.operation_name.clone();
    let document = request.parsed_query().ok()?;
    let operation = match (&document.operations, operation_name.as_deref()) {
        (DocumentOperations::Single(operation), None) => &operation.node,
        (DocumentOperations::Multiple(operations), Some(name)) => &operations.get(name)?.node,
        (DocumentOperations::Multiple(operations), None) if operations.len() == 1 => &operations.values().next()?.node,
        _ => return None,
    };
    let errors: Vec<GqlError> = operation
        .variable_definitions
        .iter()
        .filter(|definition| {
            let definition = &definition.node;
            let absent = supplied.get(definition.name.node.as_str()).is_none_or(Value::is_null);
            absent && !definition.var_type.node.nullable && definition.default_value.is_none()
        })
        .map(|definition| {
            let name = &definition.node.name.node;
            let mut error = GqlError::new(format!("Variable \"${name}\" of required type \"{}\" was not provided.", definition.node.var_type.node));
            error.locations = vec![Location { line: definition.pos.line as u32, column: definition.pos.column as u32 }];
            error
        })
        .collect();
    (!errors.is_empty()).then_some(errors)
}

/// async-graphql's response as a `GqlResponse`, a request error carrying `fault`.
///
/// async-graphql answers a request that failed before execution as a response whose `data` is
/// `null` and whose errors carry no `path`, a field error always naming its field, so that is how
/// a request error is told from an executed request whose data is `null`. Variable coercion is the
/// exception, which [`missing_variables`] answers before the schema runs.
fn response_of(response: async_graphql::Response, fault: RequestFault) -> GqlResponse {
    let errors: Vec<GqlError> = response.errors.iter().map(error_of).collect();
    let before_execution =
        response.data == async_graphql::Value::Null && !response.errors.is_empty() && response.errors.iter().all(|e| e.path.is_empty());
    let extensions: Map<String, Value> = response
        .extensions
        .into_iter()
        .filter_map(|(name, value)| value.into_json().ok().map(|value| (name, value)))
        .collect();
    let mut out = if before_execution {
        GqlResponse::request_fault(fault, errors)
    } else {
        GqlResponse::executed(response.data.into_json().unwrap_or(Value::Null), errors)
    };
    if !extensions.is_empty() {
        out = out.with_extensions(Value::Object(extensions));
    }
    out
}

/// One error as the specification's response format writes it: async-graphql serializes its
/// `ServerError` in that format already.
fn error_of(error: &ServerError) -> GqlError {
    serde_json::to_value(error)
        .and_then(serde_json::from_value::<GqlError>)
        .unwrap_or_else(|_| GqlError::new(error.message.clone()))
}
