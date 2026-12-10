//! The frame grammar every RPC link speaks; no external specification defines it. A frame is a
//! map keyed by one-letter names, and `t` carries the kind's name:
//!
//! ```text
//! req     {t:"req",id,p,h,d}      one request, unary or server-streaming
//! evt     {t:"evt",p,h,d}         event, no reply
//! res     {t:"res",id,d}          single reply
//! err     {t:"err",id,e:{kind,message,details}}
//! item    {t:"item",id,d}         reply-stream item
//! end     {t:"end",id}            reply stream ended cleanly
//! open    {t:"open",id,p,h}       start a streamed request
//! in      {t:"in",id,d}           request-stream item
//! in_end  {t:"in_end",id}         request stream ended
//! cancel  {t:"cancel",id}         caller gave up: fires ClientCancelled
//! credit  {t:"credit",id,n}       flow control, reserved
//! goaway  {t:"goaway"}            server draining: no new calls on this connection
//! ```
//!
//! [`Frame::InTooLarge`] is no frame of the grammar: a link's server side raises it in place of an
//! `in` it read past for its size, and no codec writes it.
//!
//! `id` is a `u64` the caller allocates per connection on TCP and UDP; a broker carries the
//! correlation natively. TCP, UDP and Redis carry the whole frame; on NATS, AMQP, MQTT and Kafka
//! the request lane carries `d` as the message body, `p` as the subject, queue or topic and `h` as
//! the broker's headers, and the reply lane carries `res`, `err`, `item` and `end` frames.

use std::fmt;

use bytes::Bytes;
use ulo_transport::{Details, ErrorKind};

use crate::transport::CallHeaders;

/// One frame of the grammar, or the link's own [`InTooLarge`](Frame::InTooLarge): what a
/// [`Link`](crate::Link) carries between client and server, encoded by its [`Codec`](crate::Codec).
///
/// Only a link implementation handles frames; an application never does. Each variant but
/// `Goaway` is `#[non_exhaustive]`, so code outside this crate builds one with its constructor
/// ([`Frame::req`], [`Frame::res`], ...) and matches it with `..`; `Frame::Goaway` is written as
/// it stands.
///
/// In every variant, `id` is the call's correlation id, `pattern` the `p` the call names, `headers`
/// the call's `h` and `data` its payload `d`.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    /// `req`: a request carrying one payload, unary or server-streaming.
    #[non_exhaustive]
    Req {
        /// The call's correlation id.
        id: u64,
        /// The pattern the request names.
        pattern: String,
        /// The call's headers.
        headers: CallHeaders,
        /// The request payload.
        data: Data,
    },
    /// `evt`: an event, answered by nothing.
    #[non_exhaustive]
    Evt {
        /// The pattern the event names.
        pattern: String,
        /// The event's headers.
        headers: CallHeaders,
        /// The event payload.
        data: Data,
    },
    /// `res`: the one reply to call `id`, which ends it.
    #[non_exhaustive]
    Res {
        /// The call's correlation id.
        id: u64,
        /// The reply payload; empty for a handler that answered nothing.
        data: Data,
    },
    /// `err`: call `id` failed, which ends it.
    #[non_exhaustive]
    Err {
        /// The call's correlation id.
        id: u64,
        /// The error's kind, message and details.
        error: ErrorBody,
    },
    /// `item`: one item of call `id`'s streamed reply.
    #[non_exhaustive]
    Item {
        /// The call's correlation id.
        id: u64,
        /// The item's payload.
        data: Data,
    },
    /// `end`: call `id`'s streamed reply ended cleanly.
    #[non_exhaustive]
    End {
        /// The call's correlation id.
        id: u64,
    },
    /// `open`: starts a streamed request, whose items follow as `in` frames.
    #[non_exhaustive]
    Open {
        /// The call's correlation id.
        id: u64,
        /// The pattern the call names.
        pattern: String,
        /// The call's headers.
        headers: CallHeaders,
    },
    /// `in`: one item of call `id`'s streamed request.
    #[non_exhaustive]
    In {
        /// The call's correlation id.
        id: u64,
        /// The item's payload.
        data: Data,
    },
    /// `in_end`: call `id`'s streamed request ended.
    #[non_exhaustive]
    InEnd {
        /// The call's correlation id.
        id: u64,
    },
    /// `cancel`: the caller of call `id` gave up. The server cancels the call's execution
    /// `ClientCancelled`, or `Disconnected` when a link delivers it with no reply path.
    #[non_exhaustive]
    Cancel {
        /// The call's correlation id.
        id: u64,
    },
    /// `credit`: flow control, reserved. No link sends it, and every link's decoder accepts it;
    /// the server drops it.
    #[non_exhaustive]
    Credit {
        /// The call's correlation id.
        id: u64,
        /// The items granted.
        n: u64,
    },
    /// `goaway`: the server is draining and takes no new call on this connection. The client
    /// lets the calls in flight finish and sends the next call over a new connection.
    Goaway,
    /// An `in` of call `id`, `size` bytes, that the link refused under its frame bound of
    /// `limit`, delivered in the item's place: the server ends the call's request with
    /// `ExtractError::TooLarge` and answers the call `bad_request` with the reason
    /// `payload_too_large`, as it does an item over its own `max_queued_bytes`. A caller's
    /// `cancel` is the caller leaving, so a link refusing an item delivers this, never a
    /// `cancel`. Never on the wire: a codec refuses to encode it.
    #[non_exhaustive]
    InTooLarge {
        /// The call's correlation id.
        id: u64,
        /// The refused item's size in bytes.
        size: u64,
        /// The link's frame bound in bytes.
        limit: u64,
    },
}

impl Frame {
    /// A [`Req`](Frame::Req) frame.
    pub fn req(id: u64, pattern: impl Into<String>, headers: CallHeaders, data: Data) -> Self {
        Frame::Req { id, pattern: pattern.into(), headers, data }
    }

    /// An [`Evt`](Frame::Evt) frame.
    pub fn evt(pattern: impl Into<String>, headers: CallHeaders, data: Data) -> Self {
        Frame::Evt { pattern: pattern.into(), headers, data }
    }

    /// A [`Res`](Frame::Res) frame.
    pub fn res(id: u64, data: Data) -> Self {
        Frame::Res { id, data }
    }

    /// An [`Err`](Frame::Err) frame.
    pub fn err(id: u64, error: ErrorBody) -> Self {
        Frame::Err { id, error }
    }

    /// An [`Item`](Frame::Item) frame.
    pub fn item(id: u64, data: Data) -> Self {
        Frame::Item { id, data }
    }

    /// An [`End`](Frame::End) frame.
    pub fn end(id: u64) -> Self {
        Frame::End { id }
    }

    /// An [`Open`](Frame::Open) frame.
    pub fn open(id: u64, pattern: impl Into<String>, headers: CallHeaders) -> Self {
        Frame::Open { id, pattern: pattern.into(), headers }
    }

    /// An [`In`](Frame::In) frame: one item of a streamed request. Named `input` because `in` is a
    /// keyword.
    #[doc(alias = "in")]
    pub fn input(id: u64, data: Data) -> Self {
        Frame::In { id, data }
    }

    /// An [`InEnd`](Frame::InEnd) frame.
    pub fn in_end(id: u64) -> Self {
        Frame::InEnd { id }
    }

    /// A [`Cancel`](Frame::Cancel) frame.
    pub fn cancel(id: u64) -> Self {
        Frame::Cancel { id }
    }

    /// A [`Credit`](Frame::Credit) frame.
    pub fn credit(id: u64, n: u64) -> Self {
        Frame::Credit { id, n }
    }

    /// An [`InTooLarge`](Frame::InTooLarge) signal, which a link's server side delivers in place
    /// of an `in` it refused for its size.
    pub fn in_too_large(id: u64, size: u64, limit: u64) -> Self {
        Frame::InTooLarge { id, size, limit }
    }

    /// The frame's `t`: `"req"`, `"evt"`, `"res"`, ..., and `"in_too_large"`, which no wire
    /// carries.
    pub fn kind(&self) -> &'static str {
        match self {
            Frame::Req { .. } => "req",
            Frame::Evt { .. } => "evt",
            Frame::Res { .. } => "res",
            Frame::Err { .. } => "err",
            Frame::Item { .. } => "item",
            Frame::End { .. } => "end",
            Frame::Open { .. } => "open",
            Frame::In { .. } => "in",
            Frame::InEnd { .. } => "in_end",
            Frame::Cancel { .. } => "cancel",
            Frame::Credit { .. } => "credit",
            Frame::Goaway => "goaway",
            Frame::InTooLarge { .. } => "in_too_large",
        }
    }

    /// The frame's `id`; `None` for `evt` and `goaway`.
    pub fn id(&self) -> Option<u64> {
        match self {
            Frame::Req { id, .. }
            | Frame::Res { id, .. }
            | Frame::Err { id, .. }
            | Frame::Item { id, .. }
            | Frame::End { id }
            | Frame::Open { id, .. }
            | Frame::In { id, .. }
            | Frame::InEnd { id }
            | Frame::Cancel { id }
            | Frame::Credit { id, .. }
            | Frame::InTooLarge { id, .. } => Some(*id),
            Frame::Evt { .. } | Frame::Goaway => None,
        }
    }
}

/// A frame's payload, `d`, already encoded by the link's codec: JSON text on a JSON link, one CBOR
/// item on a CBOR link. Empty means the frame carries no `d`, which decodes as `null`.
///
/// On a broker's request lane it is the message body as it stands, so a message published with
/// the broker's own tools reaches a handler. Its `Debug` output shows the length, not the bytes.
/// [`Codec::encode`](crate::Codec::encode) builds one from a value.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Data(pub(crate) Bytes);

impl Data {
    /// Payload bytes already encoded by the link's codec.
    pub fn new(bytes: impl Into<Bytes>) -> Self {
        Data(bytes.into())
    }

    /// The encoded bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The encoded bytes, without copying.
    pub fn into_bytes(self) -> Bytes {
        self.0
    }

    /// The length of the encoded bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the payload is absent.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Data {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Data").field(&self.0.len()).finish()
    }
}

/// An `err` frame's `e`: the error a server answered a call with, as it travels.
///
/// The wire writes the kind by its wire name (`"bad_request"`) and the details as `Details`
/// serializes them. A kind name the reader does not know reads back as [`ErrorKind::Internal`],
/// and a detail whose `type` it does not know as a [`Detail::Json`](crate::Detail::Json) holding
/// the entry whole.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct ErrorBody {
    /// The error's kind.
    pub kind: ErrorKind,
    /// The message the caller reads.
    pub message: String,
    /// The structured details, such as an `ErrorInfo` reason or a `RetryAfter`.
    pub details: Details,
}

impl ErrorBody {
    /// An error body from its three parts.
    pub fn new(kind: ErrorKind, message: impl Into<String>, details: Details) -> Self {
        ErrorBody { kind, message: message.into(), details }
    }
}

/// Whether a handler's payload is a `Serialize` value or raw bytes, as
/// [`RpcHandler::payload`](crate::RpcHandler::payload) and
/// [`RpcHandler::reply_payload`](crate::RpcHandler::reply_payload) record it.
///
/// The attributes set it from the signature: `Payload<Bytes>`, `Bytes` and `Inbound<Bytes>`
/// parameters mark the request `Binary`, and a return type of `Bytes`, bare, in a `Result` or as
/// a stream's items, marks the reply `Binary`. The server refuses a handler with a `Binary` request
/// or reply at startup on a link whose capabilities report `binary: false`, a JSON link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PayloadKind {
    /// A value encoded by the link's codec, JSON or CBOR.
    #[default]
    Serde,
    /// Raw bytes, which only a CBOR link carries.
    Binary,
}
