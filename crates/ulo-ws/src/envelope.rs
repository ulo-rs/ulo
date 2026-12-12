//! The message envelope, defined here since no specification covers one:
//!
//! ```text
//! → {"event":"chat.send","id":7,"data":{...}}
//! ← {"id":7,"data":{...}}                                  single answer
//! ← {"id":7,"data":{...}} ... {"id":7,"complete":true}     streamed answer
//! ← {"id":7,"error":{"kind":"forbidden","message":"...","details":[...]}}
//! → {"event":"cancel","id":7}                              cancels message 7
//! ← {"event":"notice","data":{...}}                        broadcast
//! ```
//!
//! `cancel` is a reserved event name; `complete`, `error` and `data` are server-side keys. A
//! message without an `id` is fire-and-forget. The event field's name is the gateway's `event`
//! setting. Under `codec = msgpack` the same keys travel as a MessagePack map in a binary frame.

use std::collections::HashMap;
use std::fmt;

use async_tungstenite::tungstenite::Message;
use bytes::Bytes;
use serde::de::{self, DeserializeOwned, DeserializeSeed, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use ulo::BoxError;
use ulo_transport::{CallError, DecodeFailure, Details, ExtractError, FieldViolation, FromCall, IntoReply, IntoReplyError, ParsedValue, Validate, decode_json};

use crate::codec::Codec;
use crate::transport::{Reply, Ws, WsCx};

/// One data message's content: a text frame or a binary frame.
///
/// Returned from a handler, or in [`Reply::One`], it is the envelope's `data`
/// as it stands: JSON text on a JSON gateway, MessagePack bytes on a MessagePack one, and a frame
/// of the other kind fails the answer as `Internal` when it is written. Through
/// [`Connection::send`](crate::Connection::send) it is written as one message with no envelope,
/// which is how a hand-written [`Gateway`](crate::Gateway) speaks its own protocol; its
/// [`on_message`](crate::Gateway::on_message) receives each data message as a `Frame`.
///
/// `Debug` prints the kind and the length, never the content.
///
/// ```
/// use ulo_ws::Frame;
///
/// let frame = Frame::json(&serde_json::json!({ "type": "pong" })).expect("a JSON object");
/// assert_eq!(frame.as_text(), Some(r#"{"type":"pong"}"#));
/// assert_eq!(Frame::binary(vec![1, 2]).as_bytes(), [1, 2]);
/// ```
#[derive(Clone, PartialEq, Eq)]
pub enum Frame {
    /// A text frame: UTF-8.
    Text(String),
    /// A binary frame.
    Binary(Bytes),
}

impl Frame {
    /// A text frame carrying `text`.
    pub fn text(text: impl Into<String>) -> Frame {
        Frame::Text(text.into())
    }

    /// A binary frame carrying `bytes`.
    pub fn binary(bytes: impl Into<Bytes>) -> Frame {
        Frame::Binary(bytes.into())
    }

    /// `value` as JSON text in a text frame.
    ///
    /// # Errors
    ///
    /// `serde_json`'s error when `value` does not serialize, a map whose keys are not strings
    /// among them.
    pub fn json<T: serde::Serialize + ?Sized>(value: &T) -> Result<Frame, serde_json::Error> {
        serde_json::to_string(value).map(Frame::Text)
    }

    /// The text of a text frame; `None` for a binary one.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Frame::Text(text) => Some(text),
            Frame::Binary(_) => None,
        }
    }

    /// The frame's payload: a text frame's UTF-8 bytes or a binary frame's bytes.
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Frame::Text(text) => text.as_bytes(),
            Frame::Binary(bytes) => bytes,
        }
    }

    pub(crate) fn into_message(self) -> Message {
        match self {
            Frame::Text(text) => Message::text(text),
            Frame::Binary(bytes) => Message::binary(bytes),
        }
    }
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Frame::Text(text) => f.debug_tuple("Frame::Text").field(&text.len()).finish(),
            Frame::Binary(bytes) => f.debug_tuple("Frame::Binary").field(&bytes.len()).finish(),
        }
    }
}

/// A frame as a handler's answer: the envelope's `data` as it stands, which on a JSON gateway is
/// JSON text and on a MessagePack gateway MessagePack bytes. A frame of the other kind fails the
/// answer as an internal error when it is written.
impl IntoReply<Ws> for Frame {
    fn into_reply(self, cx: &WsCx) -> Result<Reply, IntoReplyError> {
        let _ = cx;
        Ok(Reply::One(self))
    }
}

/// A message's `id`: any JSON scalar, kept as the client wrote it so the answer echoes it byte
/// for byte, and compared by that text. A `cancel` names the message it cancels by an equal id.
/// An `id` of `null` is no id, and an object or an array is refused as `bad_request`.
///
/// On a MessagePack gateway the id is kept as the JSON text of the scalar it decoded to, and
/// written back as that scalar: equal by value, not by bytes. Read it from
/// [`WsCx::id`](crate::WsCx::id).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MessageId(pub(crate) String);

impl MessageId {
    /// The id's JSON text: `7`, `"a1"`.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The message's `data` as `T`, a handler parameter: `msg: Payload<ChatMessage>`.
///
/// Decoded by the gateway's codec when the handler runs. A message without a `data` key fails as
/// [`ExtractError::Missing`] naming `data`. On JSON the `data` has already parsed as JSON with the
/// envelope, so one that does not decode as `T` does not fit it and fails as `Mismatched`,
/// classified `Unprocessable`; on MessagePack the decode and the parse are one step, and a failure
/// is `Malformed`. Either failure's message is built from its structure, the path, the kind of
/// value found and what `T` expected, and never quotes the `data`. It consumes the payload, so a
/// handler takes one; [`Valid<Payload<T>>`](crate::Valid) checks `T` after it decodes.
///
/// ```
/// use ulo::{controller, handlers};
/// use ulo_ws::Payload;
///
/// #[derive(serde::Deserialize)]
/// struct Join {
///     room: String,
/// }
///
/// #[controller]
/// struct Lobby;
///
/// #[handlers]
/// #[ulo_ws::gateway(path = "/lobby")]
/// impl Lobby {
///     /// `{"event":"join","id":1,"data":{"room":"a"}}` answers `{"id":1,"data":"a"}`.
///     #[ulo_ws::message("join")]
///     async fn join(&self, msg: Payload<Join>) -> String {
///         msg.0.room
///     }
/// }
/// ```
#[derive(Clone, Debug)]
pub struct Payload<T>(
    /// The decoded `data`.
    pub T,
);

impl<T> Payload<T> {
    /// The decoded `data`.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T: DeserializeOwned + Send + 'static> FromCall<Ws> for Payload<T> {
    const CONSUMES_BODY: bool = true;

    async fn from_call(cx: &WsCx) -> Result<Self, ExtractError> {
        let decoded: Result<Option<T>, DecodeFailure> = match &cx.inner.data {
            Data::Absent => Ok(None),
            Data::Json(raw) => decode_json::<T>(raw.get().as_bytes()).map(Some),
            Data::MsgPack(frame) => match rmp_serde::from_slice::<DataField<T>>(frame) {
                Ok(DataField { data: Field::Present(value) }) => Ok(Some(value)),
                Ok(DataField { data: Field::Absent }) => Ok(None),
                Err(error) => Err(DecodeFailure::malformed(Box::new(error), msgpack_misfit::<T>(frame))),
            },
        };
        match decoded {
            Ok(Some(value)) => Ok(Payload(value)),
            Ok(None) => Err(ExtractError::missing("data")),
            Err(failure) => Err(failure.into_extract("data", cx.app())),
        }
    }
}

/// Why a MessagePack message's `data` does not decode as `T`, from the message parsed again as a
/// `ParsedValue`, or the category alone when it does not parse as one.
fn msgpack_misfit<T: DeserializeOwned>(frame: &[u8]) -> String {
    let parsed = (frame.len() <= ParsedValue::DESCRIBED_UP_TO).then(|| rmp_serde::from_slice::<DataField<ParsedValue>>(frame));
    let misfit = match parsed {
        Some(Ok(DataField { data: Field::Present(parsed) })) => parsed.misfit::<T>(),
        Some(Ok(DataField { data: Field::Absent }) | Err(_)) | None => None,
    };
    misfit.map_or_else(|| "it does not decode as the expected type".to_owned(), |misfit| misfit.to_string())
}

/// `Valid<Payload<T>>` checks the `T`.
impl<T: Validate> Validate for Payload<T> {
    fn validate(&self) -> Result<(), Vec<FieldViolation>> {
        self.0.validate()
    }
}

/// A received message's `data`, kept undecoded until a handler reads it.
pub(crate) enum Data {
    Absent,
    /// The `data` value's JSON text.
    Json(Box<RawValue>),
    /// The whole MessagePack message, decoded again with only its `data` key typed.
    MsgPack(Bytes),
}

/// The keys of a received message the gateway routes by.
pub(crate) struct Head {
    pub(crate) event: String,
    pub(crate) id: Option<MessageId>,
    pub(crate) data: Data,
}

/// A message the envelope cannot route: answered with the `error` envelope, kind `bad_request`,
/// carrying the `id` when one was read.
pub(crate) struct BadMessage {
    pub(crate) id: Option<MessageId>,
    pub(crate) reason: String,
}

/// The routing keys of `frame`, a data message of the kind `codec` reads.
pub(crate) fn parse(codec: Codec, event_field: &str, frame: &Frame) -> Result<Head, BadMessage> {
    match (codec, frame) {
        (Codec::Json, Frame::Text(text)) => parse_json(event_field, text),
        (Codec::MsgPack, Frame::Binary(bytes)) => parse_msgpack(event_field, bytes),
        _ => Err(BadMessage { id: None, reason: "the frame is not of the kind the gateway's codec reads".to_owned() }),
    }
}

fn parse_json(event_field: &str, text: &str) -> Result<Head, BadMessage> {
    let mut fields: HashMap<String, Box<RawValue>> = serde_json::from_str(text)
        .map_err(|_| BadMessage { id: None, reason: "a message is a JSON object".to_owned() })?;
    let id = match fields.remove("id") {
        None => None,
        Some(raw) => json_id(&raw).map_err(|reason| BadMessage { id: None, reason })?,
    };
    let event = match fields.remove(event_field) {
        Some(raw) => serde_json::from_str::<String>(raw.get())
            .map_err(|_| BadMessage { id: id.clone(), reason: format!("`{event_field}` is a string") })?,
        None => return Err(BadMessage { id, reason: format!("a message names its event in `{event_field}`") }),
    };
    let data = fields.remove("data").map_or(Data::Absent, Data::Json);
    Ok(Head { event, id, data })
}

/// A JSON scalar's text as the id; `null` is no id.
fn json_id(raw: &RawValue) -> Result<Option<MessageId>, String> {
    let text = raw.get().trim();
    match text.as_bytes().first() {
        Some(b'{' | b'[') => Err("`id` is a JSON scalar: a string, a number or a boolean".to_owned()),
        _ if text == "null" => Ok(None),
        _ => Ok(Some(MessageId(text.to_owned()))),
    }
}

fn parse_msgpack(event_field: &str, bytes: &Bytes) -> Result<Head, BadMessage> {
    let mut deserializer = rmp_serde::Deserializer::new(&bytes[..]);
    let read = HeadSeed { event_field }
        .deserialize(&mut deserializer)
        .map_err(|_| BadMessage { id: None, reason: "a message is a MessagePack map keyed by strings".to_owned() })?;
    let id = match read.id {
        None | Some(IdScalar::Null) => None,
        Some(scalar) => match serde_json::to_string(&scalar) {
            Ok(text) => Some(MessageId(text)),
            Err(_) => return Err(BadMessage { id: None, reason: "`id` is a string, a number or a boolean".to_owned() }),
        },
    };
    let Some(event) = read.event else {
        return Err(BadMessage { id, reason: format!("a message names its event in `{event_field}`") });
    };
    let data = if read.data { Data::MsgPack(bytes.clone()) } else { Data::Absent };
    Ok(Head { event, id, data })
}

/// What one pass over a MessagePack message reads: the event, the id, and whether `data` is
/// present.
struct HeadRead {
    event: Option<String>,
    id: Option<IdScalar>,
    data: bool,
}

struct HeadSeed<'a> {
    event_field: &'a str,
}

impl<'de> DeserializeSeed<'de> for HeadSeed<'_> {
    type Value = HeadRead;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<HeadRead, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for HeadSeed<'_> {
    type Value = HeadRead;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a map keyed by strings")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<HeadRead, A::Error> {
        let mut read = HeadRead { event: None, id: None, data: false };
        while let Some(key) = map.next_key::<String>()? {
            if key == self.event_field {
                read.event = Some(map.next_value::<String>()?);
            } else if key == "id" {
                read.id = Some(map.next_value::<IdScalar>()?);
            } else {
                read.data |= key == "data";
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(read)
    }
}

/// An `id` as a MessagePack message carries it: a scalar, or nil for none.
enum IdScalar {
    Null,
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Str(String),
}

impl<'de> Deserialize<'de> for IdScalar {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(IdVisitor)
    }
}

struct IdVisitor;

impl<'de> Visitor<'de> for IdVisitor {
    type Value = IdScalar;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string, a number, a boolean or nil")
    }

    fn visit_unit<E: de::Error>(self) -> Result<IdScalar, E> {
        Ok(IdScalar::Null)
    }

    fn visit_none<E: de::Error>(self) -> Result<IdScalar, E> {
        Ok(IdScalar::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<IdScalar, E> {
        Ok(IdScalar::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<IdScalar, E> {
        Ok(IdScalar::I64(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<IdScalar, E> {
        Ok(IdScalar::U64(value))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<IdScalar, E> {
        Ok(IdScalar::F64(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<IdScalar, E> {
        Ok(IdScalar::Str(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<IdScalar, E> {
        Ok(IdScalar::Str(value))
    }
}

impl Serialize for IdScalar {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            IdScalar::Null => serializer.serialize_unit(),
            IdScalar::Bool(value) => serializer.serialize_bool(*value),
            IdScalar::I64(value) => serializer.serialize_i64(*value),
            IdScalar::U64(value) => serializer.serialize_u64(*value),
            IdScalar::F64(value) => serializer.serialize_f64(*value),
            IdScalar::Str(value) => serializer.serialize_str(value),
        }
    }
}

/// A MessagePack message decoded with only its `data` key typed, the other keys skipped.
#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct DataField<T> {
    #[serde(default)]
    data: Field<T>,
}

/// `data` present, its `nil` included, or absent.
enum Field<T> {
    Absent,
    Present(T),
}

// A derive would bound `T: Default`, which a payload type need not implement.
#[allow(clippy::derivable_impls)]
impl<T> Default for Field<T> {
    fn default() -> Self {
        Field::Absent
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Field<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Field::Present)
    }
}

/// `{"id":id,"data":data}`, or `{"data":data}` without an id. `data` is already encoded by the
/// codec, and a frame of the other kind is refused.
pub(crate) fn data(codec: Codec, id: Option<&MessageId>, data: &Frame) -> Result<Message, BoxError> {
    match (codec, data) {
        (Codec::Json, Frame::Text(text)) => {
            let mut out = String::with_capacity(text.len() + 32);
            out.push('{');
            if let Some(id) = id {
                out.push_str("\"id\":");
                out.push_str(id.as_str());
                out.push(',');
            }
            out.push_str("\"data\":");
            out.push_str(text);
            out.push('}');
            Ok(Message::text(out))
        }
        (Codec::MsgPack, Frame::Binary(bytes)) => {
            let mut out = Vec::with_capacity(bytes.len() + 32);
            map_header(&mut out, if id.is_some() { 2 } else { 1 });
            if let Some(id) = id {
                write_str(&mut out, "id");
                write_id(&mut out, id)?;
            }
            write_str(&mut out, "data");
            out.extend_from_slice(bytes);
            Ok(Message::binary(out))
        }
        (Codec::Json, Frame::Binary(_)) | (Codec::MsgPack, Frame::Text(_)) => Err(wrong_kind(codec)),
    }
}

/// [`data`]'s refusal of `frame` without the envelope it would build: for a reply nothing is
/// written for, the answer to a message without an `id`.
pub(crate) fn check_data(codec: Codec, frame: &Frame) -> Result<(), BoxError> {
    if codec.reads(frame) { Ok(()) } else { Err(wrong_kind(codec)) }
}

fn wrong_kind(codec: Codec) -> BoxError {
    match codec {
        Codec::Json => BoxError::from("a JSON gateway's reply data is a text frame"),
        Codec::MsgPack => BoxError::from("a MessagePack gateway's reply data is a binary frame"),
    }
}

/// `{"id":id,"complete":true}`: a streamed answer's end, and the answer to a message with an id
/// whose handler returned nothing.
pub(crate) fn complete(codec: Codec, id: Option<&MessageId>) -> Message {
    match codec {
        Codec::Json => match id {
            Some(id) => Message::text(format!("{{\"id\":{},\"complete\":true}}", id.as_str())),
            None => Message::text("{\"complete\":true}"),
        },
        Codec::MsgPack => {
            let mut out = Vec::with_capacity(24);
            let id = id.and_then(|id| {
                let mut encoded = Vec::new();
                write_id(&mut encoded, id).ok().map(|()| encoded)
            });
            map_header(&mut out, if id.is_some() { 2 } else { 1 });
            if let Some(id) = id {
                write_str(&mut out, "id");
                out.extend_from_slice(&id);
            }
            write_str(&mut out, "complete");
            out.push(0xc3);
            Message::binary(out)
        }
    }
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    kind: &'a str,
    message: &'a str,
    details: &'a Details,
}

/// `{"id":id,"error":{"kind","message","details"}}`, or without the id.
pub(crate) fn error(codec: Codec, id: Option<&MessageId>, error: &CallError) -> Message {
    let body = ErrorBody { kind: error.kind().as_str(), message: error.message(), details: error.details() };
    match codec {
        Codec::Json => {
            let body = serde_json::to_string(&body)
                .unwrap_or_else(|_| "{\"kind\":\"internal\",\"message\":\"internal error\",\"details\":[]}".to_owned());
            match id {
                Some(id) => Message::text(format!("{{\"id\":{},\"error\":{body}}}", id.as_str())),
                None => Message::text(format!("{{\"error\":{body}}}")),
            }
        }
        Codec::MsgPack => {
            let mut out = Vec::with_capacity(64);
            let id = id.and_then(|id| {
                let mut encoded = Vec::new();
                write_id(&mut encoded, id).ok().map(|()| encoded)
            });
            map_header(&mut out, if id.is_some() { 2 } else { 1 });
            if let Some(id) = id {
                write_str(&mut out, "id");
                out.extend_from_slice(&id);
            }
            write_str(&mut out, "error");
            match rmp_serde::to_vec_named(&body) {
                Ok(encoded) => out.extend_from_slice(&encoded),
                Err(_) => {
                    map_header(&mut out, 2);
                    write_str(&mut out, "kind");
                    write_str(&mut out, "internal");
                    write_str(&mut out, "message");
                    write_str(&mut out, "internal error");
                }
            }
            Message::binary(out)
        }
    }
}

/// A broadcast as the adapter carries it between processes, whatever each gateway's codec:
/// `{"event":event,"data":data}` in JSON. Each process re-encodes it per gateway on delivery.
pub(crate) fn broadcast<T: Serialize + ?Sized>(event: &str, data: &T) -> Result<Bytes, serde_json::Error> {
    #[derive(Serialize)]
    struct Carried<'a, T: ?Sized> {
        event: &'a str,
        data: &'a T,
    }
    serde_json::to_vec(&Carried { event, data }).map(Bytes::from)
}

/// A carried broadcast read back: its event and its data's JSON text.
pub(crate) struct Carried {
    pub(crate) event: String,
    pub(crate) data: Box<RawValue>,
}

pub(crate) fn read_broadcast(bytes: &[u8]) -> Result<Carried, serde_json::Error> {
    #[derive(Deserialize)]
    struct Read {
        event: String,
        data: Box<RawValue>,
    }
    let Read { event, data } = serde_json::from_slice(bytes)?;
    Ok(Carried { event, data })
}

/// `{<event field>:event,"data":data}` for a gateway, from a carried broadcast.
pub(crate) fn event(codec: Codec, event_field: &str, carried: &Carried) -> Result<Message, BoxError> {
    match codec {
        Codec::Json => {
            let field = serde_json::to_string(event_field)?;
            let event = serde_json::to_string(&carried.event)?;
            Ok(Message::text(format!("{{{field}:{event},\"data\":{}}}", carried.data.get())))
        }
        Codec::MsgPack => {
            let data: serde_json::Value = serde_json::from_str(carried.data.get())?;
            let mut out = Vec::with_capacity(64);
            map_header(&mut out, 2);
            write_str(&mut out, event_field);
            write_str(&mut out, &carried.event);
            write_str(&mut out, "data");
            out.extend_from_slice(&rmp_serde::to_vec_named(&data)?);
            Ok(Message::binary(out))
        }
    }
}

/// A MessagePack map header for `len` entries; the envelope has at most three.
fn map_header(out: &mut Vec<u8>, len: u8) {
    out.push(0x80 | (len & 0x0f));
}

/// A MessagePack string.
fn write_str(out: &mut Vec<u8>, text: &str) {
    let len = text.len();
    if len < 32 {
        out.push(0xa0 | len as u8);
    } else if let Ok(len) = u8::try_from(len) {
        out.push(0xd9);
        out.push(len);
    } else if let Ok(len) = u16::try_from(len) {
        out.push(0xda);
        out.extend_from_slice(&len.to_be_bytes());
    } else {
        out.push(0xdb);
        out.extend_from_slice(&u32::try_from(len).unwrap_or(u32::MAX).to_be_bytes());
    }
    out.extend_from_slice(text.as_bytes());
}

/// An id, kept as JSON text, written as the MessagePack scalar it names.
fn write_id(out: &mut Vec<u8>, id: &MessageId) -> Result<(), BoxError> {
    let value: serde_json::Value = serde_json::from_str(id.as_str())?;
    out.extend_from_slice(&rmp_serde::to_vec(&value)?);
    Ok(())
}
