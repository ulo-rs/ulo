use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use futures_core::Stream;
use tonic::Status;
use tonic::metadata::MetadataMap;
use ulo::{AppHandle, ExecutionRef, Ext, Extensions, Inputs, LookupError, MountedHandler, Timer, Transport};
use ulo_http::{HttpBody, TlsInfo};
use ulo_transport::{CallError, ExtractError, FromCall, IntoReplyError};

use crate::compression::Uncompressed;
use crate::dispatch;
use crate::metadata::{MetadataEntry, MetadataError};

/// The gRPC transport marker, key `"grpc"`: one execution per call. It names the transport in
/// enhancer impls (`Guard<Grpc>`, `Interceptor<Grpc>`, `ErrorHandler<Grpc>`), in
/// [`FromCall<Grpc>`](crate::FromCall), and in `#[guards(grpc = ..)]`, which scopes an entry to a
/// controller's gRPC handlers. Its inputs, [`GrpcMetadata`] as the client sent it and [`PeerAddr`]
/// when the peer's address is known, are seeded into every call's execution.
pub struct Grpc;

impl Transport for Grpc {
    const KEY: &'static str = "grpc";

    type Cx = GrpcCx;
    type Reply = Reply;

    fn inputs(d: &mut Inputs) {
        d.input::<GrpcMetadata>().input::<PeerAddr>();
    }
}

impl ulo_http::__private::Carried for Grpc {}

/// gRPC's calls are HTTP/2 requests, so the pre-dispatch stage runs for them as
/// `PreDispatch<Grpc>`, a metadata key apart from HTTP's.
impl ulo_http::HttpCarried for Grpc {}

/// What a handler answers, and what an interceptor's `next.run()` returns: the HTTP response
/// carrying the encoded message or stream. An interceptor reads and writes reply metadata through
/// its headers and cannot read the message, which lets one enhancer list serve every method of a
/// service. A stream item's `Err` is offered to the matched handler's error handlers and written in
/// the trailers. An error handler builds one with [`GrpcCx::reply`], [`GrpcCx::reply_stream`] or
/// [`GrpcCx::reply_status`].
///
/// A header whose name begins `grpc-` is the protocol's. Once the interceptors have answered, a
/// reply built by a handler or through one of those three keeps the `grpc-` headers it was built
/// with: one an interceptor added is dropped, one it changed or removed is written back, and each
/// name is logged at `warn` the first time in the process, so a trailers-only reply's status
/// stands as the framework wrote it. The response a `PreDispatch<Grpc>` entry passes is screened
/// the same way once the stage answers, the health and reflection services' replies and the
/// dispatcher's own statuses included. The record is kept per writer: a name an interceptor and a
/// pre-dispatch entry both write is logged once for each, both on the first reply.
pub type Reply = http::Response<tonic::body::Body>;

/// One call's context: the execution, the method path, the request metadata, the peer and its
/// TLS session, and the app. `Clone + Send + Sync`, every clone the same call.
///
/// Guards, interceptors and error handlers receive it as `&GrpcCx`, and a handler takes it as a
/// parameter. A guard reads the metadata through it, `cx.metadata().get("authorization")`, and
/// passes data to the handler through `cx.extensions()`. A streaming reply holds a clone, through
/// which it reads the execution and observes its cancellation while the stream runs; the server
/// holds the execution itself until the reply body is dropped.
///
/// ```
/// use ulo::{BoxError, Guard, injectable};
/// use ulo_grpc::{CallError, Grpc, GrpcCx};
///
/// #[injectable]
/// pub struct TokenGuard;
///
/// impl Guard<Grpc> for TokenGuard {
///     async fn can_activate(&self, cx: &GrpcCx) -> Result<bool, BoxError> {
///         match cx.metadata().get("authorization") {
///             Some("Bearer open") => Ok(true),
///             _ => Err(CallError::unauthorized("Bearer").into()),
///         }
///     }
/// }
/// ```
#[derive(Clone)]
pub struct GrpcCx {
    pub(crate) inner: Arc<CxInner>,
}

pub(crate) struct CxInner {
    pub(crate) exec: ExecutionRef,
    pub(crate) app: AppHandle,
    pub(crate) timer: Arc<dyn Timer>,
    /// The `:path` as the pre-dispatch stage left it.
    pub(crate) path: Arc<str>,
    /// The request headers as the pre-dispatch stage left them; the seeded `GrpcMetadata` input is
    /// what the client sent.
    pub(crate) metadata: GrpcMetadata,
    pub(crate) peer: Option<SocketAddr>,
    /// What the connection's TLS handshake settled, the client's verified certificate chain among
    /// it; `None` over plaintext.
    pub(crate) tls: Option<TlsInfo>,
    /// The matched handler, whose error handlers a stream item's `Err` reaches. `None` in the
    /// context a failure of the unscoped pre-dispatch sub-step is offered with.
    pub(crate) handler: Option<MountedHandler<Grpc>>,
    /// The request body, taken once by the extractor that decodes it.
    pub(crate) body: Mutex<Option<HttpBody>>,
    /// The encoding the request's `grpc-encoding` names, `None` for `identity`: a message whose
    /// compressed flag is set is decompressed in it.
    pub(crate) encoding: Option<tonic::codec::CompressionEncoding>,
}

/// What a call's context reads of the connection it arrived on.
#[derive(Clone)]
pub(crate) struct Caller {
    pub(crate) peer: Option<SocketAddr>,
    pub(crate) tls: Option<TlsInfo>,
}

impl Caller {
    pub(crate) fn of(conn: &ulo_http::ConnInfo) -> Self {
        Caller { peer: conn.peer, tls: conn.tls.clone() }
    }
}

impl GrpcCx {
    pub(crate) fn new(inner: CxInner) -> Self {
        GrpcCx { inner: Arc::new(inner) }
    }

    /// The call's execution: its deadline, the caller's `grpc-timeout`; its cancellation; and
    /// what it resolves from the container, `cx.exec().get::<T>()`.
    pub fn exec(&self) -> &ExecutionRef {
        &self.inner.exec
    }

    /// The execution's extensions, shared by every enhancer and the handler of this call.
    pub fn extensions(&self) -> &Extensions {
        self.inner.exec.extensions()
    }

    /// The extension `T` a guard or pre-dispatch entry wrote, as an `Ext<T>` parameter reads it.
    /// `Err` when none was written.
    pub fn ext<T: Send + Sync + 'static>(&self) -> Result<Ext<T>, LookupError> {
        self.inner.exec.resolver().ext::<T>()
    }

    /// The path the caller dialled, `/users.v1.UserService/GetUser`, as the pre-dispatch stage
    /// left it.
    pub fn path(&self) -> &str {
        &self.inner.path
    }

    /// The request metadata, as the pre-dispatch stage left it. The [`GrpcMetadata`] seeded into
    /// the execution as an input is what the client sent.
    pub fn metadata(&self) -> &GrpcMetadata {
        &self.inner.metadata
    }

    /// The caller's address; `None` when the listener reports none.
    pub fn peer(&self) -> Option<SocketAddr> {
        self.inner.peer
    }

    /// What the TLS handshake of the call's connection settled, `None` over plaintext: the ALPN
    /// protocol, the SNI name, and the certificate chain the client presented once the server's
    /// client verifier accepted it, which a guard authorising by client certificate reads,
    /// `cx.tls().and_then(|tls| tls.peer_certificates.as_ref())`. Read off the TLS session, never
    /// off the call's metadata, which any client can write.
    pub fn tls(&self) -> Option<&TlsInfo> {
        self.inner.tls.as_ref()
    }

    /// The app serving the call.
    pub fn app(&self) -> &AppHandle {
        &self.inner.app
    }

    /// The app's timer, the clock the call's deadline is measured on.
    pub fn timer(&self) -> &Arc<dyn Timer> {
        &self.inner.timer
    }

    /// One reply message, or [`Response`] around one with reply metadata, encoded as a handler
    /// returning it is answered: what an error handler claiming an error answers with a message of
    /// its own. The message type is not checked against the method's; a caller decoding another
    /// type fails on its side.
    ///
    /// # Errors
    ///
    /// `IntoReplyError` for a `Response` holding an entry its builder refused, as when a handler
    /// returns it.
    ///
    /// ```
    /// # #[derive(Clone, PartialEq, prost::Message)]
    /// # pub struct User {
    /// #     #[prost(uint64, tag = "1")]
    /// #     pub id: u64,
    /// # }
    /// use ulo::{BoxError, ErrorHandler, injectable};
    /// use ulo_grpc::{CallError, ErrorKind, Grpc, GrpcCx, Reply, Response};
    ///
    /// /// Answers a `NotFound` with an empty user, marked as a cache miss.
    /// #[injectable]
    /// pub struct EmptyOnMiss;
    ///
    /// impl ErrorHandler<Grpc> for EmptyOnMiss {
    ///     async fn handle(&self, err: BoxError, cx: &GrpcCx) -> Result<Reply, BoxError> {
    ///         match err.downcast_ref::<CallError>() {
    ///             Some(call) if call.kind() == ErrorKind::NotFound => {
    ///                 Ok(cx.reply(Response::new(User::default()).metadata("x-cache", "miss"))?)
    ///             }
    ///             _ => Err(err),
    ///         }
    ///     }
    /// }
    /// ```
    pub fn reply<V: IntoGrpcReply>(&self, value: V) -> Result<Reply, IntoReplyError> {
        value.into_grpc_reply()
    }

    /// A reply stream, or [`Response`] around one with reply metadata, as a handler returning it is
    /// answered: each `Ok` item written as a message, an `Err` item run through the matched
    /// handler's error handlers on the late path and written in the trailers, which end the
    /// stream.
    ///
    /// # Errors
    ///
    /// `IntoReplyError` for a `Response` holding an entry its builder refused, before any message
    /// is written.
    pub fn reply_stream<S: IntoGrpcStream>(&self, stream: S) -> Result<Reply, IntoReplyError> {
        stream.into_grpc_stream(self)
    }

    /// `status` as a trailers-only reply: no message, the status's code, message, details and
    /// metadata in the response headers, a name its metadata may not carry dropped and logged at
    /// `warn`. Answered with `Ok` from an error handler, it claims the error and ends the error
    /// handlers; an interceptor answers it in place of calling `next`.
    ///
    /// The status's message and the text in its details pass through the app's redaction, as a
    /// status returned as an error does: a registered `Secret` in them reaches the caller as
    /// `[redacted]`. Its code and metadata are sent as built. Returning the same `Status` as the
    /// error instead offers it to the next error handler rather than claiming the error.
    pub fn reply_status(&self, status: Status) -> Reply {
        dispatch::status_reply(crate::status::redacted_status(status, &self.inner.app))
    }

    /// The request body, once: the first body-consuming extractor takes it.
    pub(crate) fn take_body(&self) -> Option<HttpBody> {
        self.inner.body.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl AsRef<ExecutionRef> for GrpcCx {
    fn as_ref(&self) -> &ExecutionRef {
        &self.inner.exec
    }
}

impl FromCall<Grpc> for GrpcCx {
    async fn from_call(cx: &GrpcCx) -> Result<Self, ExtractError> {
        Ok(cx.clone())
    }
}

/// A call's request metadata: the request's HTTP/2 headers, `grpc-timeout` and `content-type`
/// among them, as tonic's [`MetadataMap`]. A handler parameter and what [`GrpcCx::metadata`]
/// answers, both as the pre-dispatch stage left the headers; and an execution input, read as
/// `Dep<GrpcMetadata>`, as the client sent them. A token guard reads a bearer token from it.
/// `Debug` prints the keys only.
#[derive(Clone, Default)]
pub struct GrpcMetadata {
    pub(crate) map: MetadataMap,
}

/// Keys only: a bearer token travels in a value, and `{:?}` of the metadata is written to logs.
/// A binary key is the one ending in `-bin`.
impl fmt::Debug for GrpcMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrpcMetadata").field("keys", &metadata_keys(&self.map)).finish()
    }
}

impl GrpcMetadata {
    /// tonic's metadata map, for a binary `-bin` value (`map().get_bin(key)`) or every value under
    /// a repeated key (`map().get_all(key)`).
    pub fn map(&self) -> &MetadataMap {
        &self.map
    }

    /// The ASCII value under `key`, the first when the key repeats; `None` when absent, when not
    /// visible ASCII, and for a key ending `-bin`, whose value [`map`](Self::map) reads.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.map.get(key).and_then(|value| value.to_str().ok())
    }

    pub(crate) fn from_headers(headers: &http::HeaderMap) -> Self {
        GrpcMetadata { map: MetadataMap::from_headers(headers.clone()) }
    }
}

/// The caller's address, as an execution input an injection point reads as `Dep<PeerAddr>`.
/// Seeded only when the listener reports the peer's address; [`GrpcCx::peer`] reads the same
/// address as an `Option`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerAddr(pub SocketAddr);

/// A reply message with reply metadata: `Response::new(user).metadata("x-cache", "miss")`. Wraps a
/// reply stream the same way, `Response::new(stream)`, for a streaming method's reply headers.
///
/// [`metadata`](Self::metadata) and [`metadata_entry`](Self::metadata_entry) write the reply's
/// headers, its initial metadata; [`trailer`](Self::trailer) and
/// [`trailer_entry`](Self::trailer_entry) its trailers, the trailing metadata written beside
/// `grpc-status` when the reply ends. A unary reply's trailers follow its message. A stream's are
/// set when the reply is built and written when the stream ends on its own: after its last item,
/// or with the status of an `Err` item, beside that status's own metadata. A stream the server
/// ends, at the deadline, at the drain's end or after a panic, ends with the status alone.
///
/// [`metadata`](Self::metadata) and [`trailer`](Self::trailer) build their entry as
/// [`MetadataEntry::ascii`] does, and a key or value it refuses, a reserved name among them, fails
/// the reply: converting the `Response` answers `IntoReplyError` holding the first refusal's
/// [`MetadataError`], which names the key and the reason, and nothing is written. The error
/// handlers see a `CallError` of kind `Internal` with that `IntoReplyError` as its source, and
/// unclaimed it is sent as INTERNAL with the message withheld, as HTTP sends a reply whose header
/// does not parse as a 500.
///
/// ```
/// use ulo_grpc::{MetadataEntry, MetadataError, Response};
///
/// let reply = Response::new(())
///     .metadata("x-cache", "miss")
///     .trailer("x-rows", "12")
///     .trailer_entry(MetadataEntry::binary("x-digest-bin", vec![0x00, 0xff])?);
/// # let _ = reply;
/// # Ok::<(), MetadataError>(())
/// ```
///
/// [`uncompressed`](Self::uncompressed) sends the reply's messages uncompressed on a server that
/// would compress them.
pub struct Response<T> {
    pub(crate) message: T,
    pub(crate) metadata: MetadataMap,
    pub(crate) trailers: MetadataMap,
    /// The first entry `metadata` or `trailer` refused, which fails the reply.
    pub(crate) refused: Option<MetadataError>,
    pub(crate) uncompressed: bool,
}

/// Metadata and trailers print their keys only: a reply can carry a token in either.
impl<T: fmt::Debug> fmt::Debug for Response<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("message", &self.message)
            .field("metadata", &metadata_keys(&self.metadata))
            .field("trailers", &metadata_keys(&self.trailers))
            .field("refused", &self.refused)
            .field("uncompressed", &self.uncompressed)
            .finish()
    }
}

fn metadata_keys(map: &MetadataMap) -> Vec<&str> {
    map.keys()
        .map(|key| match key {
            tonic::metadata::KeyRef::Ascii(key) => key.as_str(),
            tonic::metadata::KeyRef::Binary(key) => key.as_str(),
        })
        .collect()
}

impl<T> Response<T> {
    /// `message`, a reply message or a reply stream, with no metadata or trailers, compressed as
    /// the server's settings agree.
    pub fn new(message: T) -> Self {
        Response { message, metadata: MetadataMap::new(), trailers: MetadataMap::new(), refused: None, uncompressed: false }
    }

    /// Every message of this reply sent uncompressed, flag 0 and no `grpc-encoding`, though the
    /// caller's `grpc-accept-encoding` and [`Server::send_encodings`](crate::Server::send_encodings)
    /// agree on an encoding: for a reply mixing a secret with text the caller chose, whose
    /// compressed length would disclose the secret, as TLS compression did (CRIME). On a stream it
    /// covers every item; no setting sends one item uncompressed apart from the rest.
    pub fn uncompressed(mut self) -> Self {
        self.uncompressed = true;
        self
    }

    /// One ASCII entry on the reply's headers, built as [`MetadataEntry::ascii`] builds it; a key
    /// or value it refuses fails the reply. A key written twice carries both values.
    pub fn metadata(mut self, key: &'static str, value: &str) -> Self {
        match MetadataEntry::ascii(key, value) {
            Ok(entry) => entry.append_to(&mut self.metadata),
            Err(refused) => self.refuse(refused),
        }
        self
    }

    /// One entry on the reply's headers, ASCII or binary. A key written twice carries both values.
    pub fn metadata_entry(mut self, entry: MetadataEntry) -> Self {
        entry.append_to(&mut self.metadata);
        self
    }

    /// One ASCII entry on the reply's trailers, built as [`MetadataEntry::ascii`] builds it; a key
    /// or value it refuses fails the reply. A key written twice carries both values.
    pub fn trailer(mut self, key: &'static str, value: &str) -> Self {
        match MetadataEntry::ascii(key, value) {
            Ok(entry) => entry.append_to(&mut self.trailers),
            Err(refused) => self.refuse(refused),
        }
        self
    }

    /// One entry on the reply's trailers, ASCII or binary. A key written twice carries both values.
    pub fn trailer_entry(mut self, entry: MetadataEntry) -> Self {
        entry.append_to(&mut self.trailers);
        self
    }

    /// The message or stream, the metadata and trailers dropped.
    pub fn into_inner(self) -> T {
        self.message
    }

    fn refuse(&mut self, refused: MetadataError) {
        self.refused.get_or_insert(refused);
    }

    /// The message, headers and trailers, or the first refusal as the conversion's failure.
    fn parts(self) -> Result<(T, MetadataMap, MetadataMap), IntoReplyError> {
        match self.refused {
            Some(refused) => Err(IntoReplyError::new(refused)),
            None => Ok((self.message, self.metadata, self.trailers)),
        }
    }
}

/// `reply`, marked [`Uncompressed`] for the server to send it so when `uncompressed`.
fn marked(mut reply: Reply, uncompressed: bool) -> Reply {
    if uncompressed {
        reply.extensions_mut().insert(Uncompressed);
    }
    reply
}

/// A reply of one message, what a unary or client-streaming handler returns and
/// [`GrpcCx::reply`] takes: the message, or [`Response`] around it with reply metadata. `()` is
/// one too, being prost's `google.protobuf.Empty`. The conversion fails for a `Response` holding
/// an entry its builder refused.
pub trait IntoGrpcReply: Send + 'static {
    /// The prost message the reply carries, which `#[ulo_grpc::method]` compares with the
    /// marker's `Response`.
    type Message;
    /// The reply, encoded: status 200, `content-type: application/grpc`, the message in one
    /// data frame and `grpc-status: 0` in the trailers.
    fn into_grpc_reply(self) -> Result<Reply, IntoReplyError>;
}

impl<T: prost::Message + Default + Send + 'static> IntoGrpcReply for T {
    type Message = T;

    fn into_grpc_reply(self) -> Result<Reply, IntoReplyError> {
        Ok(dispatch::encode_one(self, MetadataMap::new(), MetadataMap::new()))
    }
}

impl<T: prost::Message + Default + Send + 'static> IntoGrpcReply for Response<T> {
    type Message = T;

    fn into_grpc_reply(self) -> Result<Reply, IntoReplyError> {
        let uncompressed = self.uncompressed;
        let (message, metadata, trailers) = self.parts()?;
        Ok(marked(dispatch::encode_one(message, metadata, trailers), uncompressed))
    }
}

/// A reply stream, what a server-streaming or bidi handler returns and [`GrpcCx::reply_stream`]
/// takes: any stream of [`IntoGrpcItem`]s, or [`Response`] around one with reply metadata. The
/// conversion fails for a `Response` holding an entry its builder refused.
pub trait IntoGrpcStream: Send + 'static {
    /// The prost message each item carries, which `#[ulo_grpc::method]` compares with the
    /// marker's `Response`.
    type Message;
    /// The reply, its body writing each item as it is ready; `cx` is the call whose error
    /// handlers an `Err` item reaches.
    fn into_grpc_stream(self, cx: &GrpcCx) -> Result<Reply, IntoReplyError>;
}

impl<S> IntoGrpcStream for S
where
    S: Stream + Send + 'static,
    S::Item: IntoGrpcItem,
{
    type Message = <S::Item as IntoGrpcItem>::Message;

    fn into_grpc_stream(self, cx: &GrpcCx) -> Result<Reply, IntoReplyError> {
        Ok(dispatch::encode_stream(self, MetadataMap::new(), MetadataMap::new(), cx))
    }
}

impl<S> IntoGrpcStream for Response<S>
where
    S: Stream + Send + 'static,
    S::Item: IntoGrpcItem,
{
    type Message = <S::Item as IntoGrpcItem>::Message;

    fn into_grpc_stream(self, cx: &GrpcCx) -> Result<Reply, IntoReplyError> {
        let uncompressed = self.uncompressed;
        let (stream, metadata, trailers) = self.parts()?;
        Ok(marked(dispatch::encode_stream(stream, metadata, trailers, cx), uncompressed))
    }
}

/// One item of a reply stream: a message, or an error whose kind survives into the error handlers
/// on the late path, since it converts into a `CallError`. This crate implements it for
/// `Result<T, E>`, `T` the message and `E` any error converting into a [`CallError`], a
/// [`Classify`](crate::Classify) type among them. An item ending the stream with a
/// `tonic::Status` of its own, its trailing metadata included, is
/// [`from_status(status)`](crate::from_status).
///
/// A bare prost message is not an item here: an impl over every prost message would overlap the
/// one for `Result`, for which prost may implement `Message` in a later release. A stream of bare
/// messages is written `stream.map(Ok::<_, CallError>)`, or the crate defining the message, the
/// one `ulo-build` writes it into, implements the trait for it, after which a stream of it is a
/// reply stream:
///
/// ```
/// use ulo_grpc::{CallError, IntoGrpcItem};
///
/// #[derive(Clone, PartialEq, ulo_grpc::prost::Message)]
/// #[prost(prost_path = "ulo_grpc::prost")]
/// pub struct Tick {
///     #[prost(uint64, tag = "1")]
///     pub n: u64,
/// }
///
/// impl IntoGrpcItem for Tick {
///     type Message = Tick;
///
///     fn into_grpc_item(self) -> Result<Tick, CallError> {
///         Ok(self)
///     }
/// }
/// ```
pub trait IntoGrpcItem: Send + 'static {
    /// The prost message an `Ok` item carries.
    type Message: prost::Message + Default + Send + 'static;
    /// The message, or the error that ends the stream.
    fn into_grpc_item(self) -> Result<Self::Message, CallError>;
}

impl<T, E> IntoGrpcItem for Result<T, E>
where
    T: prost::Message + Default + Send + 'static,
    E: Into<CallError> + Send + 'static,
{
    type Message = T;

    fn into_grpc_item(self) -> Result<T, CallError> {
        self.map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use super::*;

    fn refusal(converted: Result<Reply, IntoReplyError>) -> MetadataError {
        let error = converted.err().unwrap_or_else(|| panic!("the reply converted"));
        error.source().and_then(|source| source.downcast_ref::<MetadataError>()).cloned().unwrap_or_else(|| panic!("no refusal in {error:?}"))
    }

    /// The first entry refused is the one the reply fails with, whichever position it is in.
    #[test]
    fn a_reply_fails_with_its_first_refusal() {
        let reply = Response::new(()).metadata("x-a", "1").trailer("te", "trailers").metadata("grpc-x", "v");
        assert_eq!(refusal(reply.into_grpc_reply()), MetadataError::Reserved { key: "te".into() });
    }

    fn credentials() -> MetadataMap {
        let mut map = MetadataMap::new();
        map.insert("authorization", "Bearer s3cr3t".parse().unwrap());
        map.insert_bin("x-digest-bin", tonic::metadata::BinaryMetadataValue::from_bytes(b"b1nary"));
        map
    }

    fn assert_keys_only(text: &str) {
        for secret in ["s3cr3t", "Bearer", "b1nary", "YjFuYXJ5"] {
            assert!(!text.contains(secret), "{secret} appears in {text}");
        }
        assert!(text.contains("authorization") && text.contains("x-digest-bin"), "the keys are kept: {text}");
    }

    #[test]
    fn the_metadata_s_debug_output_carries_keys_and_no_value() {
        assert_keys_only(&format!("{:?}", GrpcMetadata { map: credentials() }));
    }

    #[test]
    fn a_request_s_debug_output_carries_its_message_and_no_metadata_value() {
        let request = crate::extract::Request { message: "hello", metadata: GrpcMetadata { map: credentials() } };
        let text = format!("{request:?}");
        assert!(text.contains("hello"), "the message is kept: {text}");
        assert_keys_only(&text);
    }

    #[test]
    fn a_reply_s_debug_output_carries_no_metadata_or_trailer_value() {
        let mut reply = Response::new("hello");
        reply.metadata = credentials();
        reply.trailers = credentials();
        let text = format!("{reply:?}");
        assert!(text.contains("hello"), "the message is kept: {text}");
        assert_keys_only(&text);
    }
}
