//! The smol listener for `ulo`'s hyper servers: `ulo-server-hyper`'s [`Listener`] over
//! `async-net`'s sockets, with `futures-rustls` for TLS and `ulo-server-hyper`'s `FuturesIo` for
//! hyper's I/O traits. No tokio runtime is involved: the sockets are `async-io`'s, whose reactor
//! runs on a thread of its own, and every task the server spawns goes through the app's runtime,
//! `ulo_runtime_smol::Smol` on a smol app. A server names it as its listener type,
//! `ulo_http_hyper::ServerOn::<SmolListener>`.
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.5"
//! ulo-http-hyper = { version = "=0.1.0-alpha.5", default-features = false }
//! ulo-listener-smol = "=0.1.0-alpha.5"
//! ulo-runtime-smol = "=0.1.0-alpha.5"
//! ```
//!
//! No cargo features. `ulo-http-hyper`'s default `tokio` feature builds the tokio listener beside
//! this one; `default-features = false` leaves it out.
//!
//! ```
//! # use ulo::App;
//! # #[ulo::module]
//! # struct AppModule;
//! # async fn f(executor: std::sync::Arc<ulo_runtime_smol::Executor<'static>>) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! let app = App::builder(AppModule).runtime(ulo_runtime_smol::Smol::new(executor)).wire()?.connect().await?
//!     .bind(ulo_http_hyper::ServerOn::<ulo_listener_smol::SmolListener>::new("0.0.0.0:8080"))
//!     .listen().await?;
//! # let _ = app; Ok(())
//! # }
//! ```
//!
//! It adopts the sockets `ulo-net` bound or inherited, so endpoints, port 0 and socket activation
//! behave as on every other listener. hyper itself depends on tokio with its `sync` feature, so
//! tokio's synchronisation primitives are in this crate's tree through `ulo-server-hyper`; nothing
//! else of tokio is.
//!
//! # Supported
//!
//! - Plain TCP and TLS through `futures-rustls`, on the rustls configuration `ulo_net::Tls` loads.
//! - The sockets `ulo-net` binds or inherits, port 0 and socket activation included.
//! - The TLS session's ALPN protocol, SNI name and verified client certificates, reported to the
//!   server through `ulo_server_hyper::tls_info`.
//! - Any executor: the sockets need no runtime current, so `bind` succeeds on any app, a tokio
//!   one included.
//!
//! # Not supported
//!
//! - Unix domain sockets.
//!
//! A connection's reads yield to the executor every 32nd read ([`SmolStream`]), so a peer that
//! keeps a socket readable does not hold a thread.

#![warn(missing_docs)]

// The README's examples, compiled as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_net::{TcpListener, TcpStream};
use futures_io::{AsyncRead, AsyncWrite};
use futures_rustls::TlsAcceptor;
use futures_rustls::server::TlsStream;
use ulo_server_hyper::{FuturesIo, Incoming, Listener, tls_info};
use ulo_net::{BoundListener, Hold};
use ulo_net::rustls::ServerConfig;

/// One socket adopted into `async-io`'s reactor, with its TLS acceptor when the server has TLS.
///
/// [`Listener::adopt`] fails only when `async-io` cannot register the socket. The TLS handshake
/// runs on the connection's task, not in [`Listener::accept`].
pub struct SmolListener {
    tcp: TcpListener,
    tls: Option<TlsAcceptor>,
    /// Dropped after `tcp`, returning an inherited socket to the activation table.
    _hold: Hold,
}

impl Listener for SmolListener {
    type Io = FuturesIo<SmolStream>;

    fn adopt(listener: BoundListener, tls: Option<Arc<ServerConfig>>) -> io::Result<Self> {
        let (std, hold) = listener.into_std();
        let tcp = TcpListener::try_from(std)?;
        Ok(SmolListener { tcp, tls: tls.map(TlsAcceptor::from), _hold: hold })
    }

    async fn accept(&self) -> io::Result<Incoming<Self::Io>> {
        let (stream, peer) = self.tcp.accept().await?;
        let local = stream.local_addr().ok();
        let Some(acceptor) = self.tls.clone() else {
            return Ok(Incoming::plain(FuturesIo::new(SmolStream { inner: Inner::Plain(stream), reads: 0 }), peer, local));
        };
        Ok(Incoming::handshaking(peer, local, async move {
            let stream = acceptor.accept(stream).await?;
            let info = tls_info(stream.get_ref().1);
            Ok((FuturesIo::new(SmolStream { inner: Inner::Tls(Box::new(stream)), reads: 0 }), info))
        }))
    }
}

/// Reads a connection answers between the turns it gives the runtime's other tasks.
const READS_PER_TURN: usize = 32;

/// An accepted connection on `futures-io`'s traits, plain or after its TLS handshake. A server
/// reaches it through `Io::get_ref` and `FuturesIo::get_ref`.
///
/// Every 32nd read answers `Pending` and wakes its task at once. `async-io`'s
/// sockets answer a read at once while the peer's bytes keep arriving, and a connection loop that
/// awaits nothing else, hyper's HTTP/2 one reading a flood of frames that need no answer among
/// them, would otherwise keep its thread from every other task, and the abort that ends the
/// connection after the drain would never take effect. tokio's cooperative budget does the same
/// for a tokio socket.
pub struct SmolStream {
    inner: Inner,
    reads: usize,
}

enum Inner {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl SmolStream {
    /// Whether the connection completed a TLS handshake.
    pub fn is_tls(&self) -> bool {
        matches!(self.inner, Inner::Tls(_))
    }
}

impl AsyncRead for SmolStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.reads += 1;
        if this.reads.is_multiple_of(READS_PER_TURN) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        match &mut this.inner {
            Inner::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Inner::Tls(stream) => Pin::new(&mut **stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for SmolStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().inner {
            Inner::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Inner::Tls(stream) => Pin::new(&mut **stream).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().inner {
            Inner::Plain(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            Inner::Tls(stream) => Pin::new(&mut **stream).poll_write_vectored(cx, bufs),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            Inner::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Inner::Tls(stream) => Pin::new(&mut **stream).poll_flush(cx),
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().inner {
            Inner::Plain(stream) => Pin::new(stream).poll_close(cx),
            Inner::Tls(stream) => Pin::new(&mut **stream).poll_close(cx),
        }
    }
}
