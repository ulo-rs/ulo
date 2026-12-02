//! What a parameter notes reaches the server whatever spells its type: an alias, `Option<P>`,
//! `Valid<P>`, a controller's type parameter, and an extractor of the application's own that
//! forwards the notes of the one it wraps. A `Path<T>` that does not fit its route is refused when the server prepares, and a
//! `Host<T>` read by an embedding whose host keeps its request store to itself. An extractor that
//! wraps `Path<T>` and notes nothing is not checked.

mod o1_support;

use o1_support::{refusal_names, refused, start};
use serde::Deserialize;
use ulo::{App, ModuleDef, StartupError, TypeName, controller, handlers};
use ulo_http::embed::{Embed, EmbedLimits, Embedded};
use ulo_http::{ExtractError, FieldViolation, FromCall, Host, Http, HttpCx, ParamNotes, Path, Valid, Validate};
use ulo_runtime_tokio::Tokio;

/// Two fields on routes naming one parameter, `id`, so every check below fails.
#[derive(Deserialize)]
struct Pair {
    #[allow(dead_code)]
    first: u64,
    #[allow(dead_code)]
    second: u64,
}

impl Validate for Pair {
    fn validate(&self) -> Result<(), Vec<FieldViolation>> {
        Ok(())
    }
}

type PairPath = Path<Pair>;

/// Reads `Path<Pair>` and forwards its notes.
struct Forwarding(#[allow(dead_code)] Pair);

impl FromCall<Http> for Forwarding {
    fn notes(notes: &mut ParamNotes) {
        <Path<Pair> as FromCall<Http>>::notes(notes);
    }

    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        <Path<Pair> as FromCall<Http>>::from_call(cx).await.map(|Path(pair)| Forwarding(pair))
    }
}

/// Reads `Path<Pair>` and leaves `notes` as `FromCall` provides it.
struct Silent(#[allow(dead_code)] Pair);

impl FromCall<Http> for Silent {
    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        <Path<Pair> as FromCall<Http>>::from_call(cx).await.map(|Path(pair)| Silent(pair))
    }
}

#[controller]
struct Aliased;

#[handlers]
impl Aliased {
    #[ulo_http::get("/aliased/{id}")]
    fn get(&self, _pair: PairPath) -> &'static str {
        "never"
    }
}

#[controller]
struct Optional;

#[handlers]
impl Optional {
    #[ulo_http::get("/optional/{id}")]
    fn get(&self, _pair: Option<Path<Pair>>) -> &'static str {
        "never"
    }
}

#[controller]
struct Validated;

#[handlers]
impl Validated {
    #[ulo_http::get("/validated/{id}")]
    fn get(&self, _pair: Valid<Path<Pair>>) -> &'static str {
        "never"
    }
}

#[controller]
struct Forwarded;

#[handlers]
impl Forwarded {
    #[ulo_http::get("/forwarded/{id}")]
    fn get(&self, _pair: Forwarding) -> &'static str {
        "never"
    }
}

#[controller]
struct Unchecked;

#[handlers]
impl Unchecked {
    #[ulo_http::get("/unchecked/{id}")]
    fn get(&self, _pair: Silent) -> &'static str {
        "never"
    }
}

/// Generic over its handler's parameter type, registered with `Path<Pair>`.
#[controller]
struct Generic<P: Send + 'static> {
    #[construct(default)]
    _of: std::marker::PhantomData<fn() -> P>,
}

#[handlers]
impl<P: FromCall<Http>> Generic<P> {
    #[ulo_http::get("/generic/{id}")]
    fn get(&self, _pair: P) -> &'static str {
        "never"
    }
}

fn path_spellings(m: &mut ModuleDef<'_>) {
    m.controller::<Aliased>();
    m.controller::<Optional>();
    m.controller::<Validated>();
    m.controller::<Forwarded>();
    m.controller::<Generic<Path<Pair>>>();
}

#[tokio::test]
async fn every_spelling_of_a_path_that_does_not_fit_its_route_is_refused() {
    let error = refused(path_spellings).await;
    let names = refusal_names(&error);
    for (spelling, controller) in [
        ("an alias", TypeName::of::<Aliased>()),
        ("`Option<Path<T>>`", TypeName::of::<Optional>()),
        ("`Valid<Path<T>>`", TypeName::of::<Validated>()),
        ("an extractor forwarding `Path<T>`'s notes", TypeName::of::<Forwarded>()),
        ("a controller's type parameter", TypeName::of::<Generic<Path<Pair>>>()),
    ] {
        assert!(names.contains(&controller), "{spelling} is checked against its route: {error}");
    }
}

#[tokio::test]
async fn an_extractor_wrapping_path_that_notes_nothing_is_not_checked() {
    let running = start(|m| {
        m.controller::<Unchecked>();
    })
    .await;
    running.stop().await;
}

/// A host whose request store the app cannot read, so `prepare` refuses every `Host<T>` read.
struct Closed;

const CLOSED: &str = "the test host keeps its request store to itself";

impl Embed for Closed {
    const NAME: &'static str = "closed";

    type HostRequest<'r> = http::request::Parts;

    fn limits() -> EmbedLimits {
        EmbedLimits::NONE.without_host_extensions(CLOSED)
    }
}

#[derive(Clone)]
struct Tenant;

type TenantHost = Host<Tenant>;

/// Reads `Host<Tenant>` and forwards its notes.
struct HostForwarding;

impl FromCall<Http> for HostForwarding {
    fn notes(notes: &mut ParamNotes) {
        <Host<Tenant> as FromCall<Http>>::notes(notes);
    }

    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        <Host<Tenant> as FromCall<Http>>::from_call(cx).await.map(|_| HostForwarding)
    }
}

#[controller]
struct Tenants;

#[handlers]
impl Tenants {
    #[ulo_http::get("/aliased")]
    fn aliased(&self, _tenant: TenantHost) -> &'static str {
        "never"
    }

    #[ulo_http::get("/optional")]
    fn optional(&self, _tenant: Option<Host<Tenant>>) -> &'static str {
        "never"
    }

    #[ulo_http::get("/forwarded")]
    fn forwarded(&self, _tenant: HostForwarding) -> &'static str {
        "never"
    }
}

#[tokio::test]
async fn every_spelling_of_a_host_read_is_refused_by_a_host_without_extensions() {
    let app = App::builder(o1_support::Root(|m| {
        m.controller::<Tenants>();
    }))
    .runtime(Tokio::current())
    .wire()
    .expect("the app wires")
    .connect()
    .await
    .expect("the app connects");
    let Err(error) = app.bind(Embedded::<Closed>::new()).listen().await else { panic!("listen() accepted Host reads the host cannot supply") };
    assert!(matches!(error, StartupError::Configure(_)), "{error}");
    let text = error.to_string();
    for (spelling, route) in [("an alias", "/aliased"), ("`Option<Host<T>>`", "/optional"), ("an extractor forwarding `Host<T>`'s notes", "/forwarded")] {
        assert!(text.contains(&format!("on `GET {route}` reads `Host<")), "{spelling} is refused: {text}");
    }
}
