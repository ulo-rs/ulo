//! The codecs a link's frames travel in: JSON by default, readable from any client, and CBOR
//! through `ciborium`, which carries raw bytes.
//!
//! A frame is a map keyed by the one-letter names of the grammar, `t` first. `d` is spliced in as
//! the payload item it already is: raw JSON text on a JSON link, a CBOR item on a CBOR link. `h`
//! is a map written in order, a repeated name written once per value, and read back the same way.
//! An empty payload is written as no `d` and read back from a missing or `null` `d`.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::time::Duration;

use bytes::Bytes;
use serde::de::{self, DeserializeOwned, MapAccess, Visitor};
use serde::ser::{Error as _, SerializeMap, Serializer};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use ulo::BoxError;
use ulo_transport::{Detail, Details, ErrorKind, FieldViolation, Link};

use crate::frame::{Data, ErrorBody, Frame};
use crate::link::{Capabilities, FrameUnencodable};
use crate::transport::CallHeaders;

/// The encoding of a link's frames and payloads, chosen on the link's builder (the TCP link's
/// `.codec(Codec::Cbor)`): JSON unless set. A link declares it through [`Capabilities::codec`],
/// and the server and the client both read it from there.
///
/// Choose CBOR to carry raw bytes, a [`Bytes`] payload or reply; on a JSON link the server refuses
/// such a handler at startup and the client refuses such a call before any I/O. Both sides of a
/// link must use the same codec.
///
/// A link implementation encodes and decodes whole frames with [`encode_frame`](Self::encode_frame)
/// and [`decode_frame`](Self::decode_frame); [`encode`](Self::encode) and [`decode`](Self::decode)
/// work on one payload.
///
/// ```
/// use ulo_rpc::Codec;
///
/// let data = Codec::Cbor.encode(&("sku-1", 3u32)).expect("a tuple encodes");
/// let back: (String, u32) = Codec::Cbor.decode(&data).expect("it decodes as written");
/// assert_eq!(back, ("sku-1".to_owned(), 3));
/// ```
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Codec {
    /// JSON text. `Bytes` would travel only as an array of numbers, so a binary payload is refused.
    #[default]
    Json,
    /// CBOR through `ciborium`, which carries `Bytes` as a byte string.
    Cbor,
}

/// CBOR's `null`, which an empty payload decodes as.
pub(crate) const CBOR_NULL: [u8; 1] = [0xf6];

impl Codec {
    /// Whether the codec carries raw bytes.
    pub fn binary(self) -> bool {
        matches!(self, Codec::Cbor)
    }

    /// The codec a link's capabilities report. The set is closed, so `binary` names it: a link
    /// carrying raw bytes speaks CBOR and one that does not speaks JSON.
    pub(crate) fn of(capabilities: &Capabilities) -> Codec {
        if capabilities.binary { Codec::Cbor } else { Codec::Json }
    }

    /// One whole frame, as TCP, UDP and Redis carry it and every reply lane does. A frame whose
    /// `d` is not an item of this codec, JSON bytes on a CBOR link or bytes that are no JSON on a
    /// JSON link, fails with [`FrameUnencodable`], and so does [`Frame::InTooLarge`], which no wire
    /// carries.
    pub fn encode_frame(self, frame: &Frame) -> Result<Bytes, FrameUnencodable> {
        self.write_frame(frame).map_err(|source| FrameUnencodable::new(self, source))
    }

    fn write_frame(self, frame: &Frame) -> Result<Bytes, BoxError> {
        let mut out = Vec::new();
        match self {
            Codec::Json => {
                let d = match frame_data(frame) {
                    Some(data) if !data.is_empty() => Some(RawValue::from_string(String::from_utf8(data.0.to_vec())?)?),
                    _ => None,
                };
                serde_json::to_writer(&mut out, &Wire { frame, d: d.as_deref() })?;
            }
            Codec::Cbor => {
                let d = match frame_data(frame) {
                    Some(data) if !data.is_empty() => Some(ciborium::from_reader::<ciborium::Value, _>(data.as_bytes())?),
                    _ => None,
                };
                ciborium::into_writer(&Wire { frame, d: d.as_ref() }, &mut out)?;
            }
        }
        Ok(Bytes::from(out))
    }

    /// One whole frame, as TCP, UDP and Redis carry it and every reply lane does. Members the
    /// grammar does not name are ignored.
    ///
    /// # Errors
    ///
    /// A frame that does not decode, or whose `t` names no frame kind, or that lacks a member its
    /// kind requires, fails with an error naming where it broke and never a value the peer wrote:
    /// a link logs it, and the decoder's own text would quote the frame, its headers among it.
    pub fn decode_frame(self, bytes: &[u8]) -> Result<Frame, BoxError> {
        match self {
            Codec::Json => {
                let wire: WireIn<Box<RawValue>> = serde_json::from_slice(bytes).map_err(FrameUndecodable::json)?;
                wire.into_frame(|raw| Ok(Data(Bytes::copy_from_slice(raw.get().as_bytes()))))
            }
            Codec::Cbor => {
                let wire: WireIn<ciborium::Value> = ciborium::from_reader(bytes).map_err(FrameUndecodable::cbor)?;
                wire.into_frame(|value| {
                    let mut out = Vec::new();
                    ciborium::into_writer(&value, &mut out)?;
                    Ok(Data(Bytes::from(out)))
                })
            }
        }
    }

    /// A payload: `value` encoded as a frame's `d`.
    ///
    /// # Errors
    ///
    /// The serializer's error when `value` does not serialize, such as a map whose keys are not
    /// strings on JSON. On JSON, raw bytes serialize as an array of numbers and are not refused
    /// here.
    pub fn encode<T: Serialize + ?Sized>(self, value: &T) -> Result<Data, BoxError> {
        self.encode_checked(value).map(|(data, _)| data)
    }

    /// A payload decoded as `T`. An empty payload decodes as `null`.
    ///
    /// # Errors
    ///
    /// The deserializer's error when `data` is not this codec's encoding or does not fit `T`. Its
    /// text may quote the payload.
    pub fn decode<T: DeserializeOwned>(self, data: &Data) -> Result<T, BoxError> {
        match self {
            Codec::Json => {
                let bytes: &[u8] = if data.is_empty() { b"null" } else { data.as_bytes() };
                Ok(serde_json::from_slice(bytes)?)
            }
            Codec::Cbor => {
                let bytes: &[u8] = if data.is_empty() { &CBOR_NULL } else { data.as_bytes() };
                Ok(ciborium::from_reader(bytes)?)
            }
        }
    }

    /// [`encode`](Self::encode), answering too whether the value wrote raw bytes, which a JSON link
    /// carries only as an array of numbers: the client refuses such a payload before any I/O.
    pub(crate) fn encode_checked<T: Serialize + ?Sized>(self, value: &T) -> Result<(Data, bool), BoxError> {
        let mut out = Vec::new();
        let mut wrote_bytes = false;
        match self {
            Codec::Json => {
                let mut serializer = serde_json::Serializer::with_formatter(&mut out, Detecting { wrote_bytes: &mut wrote_bytes });
                value.serialize(&mut serializer)?;
            }
            Codec::Cbor => ciborium::into_writer(value, &mut out)?,
        }
        Ok((Data(Bytes::from(out)), wrote_bytes))
    }
}

/// serde_json's compact output, noting whether anything serialized raw bytes.
struct Detecting<'a> {
    wrote_bytes: &'a mut bool,
}

impl serde_json::ser::Formatter for Detecting<'_> {
    fn write_byte_array<W>(&mut self, writer: &mut W, value: &[u8]) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        *self.wrote_bytes = true;
        serde_json::ser::CompactFormatter.write_byte_array(writer, value)
    }
}

fn frame_data(frame: &Frame) -> Option<&Data> {
    match frame {
        Frame::Req { data, .. } | Frame::Evt { data, .. } | Frame::Res { data, .. } | Frame::Item { data, .. } | Frame::In { data, .. } => {
            Some(data)
        }
        _ => None,
    }
}

/// A frame as written, `d` already in the codec's own item type.
struct Wire<'a, D: ?Sized> {
    frame: &'a Frame,
    d: Option<&'a D>,
}

impl<D: Serialize + ?Sized> Serialize for Wire<'_, D> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let d = usize::from(self.d.is_some());
        let len = 1 + match self.frame {
            Frame::Req { .. } | Frame::Open { .. } => 3 + d,
            Frame::Evt { .. } => 2 + d,
            Frame::Res { .. } | Frame::Item { .. } | Frame::In { .. } => 1 + d,
            Frame::Err { .. } | Frame::Credit { .. } => 2,
            Frame::End { .. } | Frame::InEnd { .. } | Frame::Cancel { .. } => 1,
            Frame::Goaway => 0,
            Frame::InTooLarge { .. } => return Err(S::Error::custom("`in_too_large` is the link's own signal to the server, not a frame of the wire")),
        };
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("t", self.frame.kind())?;
        match self.frame {
            Frame::Req { id, pattern, headers, .. } => {
                map.serialize_entry("id", id)?;
                map.serialize_entry("p", pattern)?;
                map.serialize_entry("h", &HeadersOut(headers))?;
            }
            Frame::Evt { pattern, headers, .. } => {
                map.serialize_entry("p", pattern)?;
                map.serialize_entry("h", &HeadersOut(headers))?;
            }
            Frame::Open { id, pattern, headers } => {
                map.serialize_entry("id", id)?;
                map.serialize_entry("p", pattern)?;
                map.serialize_entry("h", &HeadersOut(headers))?;
            }
            Frame::Res { id, .. } | Frame::Item { id, .. } | Frame::In { id, .. } => map.serialize_entry("id", id)?,
            Frame::Err { id, error } => {
                map.serialize_entry("id", id)?;
                map.serialize_entry("e", &ErrorOut(error))?;
            }
            Frame::Credit { id, n } => {
                map.serialize_entry("id", id)?;
                map.serialize_entry("n", n)?;
            }
            Frame::End { id } | Frame::InEnd { id } | Frame::Cancel { id } => map.serialize_entry("id", id)?,
            Frame::Goaway | Frame::InTooLarge { .. } => {}
        }
        if let Some(d) = self.d {
            map.serialize_entry("d", d)?;
        }
        map.end()
    }
}

struct HeadersOut<'a>(&'a CallHeaders);

impl Serialize for HeadersOut<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, value) in self.0.iter() {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

struct ErrorOut<'a>(&'a ErrorBody);

impl Serialize for ErrorOut<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("kind", self.0.kind.as_str())?;
        map.serialize_entry("message", &self.0.message)?;
        map.serialize_entry("details", &self.0.details)?;
        map.end()
    }
}

/// A frame as read. Unknown members are ignored, so a later grammar may add one.
#[derive(Deserialize)]
#[serde(bound(deserialize = "D: Deserialize<'de>"))]
struct WireIn<D> {
    t: String,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    p: Option<String>,
    #[serde(default)]
    h: Option<HeadersIn>,
    #[serde(default = "Option::default")]
    d: Option<D>,
    #[serde(default)]
    e: Option<ErrorIn>,
    #[serde(default)]
    n: Option<u64>,
}

impl<D> WireIn<D> {
    fn into_frame(self, data: impl Fn(D) -> Result<Data, BoxError>) -> Result<Frame, BoxError> {
        let WireIn { t, id, p, h, d, e, n } = self;
        let kind = t.as_str();
        let id = || id.ok_or_else(|| missing(kind, "id"));
        let pattern = || p.clone().ok_or_else(|| missing(kind, "p"));
        let headers = || CallHeaders { entries: h.clone().map(|h| h.0).unwrap_or_default() };
        let data = || -> Result<Data, BoxError> {
            match d {
                Some(d) => data(d),
                None => Ok(Data::default()),
            }
        };
        Ok(match kind {
            "req" => Frame::Req { id: id()?, pattern: pattern()?, headers: headers(), data: data()? },
            "evt" => Frame::Evt { pattern: pattern()?, headers: headers(), data: data()? },
            "res" => Frame::Res { id: id()?, data: data()? },
            "err" => {
                let id = id()?;
                let error = e.ok_or_else(|| missing(kind, "e"))?;
                Frame::Err { id, error: error.into_body() }
            }
            "item" => Frame::Item { id: id()?, data: data()? },
            "end" => Frame::End { id: id()? },
            "open" => Frame::Open { id: id()?, pattern: pattern()?, headers: headers() },
            "in" => Frame::In { id: id()?, data: data()? },
            "in_end" => Frame::InEnd { id: id()? },
            "cancel" => Frame::Cancel { id: id()? },
            "credit" => Frame::Credit { id: id()?, n: n.ok_or_else(|| missing(kind, "n"))? },
            "goaway" => Frame::Goaway,
            _ => return Err("the frame's `t` names no frame kind".into()),
        })
    }
}

fn missing(kind: &str, field: &str) -> BoxError {
    format!("a `{kind}` frame lacks `{field}`").into()
}

/// A frame the codec did not decode, by the decoder's category and position alone: a field of the
/// wrong type is reported as the grammar's, never as the value written in it.
#[derive(Debug)]
struct FrameUndecodable(String);

impl FrameUndecodable {
    fn json(error: serde_json::Error) -> BoxError {
        use serde_json::error::Category;
        let at = format!("at line {} column {}", error.line(), error.column());
        Box::new(FrameUndecodable(match error.classify() {
            Category::Syntax => format!("the frame is not valid JSON, {at}"),
            Category::Eof => format!("the frame ends early, {at}"),
            Category::Data => format!("the frame's members are not the grammar's, {at}"),
            Category::Io => "the frame could not be read".to_owned(),
        }))
    }

    fn cbor(error: ciborium::de::Error<io::Error>) -> BoxError {
        use ciborium::de::Error;
        Box::new(FrameUndecodable(match error {
            Error::Syntax(offset) => format!("the frame is not valid CBOR, at byte {offset}"),
            Error::Semantic(Some(offset), _) => format!("the frame's members are not the grammar's, at byte {offset}"),
            Error::Semantic(None, _) => "the frame's members are not the grammar's".to_owned(),
            Error::RecursionLimitExceeded => "the frame is nested past the decoder's limit".to_owned(),
            Error::Io(_) => "the frame could not be read".to_owned(),
        }))
    }
}

impl fmt::Display for FrameUndecodable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FrameUndecodable {}

/// `h` in order, a repeated name kept once per value.
#[derive(Clone)]
struct HeadersIn(Vec<(String, String)>);

impl<'de> Deserialize<'de> for HeadersIn {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries;

        impl<'de> Visitor<'de> for Entries {
            type Value = HeadersIn;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of header names to text values")
            }

            fn visit_unit<E: de::Error>(self) -> Result<HeadersIn, E> {
                Ok(HeadersIn(Vec::new()))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<HeadersIn, A::Error> {
                let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some((name, value)) = map.next_entry::<String, String>()? {
                    entries.push((name, value));
                }
                Ok(HeadersIn(entries))
            }
        }

        deserializer.deserialize_any(Entries)
    }
}

#[derive(Deserialize)]
struct ErrorIn {
    kind: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    details: serde_json::Value,
}

impl ErrorIn {
    fn into_body(self) -> ErrorBody {
        ErrorBody::new(kind_from_wire(&self.kind), self.message, details_from(self.details))
    }
}

/// The inverse of `ErrorKind::as_str`; a name this version does not know is `Internal`.
pub(crate) fn kind_from_wire(kind: &str) -> ErrorKind {
    match kind {
        "bad_request" => ErrorKind::BadRequest,
        "unauthorized" => ErrorKind::Unauthorized,
        "forbidden" => ErrorKind::Forbidden,
        "not_found" => ErrorKind::NotFound,
        "conflict" => ErrorKind::Conflict,
        "unprocessable" => ErrorKind::Unprocessable,
        "too_many_requests" => ErrorKind::TooManyRequests,
        "timeout" => ErrorKind::Timeout,
        "unavailable" => ErrorKind::Unavailable,
        "unimplemented" => ErrorKind::Unimplemented,
        "cancelled" => ErrorKind::Cancelled,
        _ => ErrorKind::Internal,
    }
}

/// `Details`' stable JSON form read back: each entry by its `"type"` tag, an entry with a tag
/// this version does not know kept whole as `Detail::Json`.
fn details_from(value: serde_json::Value) -> Details {
    let serde_json::Value::Array(entries) = value else {
        return Details::new();
    };
    entries.into_iter().map(detail_from).collect()
}

fn detail_from(entry: serde_json::Value) -> Detail {
    let text = |value: &serde_json::Value, key: &str| value.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
    let list = |value: &serde_json::Value, key: &str| value.get(key).and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
    match entry.get("type").and_then(serde_json::Value::as_str) {
        Some("field_violations") => Detail::FieldViolations(
            list(&entry, "violations").iter().map(|v| FieldViolation::new(text(v, "field"), text(v, "description"))).collect(),
        ),
        Some("error_info") => {
            let metadata: BTreeMap<String, String> = entry
                .get("metadata")
                .and_then(serde_json::Value::as_object)
                .map(|object| object.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect())
                .unwrap_or_default();
            Detail::error_info(text(&entry, "reason"), text(&entry, "domain"), metadata)
        }
        Some("retry_after") => {
            Detail::RetryAfter(Duration::from_secs(entry.get("seconds").and_then(serde_json::Value::as_u64).unwrap_or(0)))
        }
        Some("help") => Detail::Help(list(&entry, "links").iter().map(|l| Link::new(text(l, "description"), text(l, "url"))).collect()),
        Some("json") => Detail::Json(entry.get("value").cloned().unwrap_or(serde_json::Value::Null)),
        _ => Detail::Json(entry),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame that does not decode is reported without a value the peer wrote: a header of the
    /// wrong type, an unknown kind, a member of the wrong type on CBOR. Planted breaks: the
    /// decoder's error passed through with `?`; the kind quoted.
    #[test]
    fn a_frame_that_does_not_decode_quotes_none_of_it() {
        let refused = |codec: Codec, bytes: &[u8]| codec.decode_frame(bytes).expect_err("the frame does not decode").to_string();
        let header = br#"{"t":"req","id":1,"p":"a","h":"Bearer hunter2-planted"}"#;
        assert_eq!(refused(Codec::Json, header), "the frame's members are not the grammar's, at line 1 column 54");
        assert_eq!(refused(Codec::Json, br#"{"t":"hunter2-planted"}"#), "the frame's `t` names no frame kind");
        assert_eq!(refused(Codec::Json, br#"{"t": hunter2-planted}"#), "the frame is not valid JSON, at line 1 column 7");
        let mut cbor = Vec::new();
        ciborium::into_writer(&serde_json::json!({ "t": "req", "id": "hunter2-planted" }), &mut cbor).expect("CBOR encodes");
        let text = refused(Codec::Cbor, &cbor);
        assert!(text.starts_with("the frame's members are not the grammar's") && !text.contains("planted"), "{text}");
    }

    /// Every kind's wire name reads back as that kind, `cancelled` included, and a name this
    /// version does not know as `internal`. Planted break: `cancelled` left out of the table.
    #[test]
    fn every_kind_reads_back_from_its_wire_name() {
        let kinds = [
            ErrorKind::BadRequest,
            ErrorKind::Unauthorized,
            ErrorKind::Forbidden,
            ErrorKind::NotFound,
            ErrorKind::Conflict,
            ErrorKind::Unprocessable,
            ErrorKind::TooManyRequests,
            ErrorKind::Timeout,
            ErrorKind::Unavailable,
            ErrorKind::Unimplemented,
            ErrorKind::Internal,
            ErrorKind::Cancelled,
        ];
        for kind in kinds {
            assert_eq!(kind_from_wire(kind.as_str()), kind, "{kind:?}");
        }
        assert_eq!(kind_from_wire("caller_left"), ErrorKind::Internal);
    }

    /// One frame of every kind, each carrying every field its kind has, headers on the three that
    /// carry them and a payload on the five that carry one.
    fn every_kind(codec: Codec) -> Vec<Frame> {
        let mut headers = CallHeaders::new();
        headers.insert("deadline-ms", "250");
        headers.insert("x-mark", "one");
        let data = codec.encode(&("payload", 7u32)).expect("a tuple encodes in every codec");
        let error = ErrorBody::new(ErrorKind::Timeout, "the call timed out", Details::new());
        vec![
            Frame::Req { id: 1, pattern: "a.req".to_owned(), headers: headers.clone(), data: data.clone() },
            Frame::Evt { pattern: "a.evt".to_owned(), headers: headers.clone(), data: data.clone() },
            Frame::Res { id: 2, data: data.clone() },
            Frame::Err { id: 3, error },
            Frame::Item { id: 4, data: data.clone() },
            Frame::End { id: 5 },
            Frame::Open { id: 6, pattern: "a.open".to_owned(), headers },
            Frame::In { id: 7, data },
            Frame::InEnd { id: 8 },
            Frame::Cancel { id: 9 },
            Frame::Credit { id: 10, n: 11 },
            Frame::Goaway,
        ]
    }

    /// Every frame kind reads back as it was written, in both codecs: CBOR writes a map's length
    /// before its entries, so a kind whose length miscounts its entries reads back without the
    /// ones past the count.
    #[test]
    fn every_frame_kind_reads_back_as_written_in_both_codecs() {
        let mut failures = Vec::new();
        for codec in [Codec::Json, Codec::Cbor] {
            for frame in every_kind(codec) {
                let read = codec.encode_frame(&frame).map_err(|error| error.to_string()).and_then(|bytes| codec.decode_frame(&bytes).map_err(|error| error.to_string()));
                if read.as_ref() != Ok(&frame) {
                    failures.push(format!("{codec:?} `{}`: wrote {frame:?}, read {read:?}", frame.kind()));
                }
            }
        }
        assert!(failures.is_empty(), "frames that did not read back as written:\n{}", failures.join("\n"));
    }

    /// A link's `in_too_large` never reaches a wire: both codecs refuse to write it.
    #[test]
    fn no_codec_writes_a_link_s_in_too_large() {
        for codec in [Codec::Json, Codec::Cbor] {
            assert!(codec.encode_frame(&Frame::in_too_large(1, 2, 1)).is_err(), "{codec:?} wrote `in_too_large`");
        }
    }
}
