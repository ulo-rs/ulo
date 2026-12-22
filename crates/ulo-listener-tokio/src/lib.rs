//! The tokio listener for `ulo`'s hyper servers: `ulo-server-hyper`'s [`Listener`] over tokio's
//! sockets, with `tokio-rustls` for TLS and hyper-util's `TokioIo` for hyper's I/O traits. The
//! listener the HTTP backend, the standalone WebSocket server and the gRPC server use on tokio, and
//! their default: `ulo_http_hyper::Server` is the hyper backend on [`TokioListener`]. An application
//! names it only to spell a server out, `ServerOn::<TokioListener>`.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.3"
//! ulo-http-hyper = "=0.1.0-alpha.3"
//! ulo-listener-tokio = "=0.1.0-alpha.3"
//! ```
//!
//! No cargo features.
//!
//! ```
//! # async fn f(app: ulo::App<ulo::Connected>) -> Result<(), Box<dyn std::error::Error>> {
//! // The same server as `ulo_http_hyper::Server::new("0.0.0.0:8080")`, spelled out.
//! let server = ulo_http_hyper::ServerOn::<ulo_listener_tokio::TokioListener>::new("0.0.0.0:8080");
//! let app = app.bind(server).listen().await?;
//! # let _ = app; Ok(())
//! # }
//! ```
//!
//! It adopts the sockets `ulo-net` bound or inherited, so endpoints, port 0 and socket activation
//! behave as on every other listener. Adopting needs a tokio runtime current on the thread that
//! awaits the app's `listen`, built with `enable_io`: an app on `ulo_runtime_tokio::Tokio` whose
//! `listen` is awaited inside that runtime has one. Without one, `listen` fails with an error
//! naming the endpoint.
//!
//! # Supported
//!
//! - Plain TCP and TLS through `tokio-rustls`, on the rustls configuration `ulo_net::Tls` loads.
//! - The sockets `ulo-net` binds or inherits, port 0 and socket activation included.
//! - The TLS session's ALPN protocol, SNI name and verified client certificates, reported to the
//!   server through `ulo_server_hyper::tls_info`.
//!
//! # Not supported
//!
//! - A `listen` awaited on a thread with no tokio runtime current, which is where an app on another
//!   runtime binds: the bind fails, since tokio's sockets register with the current runtime's
//!   reactor. A smol app uses `ulo-listener-smol`.
//! - A tokio runtime built without `enable_io`: the app's `listen` fails naming the endpoint.
//! - Unix domain sockets.

#![warn(missing_docs)]

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use ulo_server_hyper::{Incoming, Listener, tls_info};
use ulo_net::{BoundListener, Hold};
use ulo_net::rustls::ServerConfig;

/// One socket adopted into tokio's reactor, with its TLS acceptor when the server has TLS.
///
/// [`Listener::adopt`] fails with an `io::Error` naming the endpoint when no tokio runtime is
/// current on the calling thread, and when the current one was built without `enable_io`; the
/// socket is closed in both cases, an inherited one returned to the activation table. tokio
/// refuses the second case by panicking, and the listener catches the panic: the panic hook still
/// runs, the default one writing tokio's message to stderr, and a build with `panic = "abort"`
/// aborts there. The TLS handshake runs on the connection's task, not in [`Listener::accept`].
pub struct TokioListener {
    tcp: TcpListener,
    tls: Option<TlsAcceptor>,
    /// Dropped after `tcp`, returning an inherited socket to the activation table.
    _hold: Hold,
}

impl Listener for TokioListener {
    type Io = TokioIo<TokioStream>;

    fn adopt(listener: BoundListener, tls: Option<Arc<ServerConfig>>) -> io::Result<Self> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(io::Error::other(format!(
                "the tokio listener cannot adopt {}: no tokio runtime is running; give the app `ulo_runtime_tokio::Tokio` as its \
                 runtime, or bind the server on the listener of the runtime the app runs on",
                listener.endpoint()
            )));
        }
        let endpoint = listener.endpoint().clone();
        let (std, hold) = listener.into_std();
        // tokio has no fallible way to ask whether the current runtime has an I/O driver: on one
        // built without `enable_io`, registering the socket panics. The runtime is checked present
        // above, so the I/O driver is the panic left to catch.
        let tcp = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| TcpListener::from_std(std))) {
            Ok(adopted) => adopted?,
            Err(_) => {
                return Err(io::Error::other(format!(
                    "the tokio listener cannot adopt {endpoint}: the current tokio runtime has no I/O driver; build it with \
                     `enable_io` or `enable_all`"
                )));
            }
        };
        Ok(TokioListener { tcp, tls: tls.map(TlsAcceptor::from), _hold: hold })
    }

    async fn accept(&self) -> io::Result<Incoming<Self::Io>> {
        let (stream, peer) = self.tcp.accept().await?;
        let local = stream.local_addr().ok();
        let Some(acceptor) = self.tls.clone() else {
            return Ok(Incoming::plain(TokioIo::new(TokioStream(Inner::Plain(stream))), peer, local));
        };
        Ok(Incoming::handshaking(peer, local, async move {
            let stream = acceptor.accept(stream).await?;
            let info = tls_info(stream.get_ref().1);
            Ok((TokioIo::new(TokioStream(Inner::Tls(Box::new(stream)))), info))
        }))
    }
}

/// An accepted connection on tokio's I/O traits, plain or after its TLS handshake. A server reaches
/// it through `Io::get_ref` and `TokioIo::inner`.
pub struct TokioStream(Inner);

enum Inner {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl TokioStream {
    /// Whether the connection completed a TLS handshake.
    pub fn is_tls(&self) -> bool {
        matches!(self.0, Inner::Tls(_))
    }
}

impl AsyncRead for TokioStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().0 {
            Inner::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Inner::Tls(stream) => Pin::new(&mut **stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TokioStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().0 {
            Inner::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Inner::Tls(stream) => Pin::new(&mut **stream).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().0 {
            Inner::Plain(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            Inner::Tls(stream) => Pin::new(&mut **stream).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match &self.0 {
            Inner::Plain(stream) => stream.is_write_vectored(),
            Inner::Tls(stream) => (**stream).is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().0 {
            Inner::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Inner::Tls(stream) => Pin::new(&mut **stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().0 {
            Inner::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Inner::Tls(stream) => Pin::new(&mut **stream).poll_shutdown(cx),
        }
    }
}
