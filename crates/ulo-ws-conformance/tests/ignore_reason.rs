//! A scenario declared not applicable is reported ignored with its reason: libtest prints an
//! `ignore` reason only when the attribute carries a string literal, so the stamper must not
//! build it with a macro. The test runs this binary again on the one declared scenario and reads
//! the line libtest writes for it.

use std::future::Future;
use std::io;
use std::process::Command;

use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncReadCompatExt;
use ulo::app::Connected;
use ulo::{App, BoundAddr};
use ulo_http::Upgraded;
use ulo_runtime_tokio::Tokio;
use ulo_ws::Port;
use ulo_ws_conformance::{Host, ws_conformance_suite};
use ulo_ws_hyper::ReadCount;

const REASON: &str = "the server drops `Sec-WebSocket-Protocol` from the 101";

struct Standalone {
    read_count: ReadCount,
}

impl Host for Standalone {
    type Runtime = Tokio;
    type Stream = Upgraded;

    const PORT: Port = Port::Own;
    const CLOSES_IDLE_AT_DRAIN: bool = true;

    fn runtime() -> Tokio {
        Tokio::current()
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|error| ulo_ws_conformance::startup_failed!("a tokio runtime for the scenario: {error}"))
            .block_on(fut)
    }

    fn bind(app: App<Connected>) -> (App<Connected>, Self) {
        let server = ulo_ws_hyper::Server::new("127.0.0.1:0");
        let read_count = server.read_count();
        (app.bind(server), Standalone { read_count })
    }

    fn connections_read(&self) -> Option<usize> {
        Some(self.read_count.get())
    }

    async fn connect(addresses: &[BoundAddr]) -> io::Result<Upgraded> {
        TcpStream::connect(addresses[0].addr).await.map(|stream| Upgraded::from_futures(stream.compat()))
    }
}

ws_conformance_suite!(Standalone; not_applicable {
    subprotocol_choice: "the server drops `Sec-WebSocket-Protocol` from the 101",
});

#[test]
fn a_declared_scenario_is_reported_ignored_with_its_reason() {
    let output = Command::new(std::env::current_exe().expect("the test binary's path"))
        .args(["--exact", "subprotocol_choice", "--test-threads=1"])
        .output()
        .expect("the test binary runs again");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = format!("test subprotocol_choice ... ignored, {REASON}");
    assert!(stdout.lines().any(|found| found == line), "libtest's report lacks `{line}`:\n{stdout}");
}
