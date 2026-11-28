//! The WebSocket conformance suite against this server: each scenario on a multi-thread tokio
//! runtime of its own, a client reaching the server over TCP.

use std::future::Future;
use std::io;
use std::net::SocketAddr;

use community_ws::{Lite, ReadCount};
use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncReadCompatExt;
use ulo::app::Connected;
use ulo::{App, BoundAddr};
use ulo_http::Upgraded;
use ulo_runtime_tokio::Tokio;
use ulo_ws::Port;
use ulo_ws_conformance::{Host, ws_conformance_suite};

struct LiteHost {
    read_count: ReadCount,
}

impl Host for LiteHost {
    type Runtime = Tokio;
    type Stream = Upgraded;

    const PORT: Port = Port::Own;
    // The server closes a connection idle between requests when its drain begins.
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
        let server = Lite::new(SocketAddr::from(([127, 0, 0, 1], 0)));
        let read_count = server.read_count();
        (app.bind(server), LiteHost { read_count })
    }

    fn connections_read(&self) -> Option<usize> {
        Some(self.read_count.get())
    }

    async fn connect(addresses: &[BoundAddr]) -> io::Result<Upgraded> {
        TcpStream::connect(addresses[0].addr).await.map(|stream| Upgraded::from_futures(stream.compat()))
    }
}

ws_conformance_suite!(LiteHost);
