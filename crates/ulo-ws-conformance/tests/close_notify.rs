//! `close_ends_the_stream_with_an_end_of_file` names the obligation when a stream ends the way
//! rustls reads a TLS stream whose peer sent no `close_notify`: the host's stream here answers the
//! end of the connection with `UnexpectedEof`, which is what that read reports.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};
use ulo::app::Connected;
use ulo::{App, BoundAddr};
use ulo_runtime_tokio::Tokio;
use ulo_ws::Port;
use ulo_ws_conformance::Host;
use ulo_ws_conformance::cases::protocol::close_ends_the_stream_cleanly;
use ulo_ws_hyper::ReadCount;

/// A client stream whose end reads as a truncation.
struct Truncating(Compat<TcpStream>);

impl AsyncRead for Truncating {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.0).poll_read(cx, buf) {
            Poll::Ready(Ok(0)) if !buf.is_empty() => Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into())),
            other => other,
        }
    }
}

impl AsyncWrite for Truncating {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_close(cx)
    }
}

struct Standalone {
    read_count: ReadCount,
}

impl Host for Standalone {
    type Runtime = Tokio;
    type Stream = Truncating;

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

    async fn connect(addresses: &[BoundAddr]) -> io::Result<Truncating> {
        TcpStream::connect(addresses[0].addr).await.map(|stream| Truncating(stream.compat()))
    }
}

#[test]
#[should_panic(expected = "without `close_notify`")]
fn a_stream_that_ends_as_a_truncation_fails_the_scenario_naming_close_notify() {
    Standalone::block_on(close_ends_the_stream_cleanly::<Standalone>());
}
