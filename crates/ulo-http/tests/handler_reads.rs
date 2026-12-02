//! What a handler's parameters read from the container, as the wiring pass learns it. An
//! attribute-written handler declares each parameter's reads labelled with the parameter's name,
//! or its position for a destructuring pattern; a hand-written one declares them through
//! `HandlerSpec::dependencies`, where `Dependencies::handler_param` labels a `FromCall` type's
//! reads as the attribute does, so `wire()` refuses a read the module cannot see in both. A
//! hand-written call that declares nothing still wires, and its read fails at the call.

mod o1_support;

use std::future::Future;

use http::StatusCode;
use o1_support::{Call, Root, start};
use ulo::scope::Auto;
use ulo::{
    App, BoxError, Construct, ConstructError, Controller, Dep, Dependencies, HandlerSpec, Handlers, ModuleDef, Mount,
    Resolver, StartupError, WiringError, controller, handlers,
};
use ulo_http::{ExtractError, FromCall, Http, HttpCx, HttpHandler, IntoReply, Method, Response};

/// The session store, bound by no module in this file.
struct Sessions(String);

/// An extractor that reads the container: the caller's name from the session store.
struct CurrentUser(String);

impl FromCall<Http> for CurrentUser {
    fn dependencies(d: &mut Dependencies) {
        d.add::<Dep<Sessions>>();
    }

    fn from_call(cx: &HttpCx) -> impl Future<Output = Result<Self, ExtractError>> + Send {
        let exec = cx.exec().clone();
        async move {
            let sessions = exec.get::<Sessions>().await.map_err(|source| ExtractError::dependency("user", source))?;
            Ok(CurrentUser(sessions.0.clone()))
        }
    }
}

#[controller]
struct Attributed;

#[handlers]
impl Attributed {
    #[ulo_http::get("/a/me")]
    fn me(&self, user: CurrentUser) -> String {
        user.0
    }

    #[ulo_http::get("/a/pattern")]
    fn by_pattern(&self, CurrentUser(name): CurrentUser) -> String {
        name
    }
}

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

impl Controller for Hand {}

async fn me(cx: HttpCx) -> Result<Response, BoxError> {
    let user = <CurrentUser as FromCall<Http>>::from_call(&cx).await?;
    Ok(user.0.into_reply(&cx)?)
}

impl Handlers for Hand {
    fn mount(m: &mut Mount<'_>) {
        let mut reads = Dependencies::default();
        reads.handler_param("user", <CurrentUser as FromCall<Http>>::dependencies);
        let handler = HttpHandler::new(Method::GET, me);
        m.handler(HandlerSpec::<Http, _>::new("me", handler).route("/h/me").dependencies(reads));
    }
}

/// The consumer of every `Missing` entry `wire()` reports for `register`, in report order.
fn missing_reads(register: fn(&mut ModuleDef<'_>)) -> Vec<String> {
    let Err(StartupError::Wiring(errors)) = App::builder(Root(register)).wire() else { panic!("wiring should fail") };
    errors
        .iter()
        .map(|error| match error {
            WiringError::Missing { key, consumer, .. } => {
                assert_eq!(key.to_string(), "Sessions", "{errors}");
                consumer.clone()
            }
            other => panic!("expected only missing dependencies, got {other:?}"),
        })
        .collect()
}

#[test]
fn an_attribute_labels_a_read_by_the_parameter_s_name_or_its_position() {
    let consumers = missing_reads(|m| {
        m.controller::<Attributed>();
    });
    assert_eq!(consumers, ["Attributed::me (param `user`)", "Attributed::by_pattern (param #1)"]);
}

#[test]
fn a_hand_written_declaration_labels_a_read_as_the_attribute_does() {
    let consumers = missing_reads(|m| {
        m.controller::<Hand>();
    });
    assert_eq!(consumers, ["Hand::me (param `user`)"]);
}

/// `Hand` with no `HandlerSpec::dependencies`: its call reads `Sessions` undeclared.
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
        m.handler(HandlerSpec::<Http, _>::new("me", HttpHandler::new(Method::GET, me)).route("/u/me"));
    }
}

#[tokio::test]
async fn an_undeclared_read_wires_and_fails_at_the_first_call() {
    let running = start(|m| {
        m.controller::<Undeclared>();
    })
    .await;
    let reply = running.send(Call::get("/u/me")).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", reply.text());
    running.stop().await;
}
