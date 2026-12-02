//! A reply of `Bytes` is a binary payload, as a request of `Bytes` is: a handler answering one, bare,
//! as the `Ok` side of a `Result`, or as the items of a reply stream, is refused when the server
//! prepares on a link whose codec is JSON, and a JSON client reading `Bytes` is refused before it
//! connects. `Vec<u8>` and a user's own type named `Bytes` are ordinary serde values; `Option<Bytes>`
//! mounts, and a call whose reply writes raw bytes fails on a JSON link. A CBOR link carries each of
//! them as a byte string.

use std::future::IntoFuture;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt, stream};
use ulo::app::Bound as Listening;
use ulo::scope::Auto;
use ulo::{
    App, AppHandle, BoxError, Construct, ConstructError, Controller, Dependencies, HandlerSpec, Handlers, Module, ModuleDef, ModuleIdentity, Mount,
    Resolver, Signal, StartupError, controller, handlers,
};
use ulo_rpc::{Bytes, CallError, Classify, Codec, ErrorKind, PayloadKind, Reply, Rpc, RpcClient, RpcCx, RpcHandler};
use ulo_rpc_tcp::Tcp;
use ulo_runtime_tokio::Tokio;

const PATIENCE: Duration = Duration::from_secs(10);

const BLOB: [u8; 3] = [0x00, 0xfe, 0xff];

fn blob() -> Bytes {
    Bytes::from_static(&BLOB)
}

#[derive(Debug, Classify)]
#[classify(conflict)]
struct Taken;

impl std::fmt::Display for Taken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the name is taken")
    }
}

impl std::error::Error for Taken {}

type Blob = Bytes;

/// A user's own type that is not `bytes::Bytes`.
mod own {
    #[derive(serde::Serialize)]
    pub struct Bytes(pub Vec<u8>);
}

#[controller]
struct Binary;

#[handlers]
impl Binary {
    #[ulo_rpc::message("bin.bare")]
    fn bare(&self) -> Bytes {
        blob()
    }

    #[ulo_rpc::message("bin.result")]
    fn result(&self) -> Result<Bytes, Taken> {
        Ok(blob())
    }

    #[ulo_rpc::message("bin.aliased")]
    fn aliased(&self) -> Blob {
        blob()
    }

    #[ulo_rpc::message("bin.aliased_result")]
    fn aliased_result(&self) -> Result<Blob, CallError> {
        Ok(blob())
    }

    #[ulo_rpc::message("bin.stream")]
    fn stream(&self) -> impl Stream<Item = Result<Bytes, CallError>> + use<> {
        stream::iter([Ok(blob())])
    }

    #[ulo_rpc::message("bin.stream_result")]
    fn stream_result(&self) -> Result<impl Stream<Item = Result<Bytes, CallError>> + use<>, Taken> {
        Ok(stream::iter([Ok(blob())]))
    }

    #[ulo_rpc::message("bin.boxed")]
    fn boxed(&self) -> BoxStream<'static, Result<Blob, CallError>> {
        stream::iter([Ok(blob())]).boxed()
    }
}

/// Answers `T`, which the controller's registration decides.
#[controller]
struct Generic<T: Send + 'static> {
    #[construct(default)]
    _of: std::marker::PhantomData<fn() -> T>,
}

#[handlers]
impl<T: Default + serde::Serialize + Send + 'static> Generic<T> {
    #[ulo_rpc::message("generic.reply")]
    fn reply(&self) -> T {
        T::default()
    }
}

#[controller]
struct Ordinary;

#[handlers]
impl Ordinary {
    #[ulo_rpc::message("ord.vec")]
    fn vec(&self) -> Vec<u8> {
        BLOB.to_vec()
    }

    #[ulo_rpc::message("ord.vec_result")]
    fn vec_result(&self) -> Result<Vec<u8>, Taken> {
        Ok(BLOB.to_vec())
    }

    #[ulo_rpc::message("ord.text")]
    fn text(&self) -> String {
        "hi".to_owned()
    }

    #[ulo_rpc::message("ord.optional")]
    fn optional(&self) -> Option<Bytes> {
        Some(blob())
    }

    #[ulo_rpc::message("ord.optional_stream")]
    fn optional_stream(&self) -> impl Stream<Item = Result<Option<Bytes>, CallError>> + use<> {
        stream::iter([Ok(Some(blob()))])
    }

    #[ulo_rpc::event("ord.optional_event")]
    fn optional_event(&self) -> Option<Bytes> {
        Some(blob())
    }

    #[ulo_rpc::message("ord.own")]
    fn own(&self) -> own::Bytes {
        own::Bytes(BLOB.to_vec())
    }

    #[ulo_rpc::message("ord.nothing")]
    fn nothing(&self) -> Result<(), Taken> {
        Ok(())
    }

    #[ulo_rpc::message("ord.vec_stream")]
    fn vec_stream(&self) -> impl Stream<Item = Result<Vec<u8>, CallError>> + use<> {
        stream::iter([Ok(BLOB.to_vec())])
    }
}

/// A hand-written controller declaring its replies: a request that answers `Bytes`, and an event,
/// which answers nothing whatever it declares.
struct Hand;

impl Construct for Hand {
    type Scope = Auto;

    fn dependencies(d: &mut Dependencies) {
        d.mark::<Self>();
    }

    async fn construct(_: &Resolver<'_>) -> Result<Self, ConstructError> {
        Ok(Hand)
    }
}

async fn raw(cx: RpcCx) -> Result<Reply, BoxError> {
    Ok(cx.reply(&blob())?)
}

async fn nothing(_cx: RpcCx) -> Result<Reply, BoxError> {
    Ok(Reply::None)
}

impl Controller for Hand {}

impl Handlers for Hand {
    fn mount(m: &mut Mount<'_>) {
        m.handler(HandlerSpec::<Rpc, _>::new("raw", RpcHandler::message(raw).reply_payload(PayloadKind::Binary)).route("hand.raw"));
        m.handler(HandlerSpec::<Rpc, _>::new("noted", RpcHandler::event(nothing).reply_payload(PayloadKind::Binary)).route("hand.noted"));
    }
}

struct Root(fn(&mut ModuleDef<'_>));

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        (self.0)(m);
    }
}

async fn listen(register: fn(&mut ModuleDef<'_>), codec: Codec) -> Result<App<Listening>, StartupError> {
    App::builder(Root(register))
        .runtime(Tokio::current())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects")
        .bind(ulo_rpc::Server::new(Tcp::new("127.0.0.1:0").codec(codec)))
        .listen()
        .await
}

async fn refused(register: fn(&mut ModuleDef<'_>)) -> String {
    let Err(error) = listen(register, Codec::Json).await else { panic!("listen() accepted a binary reply on a JSON link") };
    assert!(matches!(error, StartupError::Configure(_)), "{error}");
    error.to_string()
}

fn every_binary_reply(m: &mut ModuleDef<'_>) {
    m.controller::<Binary>();
    m.controller::<Generic<Bytes>>();
    m.controller::<Hand>();
}

#[tokio::test]
async fn every_spelling_of_a_binary_reply_is_refused_on_a_json_link() {
    let text = refused(|m| {
        every_binary_reply(m);
        m.controller::<Ordinary>();
    })
    .await;
    for (spelling, handler, pattern) in [
        ("`Bytes`", "bare", "bin.bare"),
        ("`Result<Bytes, E>`", "result", "bin.result"),
        ("an alias", "aliased", "bin.aliased"),
        ("`Result<alias, E>`", "aliased_result", "bin.aliased_result"),
        ("a stream of `Bytes`", "stream", "bin.stream"),
        ("`Result<impl Stream<Item = Result<Bytes, E>>, E>`", "stream_result", "bin.stream_result"),
        ("a boxed stream of an alias", "boxed", "bin.boxed"),
    ] {
        assert!(text.contains(&format!("Binary::{handler}` in Root (pattern `{pattern}`) answers with a binary payload")), "{spelling} is refused: {text}");
    }
    assert!(text.contains("Generic<Bytes>::reply` in Root (pattern `generic.reply`) answers with a binary payload"), "a type parameter resolved to `Bytes` is refused: {text}");
    assert!(text.contains("Hand::raw` in Root (pattern `hand.raw`) answers with a binary payload"), "a hand-written declaration is refused: {text}");
    assert!(text.contains("JSON codec cannot carry; set `.codec(Codec::Cbor)` on the link"), "the refusal names the codec that carries it: {text}");
    assert!(text.contains("the tcp link's JSON codec"), "the refusal names the link: {text}");
    assert!(!text.contains("ord."), "no ordinary serde reply is refused: {text}");
    assert!(!text.contains("hand.noted"), "an event answers nothing, so its declaration is not read: {text}");
}

#[tokio::test]
async fn an_ordinary_serde_reply_is_accepted_on_a_json_link() {
    let app = listen(
        |m| {
            m.controller::<Ordinary>();
            m.controller::<Generic<Vec<u8>>>();
        },
        Codec::Json,
    )
    .await;
    if let Err(error) = &app {
        panic!("a JSON link refused an ordinary reply: {error}");
    }
}

#[tokio::test]
async fn every_spelling_of_a_binary_reply_is_accepted_on_a_cbor_link() {
    let app = listen(every_binary_reply, Codec::Cbor).await;
    if let Err(error) = &app {
        panic!("a CBOR link refused a binary reply: {error}");
    }
}

struct Running {
    handle: AppHandle,
    serving: tokio::task::JoinHandle<()>,
    client: RpcClient,
}

async fn start(register: fn(&mut ModuleDef<'_>), codec: Codec) -> Running {
    let app = listen(register, codec).await.expect("the server binds");
    let addr = app.addresses().first().map(|bound| bound.addr).expect("the server's address");
    let handle = app.handle();
    let serving = tokio::spawn(async move {
        let _ = app.serve(std::future::pending::<Signal>()).await;
    });
    let client = RpcClient::new(Tcp::new(addr.to_string()).codec(codec), Arc::new(Tokio::current())).expect("a client on the bound address");
    Running { handle, serving, client }
}

impl Running {
    async fn stop(self) {
        let _ = tokio::time::timeout(PATIENCE, self.handle.close(Signal::new("test"))).await.expect("close finished in time");
        let _ = tokio::time::timeout(PATIENCE, self.serving).await.expect("serve ended in time");
    }
}

#[tokio::test]
async fn a_binary_reply_comes_back_as_the_same_bytes_over_a_cbor_link() {
    let app = start(every_binary_reply, Codec::Cbor).await;
    for pattern in ["bin.bare", "bin.result", "bin.aliased", "bin.aliased_result", "hand.raw"] {
        let reply = tokio::time::timeout(PATIENCE, app.client.request::<_, Bytes>(pattern, &())).await.expect("in time");
        assert_eq!(reply.unwrap_or_else(|error| panic!("{pattern}: {error}")), blob(), "{pattern}");
    }
    for pattern in ["bin.stream", "bin.stream_result", "bin.boxed"] {
        let items = tokio::time::timeout(PATIENCE, async {
            let stream = app.client.stream::<_, Bytes>(pattern, &()).await.unwrap_or_else(|error| panic!("{pattern}: {error}"));
            stream.map(|item| item.expect("an item")).collect::<Vec<Bytes>>().await
        })
        .await
        .expect("in time");
        assert_eq!(items, [blob()], "{pattern}");
    }
    app.stop().await;
}

#[tokio::test]
async fn a_vec_of_u8_reply_is_a_json_array_of_numbers() {
    let app = start(
        |m| {
            m.controller::<Ordinary>();
        },
        Codec::Json,
    )
    .await;
    let numbers = tokio::time::timeout(PATIENCE, app.client.request::<_, serde_json::Value>("ord.vec", &())).await.expect("in time");
    assert_eq!(numbers.expect("an answer"), serde_json::json!([0, 254, 255]));
    for pattern in ["ord.vec", "ord.vec_result"] {
        let bytes = tokio::time::timeout(PATIENCE, app.client.request::<_, Vec<u8>>(pattern, &())).await.expect("in time");
        assert_eq!(bytes.unwrap_or_else(|error| panic!("{pattern}: {error}")), BLOB, "{pattern}");
    }
    let items = tokio::time::timeout(PATIENCE, async {
        let stream = app.client.stream::<_, Vec<u8>>("ord.vec_stream", &()).await.expect("the stream opens");
        stream.map(|item| item.expect("an item")).collect::<Vec<Vec<u8>>>().await
    })
    .await
    .expect("in time");
    assert_eq!(items, [BLOB.to_vec()]);
    app.stop().await;
}

/// A reply that writes raw bytes without declaring a binary reply, `Some(Bytes)` or a hand-written
/// handler's `cx.reply(&bytes)`, mounts on a JSON link and fails its call `Internal` with reason
/// `binary_unsupported`.
#[tokio::test]
async fn an_undeclared_raw_bytes_reply_fails_its_call_on_a_json_link() {
    fn undeclared(m: &mut ModuleDef<'_>) {
        m.controller::<Ordinary>();
        m.controller::<Undeclared>();
    }
    let app = start(undeclared, Codec::Json).await;
    for pattern in ["ord.optional", "hand.undeclared"] {
        let answer = tokio::time::timeout(PATIENCE, app.client.request::<_, serde_json::Value>(pattern, &())).await.expect("in time");
        let error = answer.expect_err(pattern);
        assert_eq!(error.kind(), ErrorKind::Internal, "{pattern}: {error:?}");
        assert_eq!(error.reason(), Some("binary_unsupported"), "{pattern}: {error:?}");
    }
    let refused = tokio::time::timeout(PATIENCE, async {
        match app.client.stream::<_, serde_json::Value>("ord.optional_stream", &()).await {
            Err(error) => error,
            Ok(items) => std::pin::pin!(items).next().await.expect("an item or the call's error").expect_err("the item is refused"),
        }
    })
    .await
    .expect("in time");
    assert_eq!((refused.kind(), refused.reason()), (ErrorKind::Internal, Some("binary_unsupported")), "{refused:?}");
    app.stop().await;
}

/// An event handler's value is dropped unwritten, so one that writes raw bytes does not fail the
/// event, sent as an event or as a request.
#[tokio::test]
async fn an_events_raw_bytes_value_is_dropped_not_refused_on_a_json_link() {
    let app = start(|m| { m.controller::<Ordinary>(); }, Codec::Json).await;
    let answer = tokio::time::timeout(PATIENCE, app.client.request::<_, ()>("ord.optional_event", &())).await.expect("in time");
    answer.expect("the request to an event is answered empty");
    tokio::time::timeout(PATIENCE, app.client.emit("ord.optional_event", &())).await.expect("in time").expect("the event is sent");
    app.stop().await;
}

/// The same undeclared reply is a byte string on a CBOR link.
#[tokio::test]
async fn an_undeclared_raw_bytes_reply_is_accepted_on_a_cbor_link() {
    let app = start(|m| { m.controller::<Ordinary>(); }, Codec::Cbor).await;
    let reply = tokio::time::timeout(PATIENCE, app.client.request::<_, Option<Bytes>>("ord.optional", &())).await.expect("in time");
    assert_eq!(reply.expect("answered"), Some(blob()));
    app.stop().await;
}

struct Undeclared;

impl Construct for Undeclared {
    type Scope = Auto;

    fn dependencies(d: &mut Dependencies) {
        d.mark::<Self>();
    }

    async fn construct(_: &Resolver<'_>) -> Result<Self, ConstructError> {
        Ok(Undeclared)
    }
}

impl Controller for Undeclared {}

impl Handlers for Undeclared {
    fn mount(m: &mut Mount<'_>) {
        m.handler(HandlerSpec::<Rpc, _>::new("undeclared", RpcHandler::message(raw)).route("hand.undeclared"));
    }
}

/// The call's error, `None` when it answers or is still waiting after `PATIENCE`.
async fn refusal<T>(call: impl std::future::Future<Output = Result<T, ulo_rpc::RpcError>>) -> Option<ulo_rpc::RpcError> {
    tokio::time::timeout(PATIENCE, call).await.ok().and_then(Result::err)
}

/// A JSON client reading `Bytes` fails the call before it connects: a listener on the address it
/// would dial sees no connection.
#[tokio::test]
async fn a_json_client_reading_bytes_never_connects() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
    listener.set_nonblocking(true).expect("a non-blocking listener");
    let addr = listener.local_addr().expect("its address");
    let client = RpcClient::new(Tcp::new(addr.to_string()), Arc::new(Tokio::current())).expect("a client");
    let refusals = [
        ("request", refusal(client.request::<_, Bytes>("x.get", &()).into_future()).await),
        ("stream", refusal(client.stream::<_, Bytes>("x.watch", &()).into_future()).await),
        ("send_stream", refusal(client.send_stream::<_, Bytes>("x.put", stream::iter([1u32])).into_future()).await),
        ("duplex", refusal(client.duplex::<_, Bytes>("x.echo", stream::iter([1u32])).into_future()).await),
    ];
    for (shape, refused) in refusals {
        let error = refused.unwrap_or_else(|| panic!("{shape} reading `Bytes` on a JSON link must fail"));
        assert_eq!((error.kind(), error.reason()), (ErrorKind::BadRequest, Some("binary_unsupported")), "{shape}: {error:?}");
        assert!(error.message().contains("`.codec(Codec::Cbor)`"), "{shape}: {error:?}");
    }
    assert_eq!(listener.accept().err().map(|error| error.kind()), Some(std::io::ErrorKind::WouldBlock), "a refused call connected");
}
