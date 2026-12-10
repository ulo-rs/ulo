//! The codecs a gateway's messages travel in: JSON in text frames, and MessagePack through
//! `rmp-serde` in binary frames under `codec = msgpack`.

use bytes::Bytes;
use serde::Serialize;
use serde::de::DeserializeOwned;
use ulo::BoxError;

use crate::envelope::Frame;

/// How a gateway's messages are encoded: `Json` unset, `MsgPack` under `codec = msgpack` on the
/// gateway attribute or [`GatewaySettings::codec`](crate::GatewaySettings::codec).
///
/// The codec decides the frame kind an envelope gateway reads and writes: a JSON gateway closes a
/// connection that sends a binary data frame with 1003, and a MessagePack gateway one that sends a
/// text frame. A hand-written [`Gateway`](crate::Gateway) receives every data frame as it arrived,
/// whatever its codec. MessagePack writes a struct as a map keyed by field name
/// (`rmp_serde::to_vec_named`), the form a client library in another language reads without
/// knowing the field order.
///
/// ```
/// use ulo_ws::{Codec, Frame};
///
/// let frame = Codec::Json.encode(&[1, 2]).expect("a list encodes");
/// assert_eq!(frame, Frame::text("[1,2]"));
/// let back: Vec<u8> = Codec::Json.decode(&frame).expect("the same codec decodes it");
/// assert_eq!(back, [1, 2]);
/// assert!(Codec::MsgPack.decode::<Vec<u8>>(&frame).is_err(), "a text frame is not MessagePack's");
/// ```
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Codec {
    /// JSON in text frames: `serde_json`.
    #[default]
    Json,
    /// MessagePack in binary frames: `rmp_serde`, structs written as maps keyed by field name.
    MsgPack,
}

impl Codec {
    /// `value` encoded as one frame: text for JSON, binary for MessagePack.
    ///
    /// # Errors
    ///
    /// The serializer's error, boxed: a map with keys JSON cannot carry, or a `Serialize` impl
    /// that fails.
    pub fn encode<T: Serialize + ?Sized>(self, value: &T) -> Result<Frame, BoxError> {
        match self {
            Codec::Json => Ok(Frame::Text(serde_json::to_string(value)?)),
            Codec::MsgPack => Ok(Frame::Binary(Bytes::from(rmp_serde::to_vec_named(value)?))),
        }
    }

    /// `T` decoded from `frame`.
    ///
    /// # Errors
    ///
    /// A frame of the other kind (binary for JSON, text for MessagePack), or the deserializer's
    /// error when the frame does not decode as `T`.
    pub fn decode<T: DeserializeOwned>(self, frame: &Frame) -> Result<T, BoxError> {
        match (self, frame) {
            (Codec::Json, Frame::Text(text)) => Ok(serde_json::from_str(text)?),
            (Codec::MsgPack, Frame::Binary(bytes)) => Ok(rmp_serde::from_slice(bytes)?),
            (Codec::Json, Frame::Binary(_)) => Err(BoxError::from("a JSON gateway's messages are text frames")),
            (Codec::MsgPack, Frame::Text(_)) => Err(BoxError::from("a MessagePack gateway's messages are binary frames")),
        }
    }

    /// Whether `frame` is of the kind this codec reads: text for JSON, binary for MessagePack.
    pub(crate) fn reads(self, frame: &Frame) -> bool {
        matches!((self, frame), (Codec::Json, Frame::Text(_)) | (Codec::MsgPack, Frame::Binary(_)))
    }
}
