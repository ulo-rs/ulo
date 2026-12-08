//! Transport-neutral GraphQL: the [`Engine`] SPI, [`GqlRequest`] and [`GqlResponse`].
//!
//! The GraphQL specification defines the language, validation and execution; an [`Engine`]
//! implements them, and a binding carries requests to it over a transport. The crates around this
//! one:
//!
//! - engines: `ulo-graphql-async-graphql` (`AsyncGraphql<Schema, Context>`) and
//!   `ulo-graphql-juniper` (`Juniper<Query, Mutation, Subscription>`);
//! - bindings: `ulo-graphql-http` (GraphQL over HTTP, its status rules and the playground) and
//!   `ulo-graphql-ws` (subscriptions over graphql-transport-ws).
//!
//! An application depends on one engine crate and one or both bindings, and names this crate for
//! the types they share:
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.3"
//! ulo-graphql = "=0.1.0-alpha.3"
//! ulo-graphql-http = "=0.1.0-alpha.3"
//! ulo-graphql-async-graphql = "=0.1.0-alpha.3"
//! ```
//!
//! An engine is bound under the SPI key, `AsyncGraphql<ApiSchema, GqlContext> as dyn Engine`, so a
//! handler on any transport takes `Dep<dyn Engine>`; a second schema is bound with the DI's
//! ordinary qualifier and read as `Dep<dyn Engine, Q>`. An RPC application serves the engine from
//! an ordinary handler:
//!
//! ```ignore
//! # // reason: names a handler on ulo-rpc, which this crate does not depend on
//! #[ulo_rpc::message("gql")]
//! async fn gql(&self, req: Payload<GqlRequest>, engine: Dep<dyn Engine>, exec: ExecutionRef) -> GqlResponse {
//!     engine.execute(req.0, exec).await
//! }
//! ```
//!
//! An engine of one's own implements [`Engine`]; its documentation has an example.

#![warn(missing_docs)]

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use ulo::{BoxFuture, ExecutionRef};

pub use futures_core::stream::BoxStream;

/// The JSON [`GqlRequest`]'s variables and extensions, [`GqlResponse`]'s data and a [`GqlError`]'s
/// extensions are written in, `serde_json`'s own types, re-exported so an engine adapter or a
/// handler building a request or a response needs no `serde_json` dependency of its own.
pub mod json {
    #[doc(no_inline)]
    pub use serde_json::{Map, Value};
}

/// A GraphQL engine: the SPI between a GraphQL library and the bindings, written without macros.
///
/// Each call runs inside `exec`, the execution the transport opened, from which the adapter
/// resolves the schema's context type per call. A binding reads [`GqlResponse::outcome`] and
/// [`GqlResponse::fault`] to decide its status, so an engine answers a request that failed before
/// execution with [`GqlResponse::request_fault`] naming the fault, and one it could not run for a
/// fault of its own with [`GqlResponse::failed`].
///
/// ```
/// use ulo::{BoxFuture, ExecutionRef};
/// use ulo_graphql::{BoxStream, Engine, GqlError, GqlRequest, GqlResponse, RequestFault};
/// # use std::pin::Pin;
/// # use std::task::{Context, Poll};
/// # /// `futures_util::stream::once`, which this crate does not depend on.
/// # struct Once(Option<BoxFuture<'static, GqlResponse>>);
/// # impl futures_core::Stream for Once {
/// #     type Item = GqlResponse;
/// #     fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<GqlResponse>> {
/// #         let Some(future) = self.0.as_mut() else { return Poll::Ready(None) };
/// #         let response = std::task::ready!(future.as_mut().poll(cx));
/// #         self.0 = None;
/// #         Poll::Ready(Some(response))
/// #     }
/// # }
///
/// /// Answers `{ version }` and nothing else.
/// struct Version;
///
/// impl Engine for Version {
///     fn execute(&self, req: GqlRequest, _exec: ExecutionRef) -> BoxFuture<'static, GqlResponse> {
///         Box::pin(async move {
///             match req.query.trim() {
///                 "{ version }" => GqlResponse::executed(serde_json::json!({ "version": "1.0" }), Vec::new()),
///                 _ => GqlResponse::request_fault(RequestFault::Validation, vec![GqlError::new("only `{ version }` is served")]),
///             }
///         })
///     }
///
///     fn subscribe(&self, req: GqlRequest, exec: ExecutionRef) -> BoxStream<'static, GqlResponse> {
///         // No subscription type: run the request once and end.
///         Box::pin(Once(Some(self.execute(req, exec))))
///     }
///
///     fn sdl(&self) -> String {
///         "type Query { version: String! }".to_owned()
///     }
///
///     fn playground_html(&self, _endpoint: &str, _subscriptions: Option<&str>) -> Option<String> {
///         None
///     }
/// }
/// ```
pub trait Engine: Send + Sync + 'static {
    /// Parses, validates and executes a query or mutation.
    fn execute(&self, req: GqlRequest, exec: ExecutionRef) -> BoxFuture<'static, GqlResponse>;

    /// A subscription's responses, one per event; a request that fails before execution yields one
    /// `RequestError` or `Failed` response and ends.
    fn subscribe(&self, req: GqlRequest, exec: ExecutionRef) -> BoxStream<'static, GqlResponse>;

    /// The schema in SDL.
    fn sdl(&self) -> String;

    /// The engine's own playground page for `endpoint` and, where subscriptions are served,
    /// `subscriptions`; `None` serves no page.
    fn playground_html(&self, endpoint: &str, subscriptions: Option<&str>) -> Option<String>;
}

/// A GraphQL request, as GraphQL-over-HTTP's JSON body and graphql-transport-ws's `subscribe`
/// payload carry it.
///
/// `Debug` prints the query, the operation name and the names of the variables and extensions,
/// never their values: a login mutation's `password` variable or a bearer token in `extensions`
/// would otherwise land in a log. `variables` and `extensions` are objects or absent, so there is
/// no other shape to print. The query is the caller's text and prints as written: a literal inside
/// it (`login(password: "x")`) is printed, and variables are the place for a secret.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GqlRequest {
    /// The GraphQL document.
    pub query: String,
    /// Which operation of the document to run, `operationName` on the wire; `None` runs the
    /// document's only operation.
    #[serde(rename = "operationName", default, skip_serializing_if = "Option::is_none")]
    pub operation_name: Option<String>,
    /// The operation's variable values, by name. `null` and absent alike read as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variables: Option<Map<String, Value>>,
    /// Protocol extensions the client sends beside the query. `null` and absent alike read as
    /// `None`. `ulo-graphql-juniper` reads none of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Map<String, Value>>,
}

impl fmt::Debug for GqlRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GqlRequest")
            .field("query", &self.query)
            .field("operation_name", &self.operation_name)
            .field("variable_names", &names(&self.variables))
            .field("extension_names", &names(&self.extensions))
            .finish()
    }
}

fn names(map: &Option<Map<String, Value>>) -> Option<Vec<&str>> {
    map.as_ref().map(|map| map.keys().map(String::as_str).collect())
}

impl GqlRequest {
    /// A request for `query` with no operation name, variables or extensions.
    pub fn new(query: impl Into<String>) -> Self {
        GqlRequest { query: query.into(), ..GqlRequest::default() }
    }
}

/// A GraphQL response, serialized as `{data, errors, extensions}` without its outcome and fault,
/// which the HTTP binding reads to decide the status. `data` is left out when absent, `errors`
/// when empty and `extensions` when unset. An engine builds one with [`executed`](Self::executed),
/// [`request_fault`](Self::request_fault), [`request_error`](Self::request_error) or
/// [`failed`](Self::failed).
///
/// ```
/// use ulo_graphql::{GqlError, GqlResponse, Outcome, RequestFault};
///
/// let ok = GqlResponse::executed(serde_json::json!({ "answer": 42 }), Vec::new());
/// assert_eq!(serde_json::to_string(&ok).unwrap(), r#"{"data":{"answer":42}}"#);
///
/// let refused = GqlResponse::request_fault(RequestFault::Syntax, vec![GqlError::new("unexpected `}`")]);
/// assert_eq!(refused.outcome(), Outcome::RequestError);
/// assert_eq!(serde_json::to_string(&refused).unwrap(), r#"{"errors":[{"message":"unexpected `}`"}]}"#);
/// ```
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GqlResponse {
    #[serde(skip)]
    outcome: Outcome,
    #[serde(skip)]
    fault: Option<RequestFault>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    errors: Vec<GqlError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extensions: Option<Value>,
}

impl GqlResponse {
    /// A request that executed: its data, `null` where execution failed, and its field errors.
    pub fn executed(data: Value, errors: Vec<GqlError>) -> Self {
        GqlResponse { outcome: Outcome::Executed, fault: None, data: Some(data), errors, extensions: None }
    }

    /// A request that failed before execution began, for a fault in it that the engine does not
    /// name. It carries no `data`. The HTTP binding answers it as the commonest request error,
    /// one in a document that parses, so an engine whose document does not parse answers
    /// [`request_fault`](Self::request_fault) with [`RequestFault::Syntax`] instead.
    pub fn request_error(errors: Vec<GqlError>) -> Self {
        GqlResponse { outcome: Outcome::RequestError, fault: None, data: None, errors, extensions: None }
    }

    /// A request that failed before execution began, for `fault`. It carries no `data`.
    pub fn request_fault(fault: RequestFault, errors: Vec<GqlError>) -> Self {
        GqlResponse { outcome: Outcome::RequestError, fault: Some(fault), data: None, errors, extensions: None }
    }

    /// A request the server could not run for a fault of its own, before execution began: a
    /// context that cannot be built. It carries no `data`, and nothing in the document caused it.
    pub fn failed(errors: Vec<GqlError>) -> Self {
        GqlResponse { outcome: Outcome::Failed, fault: None, data: None, errors, extensions: None }
    }

    /// The same response carrying `extensions`, replacing any it had.
    pub fn with_extensions(mut self, extensions: Value) -> Self {
        self.extensions = Some(extensions);
        self
    }

    /// Whether execution began, and if not whose fault stopped it.
    pub fn outcome(&self) -> Outcome {
        self.outcome
    }

    /// What stopped a request error, when the engine named it; `None` for every other outcome.
    pub fn fault(&self) -> Option<RequestFault> {
        self.fault
    }

    /// The result, `Some` for an executed request alone; `Some(Value::Null)` where execution
    /// failed.
    pub fn data(&self) -> Option<&Value> {
        self.data.as_ref()
    }

    /// The errors, field errors or request errors.
    pub fn errors(&self) -> &[GqlError] {
        &self.errors
    }

    /// The response's extensions, `None` when unset.
    pub fn extensions(&self) -> Option<&Value> {
        self.extensions.as_ref()
    }
}

/// Whether execution began, and if not whose fault stopped it, which decides the HTTP status:
/// 200 for `Executed`, errors included, 400 or 422 for `RequestError` by its [`RequestFault`], and
/// 500 for `Failed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    /// Execution began; field errors, if any, are in the response.
    Executed,
    /// The request failed before execution for a fault in it: a document that does not parse or
    /// validate, a missing `query`.
    RequestError,
    /// The request failed before execution for a fault in the server.
    Failed,
}

/// The fault in a request that stopped it before execution, one for each request error the
/// GraphQL-over-HTTP draft gives its own status. A binding renders it; over HTTP `Encoding` and
/// `Syntax` are 400 and the others 422.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RequestFault {
    /// The request's encoding does not parse: a JSON body that is not JSON.
    Encoding,
    /// The request is not a well-formed GraphQL request: no `query`, or a parameter of the wrong
    /// type, such as `variables` that is not a map.
    NotWellFormed,
    /// The GraphQL document does not parse.
    Syntax,
    /// The document does not pass GraphQL validation, the engine's own further rules, such as a
    /// depth limit, included.
    Validation,
    /// The operation to execute cannot be determined: several and none named, or a name that
    /// matches none, or one the call cannot run, a subscription asked to execute once.
    Operation,
    /// The variable values cannot be coerced to the operation's variable definitions.
    Coercion,
}

/// One GraphQL error, as the specification's response format writes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GqlError {
    /// What went wrong, for the client.
    pub message: String,
    /// Where in the document, left out when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<Location>,
    /// The response field the error belongs to, for a field error; empty, and left out, for a
    /// request error.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<PathSegment>,
    /// The engine's or the resolver's own data, left out when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Value>,
}

impl GqlError {
    /// An error carrying `message` alone.
    pub fn new(message: impl Into<String>) -> Self {
        GqlError { message: message.into(), locations: Vec::new(), path: Vec::new(), extensions: None }
    }
}

/// A position in the request document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    /// The line, from 1.
    pub line: u32,
    /// The column, from 1.
    pub column: u32,
}

/// One step of an error's `path`: a field name or a list index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PathSegment {
    /// A field's response name, written as a JSON string.
    Field(String),
    /// A list index, written as a JSON number.
    Index(usize),
}
