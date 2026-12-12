use std::time::Duration;

use ulo::{Bound, TransportMetadata};

use crate::transport::Http;

/// 1024 bytes, for `.max_body(64 * KB)`.
pub const KB: u64 = 1024;

/// 1024 × 1024 bytes, for `.max_body(2 * MB)`.
pub const MB: u64 = 1024 * 1024;

/// A route's body limit in bytes, overriding the server's `.max_body(..)`, 2 MiB unset:
/// `#[meta(MaxBody(50 * MB))]`.
///
/// The limit holds the request body wherever it is read. The body extractors refuse a
/// `Content-Length` over it with 413 before any of the body is read; `Json`, `Form` and `Bytes`
/// fail with 413 the moment the bytes read pass it, before deserialization, and `BodyStream` and
/// `Multipart` end with a `TooLarge` error as the handler reads. A body a guard or interceptor
/// reads through [`HttpCx::take_body`](crate::HttpCx::take_body), or a middleware reads from
/// [`Request::body`](crate::Request::body), ends with an `ExtractError::TooLarge` naming `body`,
/// boxed, at the frame that takes the count past the limit, or at once when its declared length
/// is over it; returned with `?`, it answers 413.
///
/// Before routing the route is not known, so an unscoped pre-dispatch entry reads under the
/// largest limit any route declares, or the server's `max_body` when that is larger. Once routing
/// decides, the body is held to the route's limit, the bytes already read counted, and a request
/// no route matches to the server's `max_body`. A body a middleware rebuilds is held from routing
/// on as the one it replaced.
///
/// HTTP metadata: written on a handler of another transport, it fails to compile there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxBody(pub u64);

impl TransportMetadata for MaxBody {
    type Transport = Http;
}

/// A route's timeout: `#[meta(Timeout::after(Duration::from_secs(5)))]`. When it passes, the
/// execution is cancelled with `CancelReason::Deadline`. An answer not yet started is dropped, and
/// the error handlers receive `Timeout` under the server's `timeout_grace`. Their answer is the
/// response when it is produced within the grace, its body included: a body that ends in time is
/// buffered and written whole, with its exact length. A body whose end is reached on the first
/// poll, a `Full` among them, is written whatever its size; one the server waits on is buffered up
/// to 1 MiB. The first poll reads at most 32 frames, so a body of 33 or more frames over 1 MiB is
/// one the server waits on and answers 504 even when every frame is ready. Unclaimed, not answered within the grace, or answered with a body still open when the
/// grace runs out, an `Sse` among them, or a waited-on body yielding more than 1 MiB before it
/// ends, it renders 504.
///
/// The most specific declaration wins, as for all metadata, so under a `#[handlers]` impl that
/// declares a timeout, a handler's own declaration decides:
///
/// | Handler declares | Effect |
/// |---|---|
/// | nothing | the impl's timeout |
/// | `Timeout::after(d)` | `d` |
/// | `Timeout::OFF` | no timeout |
/// | `Timeout(Bound::Default)` | the server's route-timeout default, which is none |
///
/// `Bound::Default` means the server's default here as everywhere else, not the impl's timeout; a
/// handler inherits the impl's timeout by declaring nothing.
///
/// `Timeout::after(Duration::ZERO)` is refused in `prepare`, once per declaration, naming every
/// route that runs with it. A zero that every handler under it replaces is not refused.
///
/// HTTP metadata: written on a handler of another transport, it fails to compile there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeout(pub Bound);

impl TransportMetadata for Timeout {
    type Transport = Http;
}

impl Timeout {
    /// No timeout, lifting one the `#[handlers]` impl declares: `#[meta(Timeout::OFF)]`.
    pub const OFF: Timeout = Timeout(Bound::Unbounded);

    /// A timeout of `d`: `Timeout(Bound::After(d))`.
    pub const fn after(d: Duration) -> Timeout {
        Timeout(Bound::After(d))
    }

    /// How long the route may run, `None` for no timeout.
    pub(crate) fn duration(self) -> Option<Duration> {
        match self.0 {
            Bound::After(d) => Some(d),
            // The server has no route-timeout default, so `Default` is no timeout.
            Bound::Default | Bound::Unbounded => None,
        }
    }
}
