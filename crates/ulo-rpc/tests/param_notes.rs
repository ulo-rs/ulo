//! What a parameter notes reaches the server whatever spells its type: an alias, `Option<P>`, a
//! controller's type parameter, and an extractor of the application's own that forwards the notes
//! of the one it wraps. A binary
//! payload, the `Bytes` items of a streamed request included, on a JSON link is refused when the
//! server prepares, and a streamed request makes the handler's shape client-streaming, or bidi
//! beside a streamed reply.

use futures_util::{Stream, stream};
use ulo::{App, ModuleDef, Module, ModuleIdentity, Shape, StartupError, controller, handlers};
use ulo_rpc::{Bytes, CallError, Codec, ExtractError, FromCall, Inbound, ParamNotes, Payload, Rpc, RpcCx};
use ulo_rpc_tcp::Tcp;
use ulo_runtime_tokio::Tokio;

struct Root(fn(&mut ModuleDef<'_>));

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        (self.0)(m);
    }
}

type Raw = Payload<Bytes>;

/// Reads `Bytes` and forwards its notes.
struct Blob(#[allow(dead_code)] Bytes);

impl FromCall<Rpc> for Blob {
    const CONSUMES_BODY: bool = true;

    fn notes(notes: &mut ParamNotes) {
        <Bytes as FromCall<Rpc>>::notes(notes);
    }

    async fn from_call(cx: &RpcCx) -> Result<Self, ExtractError> {
        <Bytes as FromCall<Rpc>>::from_call(cx).await.map(Blob)
    }
}

#[controller]
struct Blobs;

#[handlers]
impl Blobs {
    #[ulo_rpc::message("blobs.aliased")]
    fn aliased(&self, _blob: Raw) {}

    #[ulo_rpc::message("blobs.bare")]
    fn bare(&self, _blob: Bytes) {}

    #[ulo_rpc::message("blobs.optional")]
    fn optional(&self, _blob: Option<Payload<Bytes>>) {}

    #[ulo_rpc::message("blobs.forwarded")]
    fn forwarded(&self, _blob: Blob) {}

    #[ulo_rpc::message("blobs.text")]
    fn text(&self, _text: Payload<String>) {}
}

/// Generic over its handlers' parameter type: registered with `Bytes` its one handler takes a
/// binary payload, and with `Inbound<u32>` a streamed request.
#[controller]
struct Generic<P: Send + 'static> {
    #[construct(default)]
    _of: std::marker::PhantomData<fn() -> P>,
}

#[handlers]
impl<P: FromCall<Rpc>> Generic<P> {
    #[ulo_rpc::message("generic.call")]
    fn generic(&self, _p: P) {}
}

#[tokio::test]
async fn every_spelling_of_a_binary_payload_is_refused_on_a_json_link() {
    let app = App::builder(Root(|m| {
        m.controller::<Blobs>();
        m.controller::<Generic<Bytes>>();
    }))
    .runtime(Tokio::current())
    .wire()
    .expect("the app wires")
    .connect()
    .await
    .expect("the app connects");
    let Err(error) = app.bind(ulo_rpc::Server::new(Tcp::new("127.0.0.1:0"))).listen().await else {
        panic!("listen() accepted binary payloads on a JSON link")
    };
    assert!(matches!(error, StartupError::Configure(_)), "{error}");
    let text = error.to_string();
    for (spelling, handler, pattern) in [
        ("an alias", "aliased", "blobs.aliased"),
        ("`Bytes`", "bare", "blobs.bare"),
        ("`Option<Payload<Bytes>>`", "optional", "blobs.optional"),
        ("an extractor forwarding `Bytes`'s notes", "forwarded", "blobs.forwarded"),
    ] {
        assert!(text.contains(&format!("Blobs::{handler}` in Root (pattern `{pattern}`) takes a binary payload")), "{spelling} is refused: {text}");
    }
    assert!(text.contains("(pattern `generic.call`) takes a binary payload"), "a controller's type parameter is refused: {text}");
    assert!(!text.contains("blobs.text"), "a `Payload<String>` notes no binary payload: {text}");
}

type Chunks = Inbound<Bytes>;

/// Reads `Inbound<Bytes>` and forwards its notes.
struct Relay(#[allow(dead_code)] Inbound<Bytes>);

impl FromCall<Rpc> for Relay {
    const CONSUMES_BODY: bool = true;

    fn notes(notes: &mut ParamNotes) {
        <Inbound<Bytes> as FromCall<Rpc>>::notes(notes);
    }

    async fn from_call(cx: &RpcCx) -> Result<Self, ExtractError> {
        <Inbound<Bytes> as FromCall<Rpc>>::from_call(cx).await.map(Relay)
    }
}

#[controller]
struct Chunked;

#[handlers]
impl Chunked {
    #[ulo_rpc::message("chunks.bare")]
    fn bare(&self, _chunks: Inbound<Bytes>) {}

    #[ulo_rpc::message("chunks.aliased")]
    fn aliased(&self, _chunks: Chunks) {}

    #[ulo_rpc::message("chunks.optional")]
    fn optional(&self, _chunks: Option<Inbound<Bytes>>) {}

    #[ulo_rpc::message("chunks.forwarded")]
    fn forwarded(&self, _chunks: Relay) {}

    #[ulo_rpc::message("chunks.text")]
    fn text(&self, _items: Inbound<String>) {}
}

/// Generic over the item type of the streamed request its one handler takes.
#[controller]
struct OfItems<T: Send + 'static> {
    #[construct(default)]
    _of: std::marker::PhantomData<fn() -> T>,
}

#[handlers]
impl<T: serde::de::DeserializeOwned + Send + 'static> OfItems<T> {
    #[ulo_rpc::message("items.of")]
    fn of(&self, _items: Inbound<T>) {}
}

fn binary_streams(m: &mut ModuleDef<'_>) {
    m.controller::<Chunked>();
    m.controller::<Generic<Inbound<Bytes>>>();
    m.controller::<OfItems<Bytes>>();
}

#[tokio::test]
async fn every_spelling_of_a_binary_streamed_request_is_refused_on_a_json_link() {
    let app = App::builder(Root(binary_streams))
        .runtime(Tokio::current())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects");
    let Err(error) = app.bind(ulo_rpc::Server::new(Tcp::new("127.0.0.1:0"))).listen().await else {
        panic!("listen() accepted a binary streamed request on a JSON link")
    };
    assert!(matches!(error, StartupError::Configure(_)), "{error}");
    let text = error.to_string();
    for (spelling, handler, pattern) in [
        ("`Inbound<Bytes>`", "bare", "chunks.bare"),
        ("an alias", "aliased", "chunks.aliased"),
        ("`Option<Inbound<Bytes>>`", "optional", "chunks.optional"),
        ("an extractor forwarding `Inbound<Bytes>`'s notes", "forwarded", "chunks.forwarded"),
    ] {
        assert!(text.contains(&format!("Chunked::{handler}` in Root (pattern `{pattern}`) takes a binary payload")), "{spelling} is refused: {text}");
    }
    assert!(text.contains("(pattern `generic.call`) takes a binary payload"), "a controller's type parameter is refused: {text}");
    assert!(text.contains("(pattern `items.of`) takes a binary payload"), "an item type bound to `Bytes` is refused: {text}");
    assert!(!text.contains("chunks.text"), "an `Inbound<String>` notes no binary payload: {text}");
}

#[tokio::test]
async fn a_binary_streamed_request_is_accepted_on_a_link_that_carries_binary() {
    let app = App::builder(Root(binary_streams))
        .runtime(Tokio::current())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects");
    let server = app.bind(ulo_rpc::Server::new(Tcp::new("127.0.0.1:0").codec(Codec::Cbor))).listen().await;
    if let Err(error) = &server {
        panic!("a CBOR link refused a binary streamed request: {error}");
    }
}

type Items = Inbound<u32>;

/// Reads `Inbound<u32>` and forwards its notes.
struct Tally(#[allow(dead_code)] Inbound<u32>);

impl FromCall<Rpc> for Tally {
    const CONSUMES_BODY: bool = true;

    fn notes(notes: &mut ParamNotes) {
        <Inbound<u32> as FromCall<Rpc>>::notes(notes);
    }

    async fn from_call(cx: &RpcCx) -> Result<Self, ExtractError> {
        <Inbound<u32> as FromCall<Rpc>>::from_call(cx).await.map(Tally)
    }
}

#[controller]
struct Streams;

#[handlers]
impl Streams {
    #[ulo_rpc::message("streams.aliased")]
    fn aliased(&self, _items: Items) {}

    #[ulo_rpc::message("streams.optional")]
    fn optional(&self, _items: Option<Inbound<u32>>) {}

    #[ulo_rpc::message("streams.forwarded")]
    fn forwarded(&self, _items: Tally) {}

    #[ulo_rpc::message("streams.both")]
    fn both(&self, _items: Items) -> impl Stream<Item = Result<u32, CallError>> + use<> {
        stream::empty()
    }

    #[ulo_rpc::message("streams.unary")]
    fn unary(&self, _n: Payload<u32>) {}
}

#[tokio::test]
async fn every_spelling_of_a_streamed_request_shapes_its_handler() {
    let app = App::builder(Root(|m| {
        m.controller::<Streams>();
        m.controller::<Generic<Inbound<u32>>>();
    }))
    .runtime(Tokio::current())
    .wire()
    .expect("the app wires");
    let shapes: Vec<(&str, Shape)> = app.handlers().iter().map(|info| (info.name(), info.shape())).collect();
    for (spelling, handler, shape) in [
        ("an alias", "aliased", Shape::ClientStreaming),
        ("`Option<Inbound<T>>`", "optional", Shape::ClientStreaming),
        ("an extractor forwarding `Inbound<T>`'s notes", "forwarded", Shape::ClientStreaming),
        ("a streamed request beside a streamed reply", "both", Shape::Bidi),
        ("a `Payload<T>`", "unary", Shape::Unary),
        ("a controller's type parameter", "generic", Shape::ClientStreaming),
    ] {
        assert!(shapes.contains(&(handler, shape)), "{spelling} mounts `{handler}` as {shape:?}: {shapes:?}");
    }
}
