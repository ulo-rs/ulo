//! `drain_goaway` and `reset_before_head`, two scenarios that need HTTP/2 without TLS, fail against
//! a host serving HTTP/1.1 alone before their first request, with a message naming the scenario to
//! declare not applicable. The host is the hyper backend with h2c off, which closes a connection
//! opening with the HTTP/2 preface.

use std::any::Any;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_channel::oneshot;
use ulo::app::Connected;
use ulo::{App, Signal, TaskHandle};
use ulo_http::embed::EmbedLimits;
use ulo_http_conformance::cases::{disconnect, drain};
use ulo_http_conformance::{Harness, Host, Mode, OnTokio};

struct Http1Only {
    base_url: String,
    stop: oneshot::Sender<()>,
    serving: TaskHandle,
}

impl Host for Http1Only {
    type Harness = OnTokio;

    async fn start(app: App<Connected>, _mode: Mode) -> Self {
        let runtime = Arc::clone(app.handle().runtime().expect("the suite's app is given a runtime"));
        let server = ulo_http_hyper::ServerOn::<<OnTokio as Harness>::Listener>::new("127.0.0.1:0");
        let app = app.bind(server).listen().await.expect("the host listens");
        let addr = app.addresses().first().map(|bound| bound.addr).expect("the host is bound");
        let (stop, stopped) = oneshot::channel::<()>();
        let serving = runtime.spawn(Box::pin(async move {
            let _ = app
                .serve(async move {
                    let _ = stopped.await;
                    Signal::new("suite")
                })
                .await;
        }));
        Http1Only { base_url: format!("http://{addr}"), stop, serving }
    }

    fn base_url(&self) -> String {
        self.base_url.clone()
    }

    fn limits() -> EmbedLimits {
        EmbedLimits::NONE
    }

    fn connections_read(&self) -> Option<usize> {
        None
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.serving.await;
    }
}

/// The message `scenario` panics with on its own runtime.
fn failure_of(scenario: impl Future<Output = ()>) -> String {
    let panic = std::panic::catch_unwind(AssertUnwindSafe(|| OnTokio::block_on(scenario))).expect_err("the scenario fails on this host");
    message(panic.as_ref())
}

fn message(panic: &(dyn Any + Send)) -> String {
    match panic.downcast_ref::<String>() {
        Some(message) => message.clone(),
        None => panic.downcast_ref::<&str>().map_or_else(String::new, |message| (*message).to_owned()),
    }
}

#[test]
fn drain_goaway_names_itself_on_a_host_serving_no_http2() {
    let message = failure_of(drain::goaway::<Http1Only>(Mode::Fallback));
    assert!(message.contains("serve HTTP/2 without TLS: declare `drain_goaway` not applicable"), "{message}");
}

#[test]
fn reset_before_head_names_itself_on_a_host_serving_no_http2() {
    let message = failure_of(disconnect::reset_before_head::<Http1Only>(Mode::Fallback));
    assert!(message.contains("serve HTTP/2 without TLS: declare `reset_before_head` not applicable"), "{message}");
}
