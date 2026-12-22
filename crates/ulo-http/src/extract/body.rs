use std::any::type_name;
use std::ops::Deref;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue};
use http::StatusCode;
use http_body::{Body as _, Frame, SizeHint};
use http_body_util::BodyExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use ulo::{AppHandle, BoxError};
use ulo_transport::{ExtractError, FieldViolation, FromCall, IntoReply, IntoReplyError, Validate, decode_json};

use crate::body::HttpBody;
use crate::cx::{HttpCx, NoBody};
use crate::extract::de::{Source, from_pairs, parse_form};
use crate::response::Response;
use crate::transport::Http;

const BODY: &str = "body";

/// A JSON body, and a JSON reply: `application/json`, or any `+json` media type on the way in.
/// Consumes the body: a handler has at most one body-consuming parameter, a second failing to
/// compile, and the extractor runs where its parameter sits in the signature, after every guard.
///
/// The checks run in this order, the first that fails answering:
///
/// | Condition | Error | Status |
/// | --- | --- | --- |
/// | a guard or interceptor took the body with [`HttpCx::take_body`] | `BodyTaken` | 500 |
/// | the body is empty: none, `Content-Length: 0`, or a streamed body ending before its first byte, whatever the `Content-Type` | `Missing` | 400 |
/// | `Content-Type` neither `application/json` nor `+json` | `UnsupportedMediaType` | 415 |
/// | `Content-Length` over the route's limit, before reading | `TooLarge` | 413 |
/// | the bytes read pass the limit | `TooLarge` | 413 |
/// | the caller went away mid-body | `Cancelled` | 499 |
/// | not JSON | `Malformed` | 400 |
/// | JSON that does not fit `T` | `Mismatched` | 422 |
///
/// The limit is the route's [`MaxBody`](crate::MaxBody), else the server's `max_body`, 2 MiB
/// unset. A streamed body is read up to its first byte to decide whether it is empty, and that
/// first frame is handed on with the rest; a read failing there answers after the media-type check,
/// in its place in the table. `Option<Json<T>>` is `None` for an empty body and fails as `Json<T>`
/// for the rest. [`Valid<Json<T>>`](crate::Valid) adds 422 `Invalid` when `T`'s rules fail.
///
/// Under `Option`, an empty body is `None` before the `Content-Type` is checked; a body with bytes
/// and the wrong `Content-Type` answers 415.
///
/// The handler runs after the body has ended; a client that sends its body only after reading the
/// response head cannot use this extractor.
///
/// JSON that does not fit `T` is a field missing or of the wrong type (RFC 9110 §15.5.21), and
/// so is JSON the decoder refuses for what it holds whatever category serde_json files it under:
/// a number past `f64`, a lone surrogate escape, nesting past 128. A failure's message is
/// built from its structure and never quotes the body: the path, the kind of value found and what
/// `T` expected (`` `age`: invalid type: string, expected u32 ``), or for a body that is not JSON
/// the line and column where it broke (`ulo_transport::decode_json`). `BodyTaken` fails
/// `Option<Json<T>>` too.
///
/// A handler reads the body once, so a second body extractor beside it fails to compile:
///
/// ```compile_fail
/// # use ulo::{controller, handlers};
/// # use ulo_http::{Bytes, Json};
/// # #[controller]
/// # struct Notes;
/// #[handlers]
/// impl Notes {
///     #[ulo_http::post("/notes")]
///     fn create(&self, note: Json<String>, raw: Bytes) -> String {
///         format!("{} {}", note.0, raw.len())
///     }
/// }
/// # fn main() {}
/// ```
///
/// The same handler with one of the two compiles:
///
/// ```
/// # use ulo::{controller, handlers};
/// # use ulo_http::{Bytes, Json};
/// # #[controller]
/// # struct Notes;
/// #[handlers]
/// impl Notes {
///     #[ulo_http::post("/notes")]
///     fn create(&self, note: Json<String>) -> String {
///         note.0
///     }
/// }
/// # fn main() {}
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Json<T>(pub T);

impl<T> Deref for Json<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: DeserializeOwned + Send + 'static> FromCall<Http> for Json<T> {
    const CONSUMES_BODY: bool = true;

    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        let present = take_present::<Self>(cx).await?;
        if !media_type(cx).is_some_and(is_json) {
            return Err(ExtractError::unsupported_media_type(BODY, "application/json"));
        }
        let bytes = collect(cx, present.body()?).await?;
        decode_json(&bytes).map(Json).map_err(|failure| failure.into_extract(BODY, cx.app()))
    }
}

/// 200 with `T` serialized as the body and `Content-Type: application/json`. A `T` whose
/// `Serialize` impl fails, a map whose keys are tuples or structs among the causes, fails the reply
/// as `IntoReplyError` before anything is written. A map with number or boolean keys serializes,
/// each key written as a string.
impl<T: Serialize + Send + 'static> IntoReply<Http> for Json<T> {
    fn into_reply(self, cx: &HttpCx) -> Result<Response, IntoReplyError> {
        let _ = cx;
        let bytes = serde_json::to_vec(&self.0).map_err(IntoReplyError::new)?;
        let mut response = Response::new(HttpBody::from_bytes(bytes));
        *response.status_mut() = StatusCode::OK;
        response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        Ok(response)
    }
}

impl<T: Validate> Validate for Json<T> {
    fn validate(&self) -> Result<(), Vec<FieldViolation>> {
        self.0.validate()
    }
}

/// An `application/x-www-form-urlencoded` body. Consumes the body: a handler has at most one
/// body-consuming parameter, a second failing to compile, and the extractor runs where its
/// parameter sits in the signature, after every guard.
///
/// The checks run in this order, the first that fails answering:
///
/// | Condition | Error | Status |
/// | --- | --- | --- |
/// | a guard or interceptor took the body with [`HttpCx::take_body`] | `BodyTaken` | 500 |
/// | the body is empty: none, `Content-Length: 0`, or a streamed body ending before its first byte, whatever the `Content-Type` | `Missing` | 400 |
/// | `Content-Type` other than `application/x-www-form-urlencoded` | `UnsupportedMediaType` | 415 |
/// | `Content-Length` over the route's limit, or the bytes read passing it | `TooLarge` | 413 |
/// | the caller went away mid-body | `Cancelled` | 499 |
/// | a required field missing, or a value that does not parse as its field | `Mismatched` | 422 |
///
/// The limit is the route's [`MaxBody`](crate::MaxBody), else the server's `max_body`, 2 MiB
/// unset. Every byte sequence decodes as a form, so what fails after the read is the fit to `T`,
/// named by field. `Option<Form<T>>` is `None` for an empty body, as the first row decides it,
/// and fails as `Form<T>` for the rest.
///
/// Under `Option`, an empty body is `None` before the `Content-Type` is checked; a body with bytes
/// and the wrong `Content-Type` answers 415.
///
/// The handler runs after the body has ended; a client that sends its body only after reading the
/// response head cannot use this extractor.
///
/// A name written more than once fills a `Vec` field with every value, in the order written; into
/// a field that is not a sequence it is `Mismatched` naming the field, as [`Query`](crate::Query)
/// reads a repeated key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Form<T>(pub T);

impl<T> Deref for Form<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: DeserializeOwned + Send + 'static> FromCall<Http> for Form<T> {
    const CONSUMES_BODY: bool = true;

    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        let present = take_present::<Self>(cx).await?;
        if media_type(cx).as_deref() != Some("application/x-www-form-urlencoded") {
            return Err(ExtractError::unsupported_media_type(BODY, "application/x-www-form-urlencoded"));
        }
        let bytes = collect(cx, present.body()?).await?;
        let decoded = parse_form(&bytes);
        let pairs: Vec<(&str, &str)> = decoded.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        from_pairs::<T>(&pairs, Source::Form).map(Form).map_err(|error| error.into_mismatch(BODY, cx))
    }
}

impl<T: Validate> Validate for Form<T> {
    fn validate(&self) -> Result<(), Vec<FieldViolation>> {
        self.0.validate()
    }
}

/// The whole body, up to the route's limit, whatever its `Content-Type`. Consumes the body: a
/// handler has at most one body-consuming parameter, a second failing to compile, and the
/// extractor runs where its parameter sits in the signature, after every guard.
///
/// A body with no bytes is empty `Bytes`, whether the request carries none, declares
/// `Content-Length: 0` or streams a body that ends before its first byte. A body a guard or
/// interceptor took first is `BodyTaken` (500); a `Content-Length` over the route's
/// [`MaxBody`](crate::MaxBody), else the server's `max_body`, or bytes read past it, `TooLarge`
/// (413); a caller that went away mid-body `Cancelled` (499); any other failed read `Malformed`
/// (400).
///
/// An error handler that calls [`FromCall::from_call`] gets `Missing` when it runs for a route's
/// timeout or for a pre-dispatch entry's failure: the context it is handed there holds no body.
///
/// Absent, for [`FromCall::from_call_optional`], is a body with no bytes: `Option<Bytes>` reads
/// the body whole and is `None` for one and `Some` for a body with bytes, and fails as `Bytes`
/// does.
impl FromCall<Http> for Bytes {
    const CONSUMES_BODY: bool = true;

    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        let body = take::<Self>(cx)?;
        collect(cx, body).await
    }

    async fn from_call_optional(cx: &HttpCx) -> Result<Option<Self>, ExtractError> {
        match Self::from_call(cx).await {
            Ok(bytes) => Ok(Some(bytes).filter(|bytes| !bytes.is_empty())),
            Err(ExtractError::Missing { .. }) => Ok(None),
            Err(other) => Err(other),
        }
    }
}

/// The body as a stream of chunks, read as it arrives, whatever its `Content-Type`. Consumes the
/// body: a handler has at most one body-consuming parameter, a second failing to compile, and the
/// extractor runs where its parameter sits in the signature, after every guard.
///
/// Extraction fails only for `BodyTaken` (500), a body a guard or interceptor took first, and
/// `TooLarge` (413), a `Content-Length` over the route's [`MaxBody`](crate::MaxBody), else the
/// server's `max_body`. It reads none of the body: the handler runs before the first byte arrives,
/// so a client that sends its body only after reading the response head is answered. A body with
/// no bytes is a stream that ends at once, whether the request carries none, declares
/// `Content-Length: 0` or streams a body that ends before its first byte.
///
/// Absent, for [`FromCall::from_call_optional`], is a body that ends before a data frame holding a
/// byte. `Option<BodyStream>` tells the two apart by reading a body of unknown length up to its
/// first frame holding a byte: it is `None` when the body ends first, and otherwise `Some` of a
/// stream that yields that frame first, or the failure met reading it. Its extraction waits for
/// that frame or the end of the body under the bounds that already hold any read of the body, the
/// route's [`Timeout`](crate::Timeout), the end of the drain and the caller going away, and sets
/// no timer of its own. A client that sends its body only after reading the response head is not
/// answered until it sends, so a handler serving such a client takes a bare `BodyStream`.
///
/// Once the handler runs, failures arrive as items, a read failing on the first chunk included. A
/// chunk that takes the count past the limit is an `ExtractError::TooLarge`, boxed, and the stream
/// returns `None` after it. A read that fails is an `ExtractError`, boxed, as the whole-body
/// extractors report one: `Cancelled` when the caller went away mid-body, `Malformed` otherwise.
/// Trailers are skipped. A handler that returns such an error with `?` answers 413, 499 or 400 as
/// the extractor would, unless an error handler claims it.
pub struct BodyStream {
    pub(crate) body: HttpBody,
    pub(crate) limit: u64,
    pub(crate) read: u64,
    pub(crate) app: AppHandle,
}

impl Stream for BodyStream {
    type Item = Result<Bytes, BoxError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.read > this.limit {
            return Poll::Ready(None);
        }
        loop {
            let Some(frame) = ready!(Pin::new(&mut this.body).poll_frame(cx)) else {
                return Poll::Ready(None);
            };
            let data = match frame {
                Ok(frame) => match frame.into_data() {
                    Ok(data) => data,
                    Err(_trailers) => continue,
                },
                Err(error) => return Poll::Ready(Some(Err(Box::new(read_failure(&this.app, error))))),
            };
            this.read = this.read.saturating_add(data.len() as u64);
            if this.read > this.limit {
                return Poll::Ready(Some(Err(BoxError::from(ExtractError::too_large(BODY, this.limit)))));
            }
            return Poll::Ready(Some(Ok(data)));
        }
    }
}

impl FromCall<Http> for BodyStream {
    const CONSUMES_BODY: bool = true;

    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        let body = take::<Self>(cx)?;
        let limit = max_body(cx);
        refuse_declared_excess(cx, limit)?;
        Ok(BodyStream { body, limit, read: 0, app: cx.app().clone() })
    }

    async fn from_call_optional(cx: &HttpCx) -> Result<Option<Self>, ExtractError> {
        let body = match take::<Self>(cx) {
            Ok(body) => body,
            Err(ExtractError::Missing { .. }) => return Ok(None),
            Err(other) => return Err(other),
        };
        let limit = max_body(cx);
        refuse_declared_excess(cx, limit)?;
        let body = match first_byte(cx, body).await {
            FirstByte::Empty => return Ok(None),
            FirstByte::Present(body) => body,
            FirstByte::Failed(error, rest) => HttpBody::new(Peeked { first: Some(Err(error)), rest }),
        };
        Ok(Some(BodyStream { body, limit, read: 0, app: cx.app().clone() }))
    }
}

/// A `multipart/form-data` body, its parts read one at a time. Consumes the body: a handler has at
/// most one body-consuming parameter, a second failing to compile, and the extractor runs where
/// its parameter sits in the signature, after every guard.
///
/// Extraction reads the request head and none of the body. Its checks run in this order, the
/// first that fails answering:
///
/// | Condition | Error | Status |
/// | --- | --- | --- |
/// | a guard or interceptor took the body with [`HttpCx::take_body`] | `BodyTaken` | 500 |
/// | not `multipart/form-data` with a `boundary` parameter | `UnsupportedMediaType` | 415 |
/// | `Content-Length` over the route's limit | `TooLarge` | 413 |
///
/// The limit is the route's [`MaxBody`](crate::MaxBody), else the server's `max_body`, 2 MiB
/// unset. The handler runs before the first byte of the body arrives, so a client that sends its
/// body only after reading the response head is answered. What depends on the body is found by
/// `next_field`, the first call included. An empty body, none, `Content-Length: 0` or a streamed
/// body ending before its first byte, fails the first `next_field` with a
/// [`multipart::Error`](crate::multipart::Error) whose source, an `ExtractError::Malformed` naming
/// `body`, says the body ended before the first boundary; a handler that returns it unclaimed
/// answers 400 with that reason. A body that turns out longer than the limit while its parts are
/// read fails that `next_field` call, or the read of the part under way, and a handler that
/// returns the error unclaimed answers 413, as a declared length over the limit does, and 499 for
/// a caller that went away. Any other `multer::Error` a handler returns, such as a body that
/// breaks the boundary, is `Malformed` (400) naming `body`.
///
/// Absent, for [`FromCall::from_call_optional`], is an empty body. `Option<Multipart>` tells an
/// empty body from one with bytes by reading a body of unknown length up to its first byte, before
/// the checks above: it is `None` when the body ends first, whatever its `Content-Type`, and
/// otherwise `Some`, its parts read from that byte on, once the checks above pass. A body with
/// bytes that is not valid multipart is `Some` and fails at `next_field`. A read failing on the
/// first byte of a body of unknown length fails `Option<Multipart>` after the checks above,
/// `TooLarge` (413), `Cancelled` (499) or `Malformed` (400); on a body of declared length it fails
/// the first `next_field`, as it does for a bare `Multipart`. The wait runs under the bounds that
/// already hold any read of the body, the route's [`Timeout`](crate::Timeout), the end of the
/// drain and the caller going away, and sets no timer of its own; a handler serving a client that
/// sends its body only after reading the response head takes a bare `Multipart`.
///
/// Under `Option`, an empty body is `None` before the `Content-Type` is checked; a body with bytes
/// and the wrong `Content-Type` answers 415.
pub struct Multipart {
    pub(crate) inner: multer::Multipart<'static>,
}

impl Multipart {
    /// The next part, `None` after the last.
    pub async fn next_field(&mut self) -> Result<Option<multer::Field<'static>>, multer::Error> {
        self.inner.next_field().await
    }

    fn over(cx: &HttpCx, body: HttpBody, limit: u64, boundary: String) -> Self {
        let parts = Parts { stream: BodyStream { body, limit, read: 0, app: cx.app().clone() }, read: PartsRead::Empty };
        Multipart { inner: multer::Multipart::new(parts, boundary) }
    }
}

impl FromCall<Http> for Multipart {
    const CONSUMES_BODY: bool = true;

    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        let body = take::<Self>(cx)?;
        let boundary = boundary(cx)?;
        let limit = max_body(cx);
        refuse_declared_excess(cx, limit)?;
        Ok(Multipart::over(cx, body, limit, boundary))
    }

    async fn from_call_optional(cx: &HttpCx) -> Result<Option<Self>, ExtractError> {
        let present = match take_present::<Self>(cx).await {
            Ok(present) => present,
            Err(ExtractError::Missing { .. }) => return Ok(None),
            Err(other) => return Err(other),
        };
        let boundary = boundary(cx)?;
        let limit = max_body(cx);
        refuse_declared_excess(cx, limit)?;
        Ok(Some(Multipart::over(cx, present.body()?, limit, boundary)))
    }
}

/// The `boundary` parameter of a `multipart/form-data` `Content-Type`.
fn boundary(cx: &HttpCx) -> Result<String, ExtractError> {
    cx.headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| multer::parse_boundary(value).ok())
        .ok_or(ExtractError::unsupported_media_type(BODY, "multipart/form-data"))
}

/// What a body that ends before its first byte says to `next_field`. multer's own error for it,
/// `IncompleteStream`, is the one it gives a body with bytes and no boundary as well.
const EMPTY_MULTIPART: &str = "the body ended before the first boundary, with no bytes";

/// The body a [`Multipart`] parses: [`BodyStream`]'s chunks, and one `Malformed` item in place of
/// the end when the body ends with no chunk holding a byte and no failed read.
struct Parts {
    stream: BodyStream,
    read: PartsRead,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PartsRead {
    /// No chunk holding a byte and no failure yet.
    Empty,
    /// A chunk holding a byte, or a failure, has been read.
    Begun,
    /// The body has ended, and is not polled again.
    Ended,
}

impl Stream for Parts {
    type Item = Result<Bytes, BoxError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.read == PartsRead::Ended {
            return Poll::Ready(None);
        }
        let item = ready!(Pin::new(&mut this.stream).poll_next(cx));
        let was = this.read;
        match item {
            Some(Ok(chunk)) if chunk.is_empty() => Poll::Ready(Some(Ok(chunk))),
            Some(item) => {
                this.read = PartsRead::Begun;
                Poll::Ready(Some(item))
            }
            None => {
                this.read = PartsRead::Ended;
                if was == PartsRead::Empty {
                    let reason = this.stream.app.redact(BoxError::from(EMPTY_MULTIPART));
                    return Poll::Ready(Some(Err(Box::new(ExtractError::malformed(BODY, reason)))));
                }
                Poll::Ready(None)
            }
        }
    }
}

/// The route's body limit; the server's for a request that matched no route.
fn max_body(cx: &HttpCx) -> u64 {
    cx.matched().map_or(cx.inner.config.max_body, |route| route.max_body)
}

/// The body for extractor `E`. One taken before `E` ran is `BodyTaken`, logged at `warn` naming
/// `E`: the request carried a body and the server consumed it, so the fault is the server's. A
/// context built with no body slot, as the error handlers' are, is `Missing`.
fn take<E>(cx: &HttpCx) -> Result<HttpBody, ExtractError> {
    match cx.take_unread() {
        Ok(body) => Ok(body),
        Err(NoBody::Taken) => {
            let extractor = type_name::<E>();
            tracing::warn!(
                extractor,
                route = cx.route().unwrap_or(""),
                "the request body was taken before the extractor ran, by a guard or interceptor calling `HttpCx::take_body`; answered 500"
            );
            Err(ExtractError::body_taken(BODY, extractor))
        }
        Err(NoBody::Absent) => Err(ExtractError::missing(BODY)),
    }
}

/// A body extractor's body once its absence is decided: the body, or the failure met reading its
/// first frame, which the extractor reports after its media-type check.
struct Present(Result<HttpBody, ExtractError>);

impl Present {
    fn body(self) -> Result<HttpBody, ExtractError> {
        self.0
    }
}

/// The body for extractor `E`, as [`take`] answers it, and `Missing` for a body with no bytes, as
/// [`first_byte`] tells one, decided before anything else is checked, so an `Option` of the
/// extractor is `None` then.
async fn take_present<E>(cx: &HttpCx) -> Result<Present, ExtractError> {
    match first_byte(cx, take::<E>(cx)?).await {
        FirstByte::Empty => Err(ExtractError::missing(BODY)),
        FirstByte::Present(body) => Ok(Present(Ok(body))),
        FirstByte::Failed(error, _) => Ok(Present(Err(read_failure(cx.app(), error)))),
    }
}

/// Whether a body holds a byte, as [`first_byte`] finds it.
enum FirstByte {
    /// No bytes: the body ended, or held only trailers.
    Empty,
    /// The whole body, any frame read to find its first byte handed out again ahead of the rest.
    Present(HttpBody),
    /// The read failed before a byte arrived: the failure and what is left of the body.
    Failed(BoxError, HttpBody),
}

/// Whether `body` holds a byte. It has none when it has ended before it is read, when the request
/// declares `Content-Length: 0`, or, for a body of unknown length, when it ends before a data
/// frame holding a byte: frames are read until one holds a byte, the body ends or a read fails.
async fn first_byte(cx: &HttpCx, mut body: HttpBody) -> FirstByte {
    if body.is_end_stream() || declared_length(cx) == Some(0) {
        return FirstByte::Empty;
    }
    if body.size_hint().lower() > 0 {
        return FirstByte::Present(body);
    }
    loop {
        match body.frame().await {
            None => return FirstByte::Empty,
            Some(Err(error)) => return FirstByte::Failed(error, body),
            Some(Ok(frame)) => match frame.into_data() {
                Ok(data) if data.is_empty() => {}
                Ok(data) => return FirstByte::Present(HttpBody::new(Peeked { first: Some(Ok(data)), rest: body })),
                // Trailers come last, so a body whose first frame is its trailers has no bytes.
                Err(_trailers) => return FirstByte::Empty,
            },
        }
    }
}

/// A body whose first data frame, or the failure met reading it, [`first_byte`] read, handed out
/// again ahead of the rest.
struct Peeked {
    first: Option<Result<Bytes, BoxError>>,
    rest: HttpBody,
}

impl http_body::Body for Peeked {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if let Some(first) = self.first.take() {
            return Poll::Ready(Some(first.map(Frame::data)));
        }
        Pin::new(&mut self.rest).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.first.is_none() && self.rest.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let rest = self.rest.size_hint();
        let first = match &self.first {
            Some(Ok(first)) => first.len() as u64,
            _ => 0,
        };
        let mut hint = SizeHint::new();
        if let Some(upper) = rest.upper() {
            hint.set_upper(upper.saturating_add(first));
        }
        hint.set_lower(rest.lower().saturating_add(first));
        hint
    }
}

/// The essence of `Content-Type`, the type and subtype lowercased without parameters.
fn media_type(cx: &HttpCx) -> Option<String> {
    let value = cx.headers().get(CONTENT_TYPE)?.to_str().ok()?;
    let essence = value.split(';').next().unwrap_or("").trim();
    Some(essence.to_ascii_lowercase())
}

/// `application/json`, or a structured syntax suffix `+json` (RFC 6839) on any type.
fn is_json(essence: String) -> bool {
    essence == "application/json" || essence.split_once('/').is_some_and(|(_, subtype)| subtype.ends_with("+json"))
}

fn declared_length(cx: &HttpCx) -> Option<u64> {
    cx.headers().get(CONTENT_LENGTH)?.to_str().ok()?.trim().parse().ok()
}

/// 413 from `Content-Length` alone, before any of the body is read.
fn refuse_declared_excess(cx: &HttpCx, limit: u64) -> Result<(), ExtractError> {
    match declared_length(cx) {
        Some(length) if length > limit => Err(ExtractError::too_large(BODY, limit)),
        _ => Ok(()),
    }
}

/// The whole body, counted against the route's limit as it arrives: `TooLarge` the moment it
/// passes, whatever `Content-Length` claimed. A failed read is `Cancelled` when the caller went
/// away and `Malformed` otherwise, as [`read_failure`] tells them apart.
async fn collect(cx: &HttpCx, mut body: HttpBody) -> Result<Bytes, ExtractError> {
    let limit = max_body(cx);
    refuse_declared_excess(cx, limit)?;
    let mut buffer = BytesMut::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|error| read_failure(cx.app(), error))?;
        if let Ok(data) = frame.into_data() {
            if (buffer.len() as u64).saturating_add(data.len() as u64) > limit {
                return Err(ExtractError::too_large(BODY, limit));
            }
            buffer.extend_from_slice(&data);
        }
    }
    Ok(buffer.freeze())
}

/// A failed read of the body as an extraction error: the `TooLarge` the service's body limit ends
/// the body with, as it stands; `Cancelled` when [`caller_left`] reads it as the caller going away;
/// `Malformed` otherwise, the host's error redacted through the app either way.
pub(crate) fn read_failure(app: &AppHandle, error: BoxError) -> ExtractError {
    let error: BoxError = match error.downcast::<ExtractError>() {
        Ok(limit) if matches!(*limit, ExtractError::TooLarge { .. }) => return *limit,
        Ok(other) => other,
        Err(error) => error,
    };
    let left = caller_left(&*error);
    let source = app.redact(error);
    if left { ExtractError::cancelled(BODY, source) } else { ExtractError::malformed(BODY, source) }
}

/// Whether a body read failed because the caller went away rather than because of what it sent:
/// an `io::Error` of kind `UnexpectedEof`, `ConnectionReset`, `ConnectionAborted`, `BrokenPipe` or
/// `NotConnected` down the error's `source()` chain, to 32 levels. hyper reports an HTTP/1.1 body
/// the connection closed inside, whether by `Content-Length` or mid-chunk, as `UnexpectedEof`
/// under its own error, and broken chunk framing as `InvalidInput`, which stays `Malformed`. A
/// host on another stack states the caller's leaving in the same vocabulary (`HttpBody::new`).
pub(crate) fn caller_left(error: &(dyn std::error::Error + 'static)) -> bool {
    use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, NotConnected, UnexpectedEof};
    let mut next = Some(error);
    for _ in 0..32 {
        let Some(link) = next else { return false };
        if let Some(io) = link.downcast_ref::<std::io::Error>()
            && matches!(io.kind(), UnexpectedEof | ConnectionReset | ConnectionAborted | BrokenPipe | NotConnected)
        {
            return true;
        }
        next = link.source();
    }
    false
}
