//! Handlers mounted by `ModuleDef::controller_with`, served over HTTP: two modules registering one
//! controller type each serve the routes their own closure mounts, a refusal naming a handler names
//! the module that registers it, once for each registration, and a `#[controller]` type with no
//! `#[handlers]` impl is registered this way.

mod o1_support;

use std::time::Duration;

use http::StatusCode;
use o1_support::{Call, refusal_names, refusals, refused, start};
use ulo::{BoxError, HandlerSpec, Metadata, Module, ModuleDef, ModuleIdentity, TypeName, controller};
use ulo_http::{Http, HttpCx, HttpHandler, IntoReply, Method, Response, Timeout};

#[controller]
struct Page;

/// Answers the route it was reached by and the module of its handler.
async fn show(cx: HttpCx) -> Result<Response, BoxError> {
    let _page = cx.exec().get::<Page>().await?;
    let module = cx.exec().handler().map(|info| info.module_name().to_string()).unwrap_or_default();
    Ok(format!("{}|{module}", cx.route().unwrap_or("-")).into_reply(&cx)?)
}

fn mount_show(m: &mut ModuleDef<'_>, route: &'static str) {
    m.controller_with::<Page>(move |mount| {
        mount.handler(HandlerSpec::<Http, _>::new("show", HttpHandler::new(Method::GET, show)).route(route));
    });
}

struct Billing;

impl Module for Billing {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        mount_show(m, "/billing");
    }
}

struct Reports;

impl Module for Reports {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        mount_show(m, "/reports");
    }
}

#[tokio::test]
async fn two_modules_registering_one_controller_each_serve_their_own_closure_s_routes() {
    let running = start(|m| {
        m.import(Billing);
        m.import(Reports);
    })
    .await;
    for (path, module) in [("/billing", "Billing"), ("/reports", "Reports")] {
        let reply = running.send(Call::get(path)).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}");
        assert_eq!(reply.text(), format!("{path}|{module}"));
    }
    let listed: Vec<(String, Option<String>, String)> = running
        .app()
        .handlers()
        .iter()
        .map(|info| (info.controller().to_string(), info.route().map(str::to_owned), info.module_name().to_string()))
        .collect();
    assert_eq!(
        listed,
        [
            ("Page".to_owned(), Some("/billing".to_owned()), "Billing".to_owned()),
            ("Page".to_owned(), Some("/reports".to_owned()), "Reports".to_owned()),
        ]
    );
    running.stop().await;
}

struct BillingAtRoot;

impl Module for BillingAtRoot {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        mount_show(m, "/shared");
    }
}

struct ReportsAtRoot;

impl Module for ReportsAtRoot {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        mount_show(m, "/shared");
    }
}

/// `show` at `route` under a zero `Timeout`, declared on the handler.
fn mount_untimed(m: &mut ModuleDef<'_>, route: &'static str) {
    m.controller_with::<Page>(move |mount| {
        let mut meta = Metadata::new();
        meta.method(Timeout::after(Duration::ZERO));
        mount.handler(HandlerSpec::<Http, _>::new("show", HttpHandler::new(Method::GET, show)).route(route).meta(meta));
    });
}

struct BillingUntimed;

impl Module for BillingUntimed {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        mount_untimed(m, "/billing");
    }
}

struct ReportsUntimed;

impl Module for ReportsUntimed {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        mount_untimed(m, "/reports");
    }
}

#[tokio::test]
async fn a_zero_timeout_declared_by_two_registrations_is_refused_once_for_each_module() {
    let error = refused(|m| {
        m.import(BillingUntimed);
        m.import(ReportsUntimed);
    })
    .await;
    let text = error.to_string();
    for (module, route) in [("BillingUntimed", "/billing"), ("ReportsUntimed", "/reports")] {
        let expected = format!("on the handler `Page::show` in {module} would cancel every request on `GET {route}`;");
        assert!(text.contains(&expected), "{expected}\n{error}");
    }
}

#[tokio::test]
async fn two_registrations_answering_one_route_are_refused_naming_each_module() {
    let error = refused(|m| {
        m.import(BillingAtRoot);
        m.import(ReportsAtRoot);
    })
    .await;
    assert_eq!(refusals(&error), 1, "{error}");
    assert_eq!(refusal_names(&error), [TypeName::of::<Page>(), TypeName::of::<Page>()]);
    assert!(
        error.to_string().contains("`Page::show` in BillingAtRoot and `Page::show` in ReportsAtRoot both answer `GET /shared`"),
        "{error}"
    );
}
