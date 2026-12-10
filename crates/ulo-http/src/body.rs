use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_core::Stream;
use http_body::{Body as _, Frame, SizeHint};
use http_body_util::combinators::UnsyncBoxBody;
use ulo::{BoxError, ExecutionRef};
use ulo_transport::{ExtractError, Tracked};

/// The one body type of requests and responses: a stream of `Bytes` frames, the `http_body::Body`
/// every backend converts to and from at its edge.
///
/// Dropping a request body unread is not a disconnect: `CancelReason::Disconnected` fires only when
/// the backend observes the peer close the connection or reset the stream.
pub struct HttpBody {
    inner: UnsyncBoxBody<Bytes, BoxError>,
    /// A `Tracked` inside reports this body's end, so the service does not wrap it again. A body
    /// rebuilt around this one through [`HttpBody::new`] starts unmarked and is wrapped again, and
    /// its end is reported once, the first report winning.
    tracked: bool,
    /// The limit of the [`Capped`] this body is, so a second [`capped`](Self::capped) lowers it
    /// in place and the bytes already read keep counting. A body rebuilt around this one through
    /// [`HttpBody::new`] starts without one, and a second cap is wrapped around it.
    cap: Option<Arc<AtomicU64>>,
}

/// `HttpBody` under the name a response reads with: `Body::stream(s)`.
pub type Body = HttpBody;

impl HttpBody {
    /// A body with no bytes, which ends at once.
    pub fn empty() -> Self {
        HttpBody::new(http_body_util::Empty::<Bytes>::new())
    }

    /// A body holding `bytes` in one frame, its length known.
    pub fn from_bytes(bytes: impl Into<Bytes>) -> Self {
        HttpBody::new(http_body_util::Full::new(bytes.into()))
    }

    /// A streaming body: chunked encoding on HTTP/1.1, data frames on HTTP/2. The service wraps it
    /// in `ulo_transport::Tracked` as it answers, however the response holding it was built, so
    /// `on_stream_end` callbacks learn how it ended.
    pub fn stream<S, E>(stream: S) -> Self
    where
        S: Stream<Item = Result<Bytes, E>> + Send + 'static,
        E: Into<BoxError>,
    {
        use futures_util::StreamExt;
        let frames = stream.map(|chunk: Result<Bytes, E>| -> Result<Frame<Bytes>, BoxError> { chunk.map(Frame::data).map_err(Into::into) });
        HttpBody::new(http_body_util::StreamBody::new(frames))
    }

    /// Any `http_body::Body` of `Bytes`, its error boxed.
    ///
    /// A host handing over a request body states a read that failed because the caller went away
    /// with an `io::Error` of kind `UnexpectedEof`, `ConnectionReset`, `ConnectionAborted`,
    /// `BrokenPipe` or `NotConnected` down the error's `source()` chain, as hyper's errors carry
    /// one: the body extractors then fail `ExtractError::Cancelled`, kind `Cancelled`, where any
    /// other read error is `Malformed`.
    ///
    /// Every one of those kinds anywhere in the chain reads as the caller leaving, so a layer the
    /// host puts between the connection and this body, a decompressor among them, wraps its own
    /// failures in an error of its own whose chain carries none of them: a gzip stream cut short
    /// that a decoder reports as `UnexpectedEof` would otherwise read as `Cancelled` rather than
    /// `Malformed`. A read error of the connection beneath the layer is passed on as it is.
    pub fn new<B>(body: B) -> Self
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        use http_body_util::BodyExt;
        HttpBody { inner: body.map_err(Into::into).boxed_unsync(), tracked: false, cap: None }
    }

    /// This request body held to `limit` bytes: a data frame that takes the count past it, or a
    /// size hint whose lower bound already does, ends the body with an
    /// `ExtractError::TooLarge` naming `body` and `limit`, boxed, and nothing after it. A body
    /// this already returned is narrowed in place, keeping the bytes it has read, so a limit set
    /// after routing counts what a pre-dispatch entry read before it.
    pub(crate) fn capped(self, limit: u64) -> HttpBody {
        if let Some(cap) = &self.cap {
            cap.fetch_min(limit, Ordering::AcqRel);
            return self;
        }
        let cap = Arc::new(AtomicU64::new(limit));
        let body = HttpBody::new(Capped { inner: self, limit: Arc::clone(&cap), read: 0, ended: false });
        HttpBody { cap: Some(cap), ..body }
    }

    /// This body wrapped in `Tracked`, so the execution's `on_stream_end` callbacks learn whether
    /// it was written to its end. A body of known length is written whole, and one already
    /// wrapped reports its own end: each is returned as it is.
    pub(crate) fn tracked(self, exec: ExecutionRef) -> HttpBody {
        if self.tracked || self.size_hint().exact().is_some() {
            return self;
        }
        let frames = Tracked::new(http_body_util::BodyStream::new(self), exec);
        HttpBody::new(http_body_util::StreamBody::new(frames)).marked()
    }

    /// Whether this body is a stream whose end `on_stream_end` learns: one of unknown length, or
    /// one a `Tracked` inside already reports.
    pub(crate) fn streams(&self) -> bool {
        self.tracked || self.size_hint().exact().is_none()
    }

    /// This body marked as one a `Tracked` inside reports the end of.
    fn marked(mut self) -> HttpBody {
        self.tracked = true;
        self
    }

    /// `wrap(self)` as a body, keeping this body's mark: for a wrapper that passes every frame on.
    pub(crate) fn rewrapped<B>(self, wrap: impl FnOnce(HttpBody) -> B) -> HttpBody
    where
        B: http_body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<BoxError>,
    {
        let tracked = self.tracked;
        let body = HttpBody::new(wrap(self));
        if tracked { body.marked() } else { body }
    }
}

impl Default for HttpBody {
    fn default() -> Self {
        HttpBody::empty()
    }
}

impl From<Bytes> for HttpBody {
    fn from(bytes: Bytes) -> Self {
        HttpBody::from_bytes(bytes)
    }
}

impl From<String> for HttpBody {
    fn from(text: String) -> Self {
        HttpBody::from_bytes(text)
    }
}

impl From<&'static str> for HttpBody {
    fn from(text: &'static str) -> Self {
        HttpBody::from_bytes(text)
    }
}

impl From<Vec<u8>> for HttpBody {
    fn from(bytes: Vec<u8>) -> Self {
        HttpBody::from_bytes(bytes)
    }
}

impl http_body::Body for HttpBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// A request body held to a limit that [`HttpBody::capped`] may lower while it is read.
struct Capped {
    inner: HttpBody,
    limit: Arc<AtomicU64>,
    read: u64,
    /// The limit was passed: the error frame went out and nothing follows it.
    ended: bool,
}

impl Capped {
    fn refuse(&mut self, limit: u64) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        self.ended = true;
        Poll::Ready(Some(Err(Box::new(ExtractError::too_large("body", limit)))))
    }
}

impl http_body::Body for Capped {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        if this.ended {
            return Poll::Ready(None);
        }
        let limit = this.limit.load(Ordering::Acquire);
        // A body that declares more than the limit is refused before any of it is read.
        if this.read.saturating_add(this.inner.size_hint().lower()) > limit {
            return this.refuse(limit);
        }
        let frame = std::task::ready!(Pin::new(&mut this.inner).poll_frame(cx));
        if let Some(Ok(frame)) = &frame
            && let Some(data) = frame.data_ref()
        {
            this.read = this.read.saturating_add(data.len() as u64);
            if this.read > limit {
                return this.refuse(limit);
            }
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.ended || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
