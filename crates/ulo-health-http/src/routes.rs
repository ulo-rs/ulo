//! [`HealthHttp`], the module mounting the three probe routes.

use std::sync::Arc;

use http::header::{CONTENT_TYPE, HeaderValue};
use ulo::scope::Auto;
use ulo::{
    BoxError, Construct, ConstructError, Controller, Dep, Dependencies, HandlerSpec, Module, ModuleDef, ModuleIdentity,
    Resolver,
};
use ulo_health::{Readiness, Report};
use ulo_http::{Http, HttpBody, HttpCx, HttpHandler, Method, Response, StatusCode};

use crate::body::{MEDIA_TYPE, render};

/// `/health/live`, `/health/ready` and `/health/started`, imported as a module beside
/// `ulo_health::HealthModule`, whose `Readiness` they read.
///
/// Each route answers `GET` (and `HEAD`, which the router answers from it) with 200 when its probe
/// passes and 503 when it does not, the body `application/health+json`. The routes read
/// `Dep<Readiness>`, which the health module exports globally. The module mounts the three as
/// handlers of one controller, each at its configured path, so a path set here is the path served,
/// under an embedding's mount prefix where there is one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HealthHttp {
    pub(crate) live: String,
    pub(crate) ready: String,
    pub(crate) started: String,
    pub(crate) detail: bool,
}

impl HealthHttp {
    /// The three routes at `/health/live`, `/health/ready` and `/health/started`, without the
    /// `checks` object.
    pub fn new() -> Self {
        HealthHttp {
            live: String::from("/health/live"),
            ready: String::from("/health/ready"),
            started: String::from("/health/started"),
            detail: false,
        }
    }

    /// Serves liveness at `path`, read with one leading `/` and no trailing one: `livez/` serves
    /// `/livez`, and an empty path serves `/`.
    pub fn live_path(mut self, path: impl Into<String>) -> Self {
        self.live = path.into();
        self
    }

    /// Serves readiness at `path`, read as [`live_path`](Self::live_path) reads its own.
    pub fn ready_path(mut self, path: impl Into<String>) -> Self {
        self.ready = path.into();
        self
    }

    /// Serves startup at `path`, read as [`live_path`](Self::live_path) reads its own.
    pub fn started_path(mut self, path: impl Into<String>) -> Self {
        self.started = path.into();
        self
    }

    /// Adds the draft's `checks` object, each check with its redacted reason. Off by default, since
    /// it tells an outsider about internals.
    pub fn detail(mut self, on: bool) -> Self {
        self.detail = on;
        self
    }
}

impl Default for HealthHttp {
    fn default() -> Self {
        HealthHttp::new()
    }
}

impl Module for HealthHttp {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_value(self)
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.value(Detail(self.detail));
        let routes = [
            (Which::Live, normalize(&self.live)),
            (Which::Ready, normalize(&self.ready)),
            (Which::Started, normalize(&self.started)),
        ];
        m.controller_with::<Probes>(move |mount| {
            for (which, path) in &routes {
                let which = *which;
                let handler = HttpHandler::new(Method::GET, move |cx| answer(cx, which));
                mount.handler(HandlerSpec::<Http, _>::new(which.name(), handler).route(path.clone()));
            }
        });
    }
}

/// Whether the routes write the `checks` object; bound by `HealthHttp` and read by its routes alone.
struct Detail(bool);

/// The probe a route answers.
#[derive(Clone, Copy)]
enum Which {
    Live,
    Ready,
    Started,
}

impl Which {
    /// The handler's name, as `HandlerInfo::name` reports it.
    fn name(self) -> &'static str {
        match self {
            Which::Live => "live",
            Which::Ready => "ready",
            Which::Started => "started",
        }
    }
}

/// The controller of the three probe routes, each mounted at the path the module value sets.
struct Probes {
    readiness: Dep<Readiness>,
    detail: Dep<Detail>,
}

impl Construct for Probes {
    type Scope = Auto;

    fn dependencies(d: &mut Dependencies) {
        d.mark::<Self>();
        d.field::<Dep<Readiness>>("readiness").field::<Dep<Detail>>("detail");
    }

    async fn construct(r: &Resolver<'_>) -> Result<Self, ConstructError> {
        Ok(Probes { readiness: r.dep::<Readiness>().await?, detail: r.dep::<Detail>().await? })
    }
}

impl Controller for Probes {}

async fn answer(cx: HttpCx, which: Which) -> Result<Response, BoxError> {
    let route = cx.exec().get::<Probes>().await?;
    let report = probe(&route.readiness, which).await;
    let body = render(&report, route.detail.0, cx.app());
    let mut reply = Response::new(HttpBody::from(body));
    *reply.status_mut() = if report.is_up() { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    reply.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(MEDIA_TYPE));
    Ok(reply)
}

async fn probe(readiness: &Readiness, which: Which) -> Arc<Report> {
    match which {
        Which::Live => readiness.liveness().await,
        Which::Ready => readiness.readiness().await,
        Which::Started => readiness.startup().await,
    }
}

/// A path with one leading `/` and no trailing one: `alive/` serves `/alive`.
fn normalize(path: &str) -> String {
    format!("/{}", path.trim_matches('/'))
}
