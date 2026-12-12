//! A host declared `without_strips_prefix` that mounts the app as a tower service hands it every
//! path whole; the tower `Service::call` removes the `.nested_at` prefix before routing, as
//! `Service::respond` does, and answers a path outside the prefix with the app's 404.

use http_body_util::BodyExt;
use ulo::{App, Module, ModuleDef, ModuleIdentity, controller, handlers};
use ulo_http::embed::{Embed, EmbedLimits, Embedded, Service};
use ulo_http::{HttpCx, Response};
use ulo_runtime_tokio::Tokio;

/// A tower host that hands the app every request with its full path.
struct FullPath;

impl Embed for FullPath {
    const NAME: &'static str = "full-path-tower";

    type HostRequest<'r> = http::request::Parts;

    fn limits() -> EmbedLimits {
        EmbedLimits::NONE.without_strips_prefix("the test host hands over every path whole")
    }
}

#[controller]
struct Api;

#[handlers]
impl Api {
    #[ulo_http::get("/api/{name}")]
    fn named(&self, cx: HttpCx) -> String {
        cx.uri().to_string()
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Api>();
    }
}

async fn call(service: &mut Service<FullPath>, path: &str) -> (u16, String) {
    let req = http::Request::get(path).body(http_body_util::Empty::<bytes::Bytes>::new()).expect("a request");
    let response: Response = tower::Service::call(service, req).await.expect("the service never fails");
    let status = response.status().as_u16();
    let body = response.into_body().collect().await.expect("the body reads").to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn the_tower_service_removes_the_mount_prefix_before_routing() {
    let server = Embedded::<FullPath>::new().nested_at("/app");
    let handle = server.handle();
    let _bound = App::builder(Root)
        .runtime(Tokio::current())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects")
        .bind(server)
        .listen()
        .await
        .expect("the app listens");
    let mut service = handle.service();

    assert_eq!(call(&mut service, "/app/api/x?q=1").await, (200, "/api/x?q=1".to_owned()));
    assert_eq!(call(&mut service, "/api/x").await.0, 404, "a path outside the prefix");
}
