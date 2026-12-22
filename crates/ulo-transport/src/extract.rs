//! Handler parameters built from the call: [`FromCall`], its failure [`ExtractError`], and the
//! notes a parameter leaves for its transport.

use std::any::Any;
use std::borrow::Cow;
use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::sync::{LazyLock, Mutex, PoisonError};

use ulo::{Dependencies, ExecutionRef, FromContainer, KeyName, LookupError, LookupKind, ModuleName, Redacted, Transport};

use crate::details::{Detail, Details, FieldViolation};
use crate::error::{Classify, ErrorKind, INTERNAL_MESSAGE, from_lookup};

/// A handler parameter built from the call.
///
/// The pair `FromContainer` / `FromCall` names where a parameter comes from, the container or the
/// call, and both appear in diagnostics. A transport implements `FromCall` for its own
/// extractors; a `FromContainer` type (`Dep`, `Many`, `Ext`, `ModuleRef`, `ExecutionRef`, a user
/// type) is accepted bare on every transport, the handler attribute reading it through the
/// container. A handler attribute calls [`from_call`](Self::from_call) once per parameter per
/// call, after the guards have admitted it.
///
/// An extractor written for a transport `T` reads what `T::Cx` exposes:
///
/// ```
/// use std::collections::HashMap;
/// use ulo::Transport;
/// use ulo_transport::{ExtractError, FromCall};
///
/// // A transport whose calls carry string headers.
/// struct Demo;
/// #[derive(Clone)]
/// struct DemoCx { headers: HashMap<String, String> }
/// impl Transport for Demo {
///     const KEY: &'static str = "demo";
///     type Cx = DemoCx;
///     type Reply = String;
/// }
///
/// /// The `tenant` header.
/// struct Tenant(String);
///
/// impl FromCall<Demo> for Tenant {
///     async fn from_call(cx: &DemoCx) -> Result<Self, ExtractError> {
///         cx.headers.get("tenant").cloned().map(Tenant).ok_or(ExtractError::missing("tenant"))
///     }
/// }
///
/// let cx = DemoCx { headers: HashMap::from([("tenant".to_owned(), "acme".to_owned())]) };
/// let Tenant(name) = futures_executor::block_on(Tenant::from_call(&cx)).unwrap();
/// assert_eq!(name, "acme");
///
/// // `Option<P>` reads a missing value as `None`.
/// let bare = DemoCx { headers: HashMap::new() };
/// let absent = futures_executor::block_on(<Option<Tenant> as FromCall<Demo>>::from_call(&bare)).unwrap();
/// assert!(absent.is_none());
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be built from a `{T}` call",
    note = "a transport implements `FromCall` for its own extractors; `FromContainer` types (`Dep`, `Ext`, ...) are accepted on every transport"
)]
pub trait FromCall<T: Transport>: Sized + Send + 'static {
    /// Whether this parameter consumes the body or payload. At most one may: a handler's
    /// attribute asserts it for every pair of parameters at compile time, naming both.
    const CONSUMES_BODY: bool = false;

    /// What it reads from the container, if anything, recorded for the wiring pass, which checks
    /// every read is bound before the application starts. Nothing by default.
    fn dependencies(_d: &mut Dependencies) {}

    /// What it tells its transport when its handler mounts: HTTP's `Path<T>` notes the check of
    /// `T` against the route and `Host<T>` the value its host must supply, RPC's `Bytes`,
    /// `Payload<Bytes>` and `Inbound<Bytes>` a binary payload and `Inbound<T>` a streamed
    /// request. A handler's attribute collects every parameter's notes, and the transport reads
    /// them off its handler value. Nothing by default. An extractor built on another forwards that
    /// one's notes, as `Option<P>` and `Valid<P>` do, and is then checked as the extractor it
    /// wraps.
    fn notes(_notes: &mut ParamNotes) {}

    /// How `Option<Self>` extracts. The default calls [`from_call`](Self::from_call) and answers
    /// `None` exactly where it fails with [`ExtractError::Missing`] or
    /// [`ExtractError::HostMissing`], `Some` for a value, and every other failure as it is.
    ///
    /// An extractor whose bare form reads absent input as a value overrides it and states what
    /// absent means for it: HTTP's `Bytes` reads an empty body as zero bytes, and its override
    /// answers `None` for one. An extractor that cannot read absent input fails `Missing` and keeps
    /// the default. An extractor built on another calls that one's `from_call_optional`, as
    /// `Valid<P>` does, so wrapping it changes nothing `Option` reads as absent.
    ///
    /// # Errors
    ///
    /// Under the default, every failure of [`from_call`](Self::from_call) but `Missing` and
    /// `HostMissing`, [`ExtractError::BodyTaken`] among them: a body the server took before the
    /// extractor ran is not one the call lacks.
    // `+ Send` in the signature rather than an `async fn`, for the reason `Option<P>::from_call`
    // gives: `Option<P>` answers this future as its own.
    #[allow(clippy::manual_async_fn)]
    fn from_call_optional(cx: &T::Cx) -> impl Future<Output = Result<Option<Self>, ExtractError>> + Send {
        async move {
            match Self::from_call(cx).await {
                Ok(value) => Ok(Some(value)),
                Err(ExtractError::Missing { .. } | ExtractError::HostMissing { .. }) => Ok(None),
                Err(other) => Err(other),
            }
        }
    }

    /// Reads the parameter from the call.
    ///
    /// # Errors
    ///
    /// An [`ExtractError`], which reaches the error handlers as a `CallError` of its kind. Every
    /// variant but `Dependency` classifies as `BadRequest`, `Unprocessable`, `Internal`,
    /// `Unavailable` or `Cancelled`, and none as `Unauthorized`, `Forbidden` or `NotFound`.
    /// `Dependency` takes the kind of the lookup error it holds, so a parameter that must fail with
    /// one of those reads a `FromContainer` type whose constructor returns a `CallError` of that
    /// kind: bare as the handler's parameter, or read inside `from_call` through the call's
    /// execution and declared in `dependencies`, its lookup error returned as
    /// `ExtractError::Dependency`.
    fn from_call(cx: &T::Cx) -> impl Future<Output = Result<Self, ExtractError>> + Send;
}

/// What [`P::from_call_optional`](FromCall::from_call_optional) answers. For an extractor keeping
/// the default, `None` is exactly where `P` fails with [`ExtractError::Missing`] or
/// [`ExtractError::HostMissing`], a header, query field or body the call does not carry, or a
/// value its host did not supply; an extractor overriding it states what absent means for it, as
/// HTTP's `Bytes` does for an empty body. Every other failure propagates,
/// [`ExtractError::BodyTaken`] among them: a body the server took before the extractor ran is not
/// one the call lacks. Forwards `CONSUMES_BODY`, the dependencies and the notes.
impl<T: Transport, P: FromCall<T>> FromCall<T> for Option<P> {
    const CONSUMES_BODY: bool = P::CONSUMES_BODY;

    fn dependencies(d: &mut Dependencies) {
        P::dependencies(d);
    }

    fn notes(notes: &mut ParamNotes) {
        P::notes(notes);
    }

    // `+ Send` in the signature rather than an `async fn`, for the reason `Param::extract` gives
    // (transports DESIGN decision 107): a caller naming `Option<Json<Name<'static>>>` would
    // otherwise read through to `P::from_call_optional`'s future with its lifetimes generic.
    fn from_call(cx: &T::Cx) -> impl Future<Output = Result<Self, ExtractError>> + Send {
        P::from_call_optional(cx)
    }
}

/// What a handler's parameters note for their transport through [`FromCall::notes`], collected
/// when the handler mounts. A note is a value of any type, and each transport reads the types it
/// defines with [`of`](Self::of). A transport keeping its note types private accepts them only
/// from its own extractors and from extractors forwarding theirs.
#[derive(Default)]
pub struct ParamNotes {
    notes: Vec<Box<dyn Any + Send + Sync>>,
}

impl ParamNotes {
    /// Adds `note`, after every note added before it.
    ///
    /// ```
    /// use ulo_transport::ParamNotes;
    ///
    /// struct BinaryPayload;
    /// let mut notes = ParamNotes::default();
    /// notes.note(BinaryPayload);
    /// notes.note("ignored by a reader of `BinaryPayload`");
    /// assert_eq!(notes.of::<BinaryPayload>().count(), 1);
    /// ```
    pub fn note<N: Any + Send + Sync>(&mut self, note: N) {
        self.notes.push(Box::new(note));
    }

    /// Every note of type `N`, in the order the parameters noted them.
    pub fn of<N: Any>(&self) -> impl Iterator<Item = &N> + '_ {
        self.notes.iter().filter_map(|note| note.downcast_ref::<N>())
    }
}

impl fmt::Debug for ParamNotes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParamNotes").field("count", &self.notes.len()).finish()
    }
}

/// A `FromContainer` type as a `FromCall` parameter, read through the call's execution with the
/// controller's module visibility. A handler attribute accepts the type bare and reads it this
/// way; the wrapper is for code generic over `FromCall`.
///
/// A failed read is [`ExtractError::Dependency`] naming the type. An `Ext<T>` that nothing wrote
/// earlier in the execution answers `Internal`, a 500 over HTTP. It is logged at `warn` the first
/// time for each handler, registering module and parameter type, and at `debug` after.
pub struct Injected<S>(pub S);

impl<T, S> FromCall<T> for Injected<S>
where
    T: Transport,
    T::Cx: AsRef<ExecutionRef>,
    S: FromContainer,
{
    fn dependencies(d: &mut Dependencies) {
        d.add::<S>();
    }

    // `+ Send` in the signature, as for `Option<P>` above.
    #[allow(clippy::manual_async_fn)]
    fn from_call(cx: &T::Cx) -> impl Future<Output = Result<Self, ExtractError>> + Send {
        async move {
            let exec: &ExecutionRef = cx.as_ref();
            let resolver = exec.resolver();
            match S::from_container(&resolver).await {
                Ok(value) => Ok(Injected(value)),
                Err(source) => {
                    let param = std::any::type_name::<S>();
                    if let LookupError::NotFound { key, kind: LookupKind::Extension, .. } = &source {
                        unwritten_extension(exec, param, *key);
                    }
                    Err(ExtractError::Dependency { param, source })
                }
            }
        }
    }
}

/// The handlers and parameter types an unwritten extension has been logged for at `warn`. An entry
/// is made of names the compiled code and the wired graph hold, the handler's transport,
/// controller, registering module and method and the parameter's type, so the set is bounded by
/// the application's handlers and grows with no request data.
type Seen = HashSet<(&'static str, Option<KeyName>, Option<ModuleName>, &'static str, &'static str)>;
static UNWRITTEN_SEEN: LazyLock<Mutex<Seen>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Logs a handler parameter whose extension nothing wrote: at `warn` the first time for each
/// handler, module registering its controller and parameter type in the process, at `debug`
/// after. The call answers 500, a missing `Ext<T>` being a fault in the server rather than in the
/// request. `extension` names the type
/// read, which differs from `param` when the read is a dependency's, an execution-scoped
/// `Dep<CurrentUser>` built from an `Ext<Session>` among them.
fn unwritten_extension(exec: &ExecutionRef, param: &'static str, extension: KeyName) {
    let info = exec.handler();
    let entry = match info {
        Some(info) => (info.transport(), Some(info.controller()), Some(info.module_name().clone()), info.name(), param),
        None => ("", None, None, "", param),
    };
    let first = UNWRITTEN_SEEN.lock().unwrap_or_else(PoisonError::into_inner).insert(entry);
    let route = info.and_then(|info| info.route()).unwrap_or("");
    let handler = info.map(|info| format!("{}::{}", info.controller(), info.name())).unwrap_or_default();
    let module = info.map(|info| info.module_name().to_string()).unwrap_or_default();
    if first {
        tracing::warn!(
            param,
            extension = %format_args!("{extension:#}"),
            handler,
            module,
            route,
            "nothing wrote the extension this handler parameter reads earlier in the execution; answered 500, and later misses of it on this handler are logged at `debug`"
        );
    } else {
        tracing::debug!(param, extension = %format_args!("{extension:#}"), handler, module, route, "nothing wrote the extension this handler parameter reads earlier in the execution; answered 500");
    }
}

/// An extraction failure, one shape on every transport, each variant carrying the name of what
/// failed so one pattern matches it: the path segment, query field, header, `"body"`, or the
/// container type.
///
/// It reaches the error handlers as a `CallError` of its kind, holding the `ExtractError` as its
/// source; an error handler reshapes it with
/// `err.downcast_ref::<CallError>()?.source_as::<ExtractError>()`. Each transport documents its
/// rendering; HTTP answers 413 for `TooLarge` and 415 for `UnsupportedMediaType`.
///
/// `Debug` prints each `source` as `Display` does, its `Redacted` text. A failure of the
/// framework's own decoders prints no value the caller sent under either.
///
/// Every variant is `#[non_exhaustive]`: an extractor outside this crate builds one through the
/// constructor of the same name in snake case, and a pattern names the fields it reads beside
/// `..`:
///
/// ```
/// use ulo_transport::{Classify, ErrorKind, ExtractError};
///
/// let error = ExtractError::too_large("body", 1024);
/// assert!(matches!(error, ExtractError::TooLarge { limit: 1024, .. }));
/// assert_eq!(error.param(), "body");
/// assert_eq!(error.classify(), ErrorKind::BadRequest);
/// assert_eq!(error.to_string(), "`body` is larger than 1024 bytes");
/// ```
#[non_exhaustive]
#[derive(Debug)]
pub enum ExtractError {
    /// A required header, query field or path segment.
    #[non_exhaustive]
    Missing {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
    },
    /// Could not decode: the syntax is wrong, or the input ended early. The framework's decoders
    /// build `source` through [`DecodeFailure`](crate::DecodeFailure) or a [`Misfit`](crate::Misfit):
    /// it prints where the input broke, or the path, the kind of value found and what the type
    /// expected, never the input, and holds the decoder's own error, whose text may quote the
    /// input, for `Redacted::downcast_ref` alone. An extractor of its own builds `source` through
    /// `AppHandle::redact`, or `AppHandle::redact_as` under a text it writes.
    #[non_exhaustive]
    Malformed {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// Where the input broke, redacted; the decoder's own error is behind it.
        source: Redacted,
    },
    /// Decoded, and does not fit the type: a JSON body missing a field or holding a value of the
    /// wrong type, a form lacking a field. A body that parses as JSON and is refused for what it
    /// holds is this whatever category the decoder files it under: a number past `f64`, nesting
    /// past 128. `source`, built as `Malformed`'s is, names what did not fit by its path, the kind
    /// of value found and what was expected: `` `age`: invalid type: string, expected u32 ``.
    #[non_exhaustive]
    Mismatched {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// What did not fit, by path, redacted as `Malformed`'s is.
        source: Redacted,
    },
    /// The body's media type is not the one the extractor reads: `expected` names it. HTTP
    /// answers 415.
    #[non_exhaustive]
    UnsupportedMediaType {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// The media type the extractor reads.
        expected: &'static str,
    },
    /// Larger than `limit` bytes, the transport's bound on one body or one item: an HTTP body, a
    /// gRPC message, an RPC streamed request's item over `max_queued_bytes` on its own.
    #[non_exhaustive]
    TooLarge {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// The bound, in bytes.
        limit: u64,
    },
    /// Validation rules failed: one [`FieldViolation`] per failing rule. [`Valid`](crate::Valid)
    /// builds it, `param` the wrapped extractor's type name without its path.
    #[non_exhaustive]
    Invalid {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// One entry per failing rule.
        violations: Vec<FieldViolation>,
    },
    /// A `FromContainer` parameter's read failed: `param` is the type's name, `source` the
    /// lookup error, which classifies as `CallError::from_boxed` maps it, so an execution-scoped
    /// constructor's "tenant not found" is a 404 here too. Recognised by `from_boxed`, and
    /// converted by `CallError::from`, a handler's own `?` included, it keeps the constructor's
    /// challenge and every transport's code as well.
    #[non_exhaustive]
    Dependency {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// The container's lookup error.
        source: LookupError,
    },
    /// A value the server hosting the application was to supply, absent: a deployment fault
    /// rather than a bad request, so it classifies as `Internal` with its message withheld.
    /// `type_name` is the value's type.
    #[non_exhaustive]
    HostMissing {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// The absent value's type.
        type_name: &'static str,
    },
    /// The body was taken before the extractor ran, by a guard or an interceptor calling the
    /// transport's `take_body`: a fault in the server, not in the request, so it classifies as
    /// `Internal` with its message withheld, and `Option<P>` does not read it as an absent body.
    /// `extractor` is the extractor's type.
    #[non_exhaustive]
    BodyTaken {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// The extractor's type.
        extractor: &'static str,
    },
    /// A streamed body's items arrived faster than its reader took them: `limit` waited unread,
    /// the transport's bound, and the next one ended the call. The stream yields this as its last
    /// item, the items left unread dropped, so a reader does not take a request cut short for a
    /// complete one. It classifies as `Unavailable`. RPC's `Inbound<T>` yields it, and the RPC
    /// server answers the call `unavailable` with the reason `overflow` whatever the handler
    /// returns.
    #[non_exhaustive]
    Overflowed {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// How many items the transport lets wait unread.
        limit: u64,
    },
    /// A streamed body's items arrived faster than its reader took them, and the next one would
    /// have taken the bytes waiting unread past `limit`, the transport's byte bound. It ends the
    /// stream and classifies as `Overflowed` does. An item past the bound on its own is
    /// `TooLarge`, which no read makes room for.
    #[non_exhaustive]
    OverflowedBytes {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// How many bytes the transport lets wait unread.
        limit: u64,
    },
    /// A streamed body still being read when the server ended its call, before the caller's last
    /// item: a handler answered and left the body to a task of its own, or the call's deadline or
    /// the drain ended it. The stream yields the items that had arrived, then this as its last
    /// item, so that task does not take the part it read for the whole. It classifies as
    /// `Unavailable`. A caller that left first ends the stream with `Cancelled` instead.
    #[non_exhaustive]
    CallEnded {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
    },
    /// The caller went away while `param` was read: it reset the stream, closed the connection or
    /// cancelled the call before the last byte arrived, or, for an RPC streamed request read on a
    /// task of its own, sent `cancel` or was lost by its link. Not a fault in what it sent, so it
    /// classifies as `Cancelled`, which no counter of bad requests or of the server's own
    /// unavailability reads. `source` is the transport's read error, or on RPC how the caller
    /// left, redacted as `Malformed`'s is.
    #[non_exhaustive]
    Cancelled {
        /// What failed: the path segment, query field or header name, `"body"`, or the type's
        /// name. [`param`](Self::param) reads it off any variant.
        param: &'static str,
        /// The transport's read error, or on RPC how the caller left, redacted.
        source: Redacted,
    },
}

const _: () = assert!(size_of::<ExtractError>() < 128, "clippy's `result_large_err` fires at 128 bytes");

/// One constructor per variant, each variant being `#[non_exhaustive]`: an extractor outside this
/// crate builds its failure here, and a pattern names the fields it reads beside `..`.
impl ExtractError {
    /// [`Missing`](Self::Missing).
    pub fn missing(param: &'static str) -> Self {
        ExtractError::Missing { param }
    }

    /// [`Malformed`](Self::Malformed). `source` comes from `AppHandle::redact`, as every outside
    /// error the extractor stores, or from `AppHandle::redact_as` under a text of the extractor's
    /// own; a decode failure's comes from
    /// [`DecodeFailure::into_extract`](crate::DecodeFailure::into_extract).
    pub fn malformed(param: &'static str, source: Redacted) -> Self {
        ExtractError::Malformed { param, source }
    }

    /// [`Mismatched`](Self::Mismatched), its `source` built as `malformed`'s is.
    pub fn mismatched(param: &'static str, source: Redacted) -> Self {
        ExtractError::Mismatched { param, source }
    }

    /// [`UnsupportedMediaType`](Self::UnsupportedMediaType).
    pub fn unsupported_media_type(param: &'static str, expected: &'static str) -> Self {
        ExtractError::UnsupportedMediaType { param, expected }
    }

    /// [`TooLarge`](Self::TooLarge).
    pub fn too_large(param: &'static str, limit: u64) -> Self {
        ExtractError::TooLarge { param, limit }
    }

    /// [`Invalid`](Self::Invalid).
    pub fn invalid(param: &'static str, violations: Vec<FieldViolation>) -> Self {
        ExtractError::Invalid { param, violations }
    }

    /// [`Dependency`](Self::Dependency).
    pub fn dependency(param: &'static str, source: LookupError) -> Self {
        ExtractError::Dependency { param, source }
    }

    /// [`HostMissing`](Self::HostMissing).
    pub fn host_missing(param: &'static str, type_name: &'static str) -> Self {
        ExtractError::HostMissing { param, type_name }
    }

    /// [`BodyTaken`](Self::BodyTaken).
    pub fn body_taken(param: &'static str, extractor: &'static str) -> Self {
        ExtractError::BodyTaken { param, extractor }
    }

    /// [`Overflowed`](Self::Overflowed).
    pub fn overflowed(param: &'static str, limit: u64) -> Self {
        ExtractError::Overflowed { param, limit }
    }

    /// [`OverflowedBytes`](Self::OverflowedBytes).
    pub fn overflowed_bytes(param: &'static str, limit: u64) -> Self {
        ExtractError::OverflowedBytes { param, limit }
    }

    /// [`CallEnded`](Self::CallEnded).
    pub fn call_ended(param: &'static str) -> Self {
        ExtractError::CallEnded { param }
    }

    /// [`Cancelled`](Self::Cancelled), its `source` built as `malformed`'s is.
    pub fn cancelled(param: &'static str, source: Redacted) -> Self {
        ExtractError::Cancelled { param, source }
    }
}

impl ExtractError {
    /// The `Redacted` a variant holds as its `source`, for `CallError::find`. Every variant is
    /// named, so one added holding a `Redacted` is decided here.
    pub(crate) fn held<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a Redacted> {
        match error.downcast_ref::<ExtractError>()? {
            ExtractError::Malformed { source, .. } | ExtractError::Mismatched { source, .. } | ExtractError::Cancelled { source, .. } => Some(source),
            ExtractError::Missing { .. }
            | ExtractError::UnsupportedMediaType { .. }
            | ExtractError::TooLarge { .. }
            | ExtractError::Invalid { .. }
            | ExtractError::Dependency { .. }
            | ExtractError::HostMissing { .. }
            | ExtractError::BodyTaken { .. }
            | ExtractError::Overflowed { .. }
            | ExtractError::OverflowedBytes { .. }
            | ExtractError::CallEnded { .. } => None,
        }
    }

    /// The name of what failed, whatever the variant: the path segment, query field, header,
    /// `"body"`, or the container type's name.
    pub fn param(&self) -> &'static str {
        match self {
            ExtractError::Missing { param }
            | ExtractError::Malformed { param, .. }
            | ExtractError::Mismatched { param, .. }
            | ExtractError::UnsupportedMediaType { param, .. }
            | ExtractError::TooLarge { param, .. }
            | ExtractError::Invalid { param, .. }
            | ExtractError::Dependency { param, .. }
            | ExtractError::HostMissing { param, .. }
            | ExtractError::BodyTaken { param, .. }
            | ExtractError::Overflowed { param, .. }
            | ExtractError::OverflowedBytes { param, .. }
            | ExtractError::CallEnded { param }
            | ExtractError::Cancelled { param, .. } => param,
        }
    }
}

impl fmt::Display for ExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExtractError::Missing { param } => write!(f, "`{param}` is missing"),
            ExtractError::Malformed { param, source } => write!(f, "`{param}` could not be decoded: {source}"),
            ExtractError::Mismatched { param, source } => write!(f, "`{param}` does not fit the expected type: {source}"),
            ExtractError::UnsupportedMediaType { param, expected } => write!(f, "`{param}` must be `{expected}`"),
            ExtractError::TooLarge { param, limit } => write!(f, "`{param}` is larger than {limit} bytes"),
            ExtractError::Invalid { param, violations } => {
                let count = violations.len();
                let noun = if count == 1 { "rule" } else { "rules" };
                write!(f, "`{param}` failed {count} validation {noun}")
            }
            ExtractError::Dependency { source, .. } => fmt::Display::fmt(source, f),
            ExtractError::HostMissing { param, type_name } => {
                write!(f, "`{param}`: the host supplied no `{type_name}` with the request")
            }
            ExtractError::BodyTaken { param, extractor } => write!(f, "`{param}` was taken before `{extractor}` read it"),
            ExtractError::Overflowed { param, limit } => {
                write!(f, "`{param}` had {limit} items waiting to be read, and the next one ended the call")
            }
            ExtractError::OverflowedBytes { param, limit } => {
                write!(f, "`{param}`'s next item would have taken the bytes waiting to be read past {limit}, and it ended the call")
            }
            ExtractError::CallEnded { param } => write!(f, "`{param}` was cut short: its call ended before the caller's last item"),
            ExtractError::Cancelled { param, source } => write!(f, "`{param}` was cut short: the caller went away: {source}"),
        }
    }
}

impl Error for ExtractError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ExtractError::Dependency { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// `BadRequest`, for `Missing`, `Malformed`, `UnsupportedMediaType` and `TooLarge`;
/// `Unprocessable` for `Invalid`, with its violations as a `FieldViolations` detail, and for
/// `Mismatched`, content that decoded and does not fit, which RFC 9110 §15.5.21 gives 422 on
/// HTTP; a `Dependency` takes the kind, message and details its lookup error maps to, so a
/// lookup failure's text, which names keys, is withheld as `CallError::from_boxed` withholds it.
/// `HostMissing` and `BodyTaken` are `Internal` with the message withheld: the fault is the
/// deployment's or the server's own, and the text names a type. `Overflowed` and `OverflowedBytes`
/// are `Unavailable`: the request was well formed and the server did not keep up with it, and
/// `CallEnded` is too: the server ended the call before the request did. `Cancelled` is
/// `Cancelled`: the caller ended it.
impl Classify for ExtractError {
    fn classify(&self) -> ErrorKind {
        match self {
            ExtractError::Invalid { .. } | ExtractError::Mismatched { .. } => ErrorKind::Unprocessable,
            ExtractError::Dependency { source, .. } => from_lookup(source, 0).kind(),
            ExtractError::HostMissing { .. } | ExtractError::BodyTaken { .. } => ErrorKind::Internal,
            ExtractError::Overflowed { .. } | ExtractError::OverflowedBytes { .. } | ExtractError::CallEnded { .. } => ErrorKind::Unavailable,
            ExtractError::Cancelled { .. } => ErrorKind::Cancelled,
            _ => ErrorKind::BadRequest,
        }
    }

    fn public_message(&self) -> Cow<'_, str> {
        match self {
            ExtractError::Dependency { source, .. } => Cow::Owned(from_lookup(source, 0).message().to_owned()),
            ExtractError::HostMissing { .. } | ExtractError::BodyTaken { .. } => Cow::Borrowed(INTERNAL_MESSAGE),
            _ => Cow::Owned(self.to_string()),
        }
    }

    fn details(&self) -> Details {
        match self {
            ExtractError::Invalid { violations, .. } => Details::new().with(Detail::FieldViolations(violations.clone())),
            ExtractError::Dependency { source, .. } => from_lookup(source, 0).details().clone(),
            _ => Details::new(),
        }
    }
}
