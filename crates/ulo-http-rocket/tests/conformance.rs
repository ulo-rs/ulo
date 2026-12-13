//! The embedding conformance suite against a rocket host, the catch-all routes mounted at `PREFIX`
//! and at `/`. rocket's request store, the local cache, does not reach the app
//! (declared without `host_extensions`), so a request fairing puts `HostValue` there and an
//! `Embedded::forward` copy carries it across; `RoutingFairing` writes the `Routing` header.

use rocket::fairing::{AdHoc, Fairing, Info, Kind};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use ulo::app::Connected;
use ulo::{App, BoxError, Shutdown, Signal};
use ulo_http::embed::{Embed, EmbedLimits};
use ulo_http::Routing;
use ulo_http_conformance::{HOST_VALUE_HEADER, Host, HostValue, Mode, PREFIX, ROUTING_HEADER, report, routing_label, startup_failed};
use ulo_http_rocket::{Embedded, Rocket, routes};

/// Writes `ROUTING_HEADER` from the `Option<Routing>` the adapter caches per request, in place of
/// the middleware other hosts write: rocket's `Response` carries no extensions. A response the app
/// did not give finds `None` and gets no header.
struct RoutingFairing;

#[rocket::async_trait]
impl Fairing for RoutingFairing {
    fn info(&self) -> Info {
        Info { name: "ulo routing", kind: Kind::Response }
    }

    async fn on_response<'r>(&self, req: &'r rocket::Request<'_>, res: &mut rocket::Response<'r>) {
        if let Some(routing) = req.local_cache(|| None::<Routing>) {
            res.set_raw_header(ROUTING_HEADER, routing_label(routing));
        }
    }
}

struct RocketHost {
    base_url: String,
    stop: oneshot::Sender<()>,
    serving: JoinHandle<Result<Shutdown, BoxError>>,
}

impl Host for RocketHost {
    type Harness = ulo_http_conformance::OnTokio;

    async fn start(app: App<Connected>, mode: Mode) -> Self {
        let server = match mode {
            Mode::Nested => Embedded::new().nested_at(PREFIX),
            Mode::Fallback => Embedded::new(),
        }
        .forward(|req: &rocket::Request<'_>| req.local_cache(|| None::<HostValue>).clone());
        let embedded = server.handle();
        let app = app.bind(server).listen().await
            .unwrap_or_else(|error| startup_failed!("the app did not listen inside rocket: {}", report(&error)));
        let figment = rocket::Config::figment()
            .merge(("address", "127.0.0.1"))
            .merge(("port", 0))
            .merge(("log_level", "off"));
        // rocket binds inside `launch`, so the port it took is read once it has lifted off.
        let (bound, port) = oneshot::channel::<u16>();
        let bound = std::sync::Mutex::new(Some(bound));
        let host = rocket::custom(figment)
            .attach(AdHoc::on_request("host value", |req, _| {
                Box::pin(async move {
                    let value = req.headers().get_one(HOST_VALUE_HEADER).map(|value| HostValue(value.to_owned()));
                    req.local_cache(|| value);
                })
            }))
            .attach(RoutingFairing)
            .attach(AdHoc::on_liftoff("bound port", move |rocket| {
                let port = rocket.config().port;
                Box::pin(async move {
                    if let Some(bound) = bound.lock().ok().and_then(|mut bound| bound.take()) {
                        let _ = bound.send(port);
                    }
                })
            }))
            .mount(if mode == Mode::Nested { PREFIX } else { "/" }, routes(&embedded));
        let (stop, stopped) = oneshot::channel::<()>();
        let serving = tokio::spawn(async move {
            let signal = async move {
                let _ = stopped.await;
                Signal::new("suite")
            };
            ulo_http_rocket::run(app, &embedded, host, signal).await
        });
        // A launch that fails never lifts off and drops the sender; `run` answers why.
        let Ok(port) = port.await else {
            match serving.await {
                Ok(Err(error)) => startup_failed!("rocket did not lift off: {}", report(&*error)),
                Ok(Ok(shutdown)) => startup_failed!("rocket did not lift off; the app shut down on: {}", shutdown.signal),
                Err(error) => startup_failed!("rocket did not lift off, and its task failed: {}", report(&error)),
            }
        };
        RocketHost { base_url: format!("http://127.0.0.1:{port}"), stop, serving }
    }

    fn base_url(&self) -> String {
        self.base_url.clone()
    }

    fn limits() -> EmbedLimits {
        <Rocket as Embed>::limits()
    }

    /// rocket 0.5 binds and accepts inside `launch`, and neither takes a listener nor reports a
    /// connection.
    fn connections_read(&self) -> Option<usize> {
        None
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.serving.await;
    }
}

ulo_http_conformance::http_conformance_suite!(RocketHost; not_applicable {
    missing_host_refused: "the host owns its wire policy, a request without `Host` among it",
    drain_http1: "rocket 0.5 binds and accepts inside `launch`, takes no listener and reports no connection, so the suite cannot show a request in progress when the drain begins",
    unknown_method_not_implemented: "rocket 0.5 parses nine methods and answers any other with its own 400 before the app is called",
    duplicate_host_closes_an_http10_keep_alive: "rocket 0.5 builds hyper's response with no version, so hyper adds `keep-alive` to the app's `Connection: close` on the answer to an HTTP/1.0 `keep-alive` request, `connection: close, keep-alive`, then closes the connection",
    obs_text_header_value_unchanged: "rocket 0.5 carries a header value as a `str`, so a response holding a value that is no UTF-8 is answered 500 in its place, logged at `error` (`convert::response`)",
});
