//! The RPC extractors: [`Payload<T>`] and [`Inbound<T>`], each consuming the call's payload, a bare
//! `Bytes` read as `Payload<Bytes>` is, and `CallHeaders` (in `transport`).

use std::any::TypeId;
use std::error::Error;
use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_core::Stream;
use futures_core::stream::BoxStream;
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use ulo::CancelReason;
use ulo_transport::{DecodeFailure, ExtractError, FieldViolation, FromCall, ParamNotes, ParsedValue, Validate, decode_json};

use crate::codec::{CBOR_NULL, Codec};
use crate::frame::{Data, PayloadKind};
use crate::queue::{Cut, Overflow};
use crate::transport::{Body, Rpc, RpcCx};

/// The name an extraction failure gives the payload.
const PAYLOAD: &str = "payload";

/// The call's payload, `d`, decoded by the link's codec: `Payload<NewInvoice>`. `Payload<Bytes>`
/// is raw bytes, refused in `prepare` on a link reporting `binary: false`. A JSON payload that does
/// not fit `T` fails as `Mismatched`, answered `unprocessable` as HTTP answers such a body 422,
/// and one that is not JSON, or CBOR that does not decode as `T`, as `Malformed`, answered
/// `bad_request`.
#[derive(Clone, Debug)]
pub struct Payload<T>(pub T);

impl<T> Payload<T> {
    pub fn into_inner(self) -> T {
        self.0
    }
}

/// `Payload<Bytes>` notes [`PayloadKind::Binary`], which `prepare` refuses on a link that
/// carries no binary payload; any other `Payload<T>` notes nothing.
impl<T: DeserializeOwned + Send + 'static> FromCall<Rpc> for Payload<T> {
    const CONSUMES_BODY: bool = true;

    fn notes(notes: &mut ParamNotes) {
        if TypeId::of::<T>() == TypeId::of::<Bytes>() {
            notes.note(PayloadKind::Binary);
        }
    }

    async fn from_call(cx: &RpcCx) -> Result<Self, ExtractError> {
        let data = take_data(cx)?;
        decode(cx, &data).map(Payload)
    }
}

/// `Valid<Payload<T>>` checks the `T`.
impl<T: Validate> Validate for Payload<T> {
    fn validate(&self) -> Result<(), Vec<FieldViolation>> {
        self.0.validate()
    }
}

/// The payload as raw bytes, the same read and the same note as `Payload<Bytes>`.
impl FromCall<Rpc> for Bytes {
    const CONSUMES_BODY: bool = true;

    fn notes(notes: &mut ParamNotes) {
        notes.note(PayloadKind::Binary);
    }

    async fn from_call(cx: &RpcCx) -> Result<Self, ExtractError> {
        let data = take_data(cx)?;
        decode(cx, &data)
    }
}

/// A call's one `d`. A streamed request never reaches a handler reading it: the server answers
/// `open` on such a pattern `bad_request` before dispatch.
fn take_data(cx: &RpcCx) -> Result<Data, ExtractError> {
    match cx.take_body() {
        Some(Body::Data(data)) => Ok(data),
        Some(Body::Stream(_)) | None => Err(ExtractError::missing(PAYLOAD)),
    }
}

fn decode<T: DeserializeOwned>(cx: &RpcCx, data: &Data) -> Result<T, ExtractError> {
    decode_in(cx.codec(), data).map_err(|failure| failure.into_extract(PAYLOAD, cx.app()))
}

/// A payload decoded as `T` by `codec`. A JSON payload that fails reads as HTTP's `Json` reads a
/// body (`ulo_transport::decode_json`). CBOR's decode and parse are one step, and its failures are
/// `Malformed`, the message built as JSON's is, from the payload parsed again as a `ParsedValue`,
/// or naming the category alone when the payload does not parse as one; the decoder's own error
/// stays on the source.
fn decode_in<T: DeserializeOwned>(codec: Codec, data: &Data) -> Result<T, DecodeFailure> {
    match codec {
        Codec::Json => {
            let bytes: &[u8] = if data.is_empty() { b"null" } else { data.as_bytes() };
            decode_json(bytes)
        }
        Codec::Cbor => codec.decode(data).map_err(|raw| {
            let bytes: &[u8] = if data.is_empty() { &CBOR_NULL } else { data.as_bytes() };
            let parsed = (bytes.len() <= ParsedValue::DESCRIBED_UP_TO).then(|| ciborium::from_reader::<ParsedValue, _>(bytes).ok()).flatten();
            let message = match parsed.and_then(|parsed| parsed.misfit::<T>()) {
                Some(misfit) => misfit.to_string(),
                None => "it does not decode as the expected type".to_owned(),
            };
            DecodeFailure::malformed(raw, message)
        }),
    }
}

/// A streamed request's items, `in` frames until `in_end`, each decoded as `T`: a parameter of
/// this type makes the handler's shape a streamed request. An item that does not decode yields
/// `Err` and ends the stream. A request whose items overflow the server's `max_queued_items` ends
/// the same way, with [`ExtractError::Overflowed`], and one whose items overflow its
/// `max_queued_bytes` with [`ExtractError::OverflowedBytes`], the items not yet read dropped, on
/// whatever task reads it; the call is answered `unavailable` with the reason `overflow` whatever
/// the handler returns. An item over `max_queued_bytes` on its own ends the request with
/// [`ExtractError::TooLarge`] naming the bound, and the call is answered `bad_request` with the
/// reason `payload_too_large`, and so does an item the link refused for its size, the TCP link's
/// `max_frame`, `TooLarge` naming the link's bound. A request still being read on another task
/// when its call ends before `in_end` yields there the items that had arrived, then
/// [`ExtractError::Cancelled`] when the caller left, its `cancel` arriving or its link losing it,
/// and [`ExtractError::CallEnded`] when the server ended the call: its handler answered, its
/// deadline passed, the drain ended it, or a reply frame failed to send for a fault of the
/// server's own side, a broker publish among them.
pub struct Inbound<T> {
    pub(crate) items: BoxStream<'static, Result<T, ExtractError>>,
}

/// Notes a streamed request, which makes its handler's shape client-streaming or bidi.
impl<T: DeserializeOwned + Send + 'static> FromCall<Rpc> for Inbound<T> {
    const CONSUMES_BODY: bool = true;

    fn notes(notes: &mut ParamNotes) {
        notes.note(StreamedRequest);
    }

    async fn from_call(cx: &RpcCx) -> Result<Self, ExtractError> {
        let Some(Body::Stream(receiver)) = cx.take_body() else {
            return Err(ExtractError::missing(PAYLOAD));
        };
        let cx = cx.clone();
        let items = futures_util::stream::unfold(Some(receiver), move |receiver| {
            let cx = cx.clone();
            async move {
                let mut receiver = receiver?;
                let Some(data) = receiver.next().await else {
                    let failed = match receiver.halted_at() {
                        Some(Overflow::Items { limit }) => {
                            ExtractError::overflowed(PAYLOAD, u64::try_from(limit).unwrap_or(u64::MAX))
                        }
                        Some(Overflow::Bytes { limit, .. }) => ExtractError::overflowed_bytes(PAYLOAD, limit),
                        Some(Overflow::TooLarge { limit, .. }) => ExtractError::too_large(PAYLOAD, limit),
                        None => match receiver.cut_with_call() {
                            Some(Cut::Ended) => ExtractError::call_ended(PAYLOAD),
                            Some(Cut::Departed(reason)) => ExtractError::cancelled(PAYLOAD, cx.app().redact(Box::new(Departed(reason)))),
                            None => return None,
                        },
                    };
                    return Some((Err(failed), None));
                };
                match decode::<T>(&cx, &data) {
                    Ok(item) => Some((Ok(item), Some(receiver))),
                    Err(err) => Some((Err(err), None)),
                }
            }
        });
        Ok(Inbound { items: Box::pin(items) })
    }
}

/// What an `Inbound<T>` parameter notes.
pub(crate) struct StreamedRequest;

/// How the caller of a call whose streamed request was cut left: the source of the request's
/// `Cancelled`.
#[derive(Debug)]
struct Departed(CancelReason);

impl fmt::Display for Departed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            CancelReason::ClientCancelled => f.write_str("it sent `cancel`"),
            _ => f.write_str("the link lost it"),
        }
    }
}

impl Error for Departed {}

impl<T> Stream for Inbound<T> {
    type Item = Result<T, ExtractError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.items.as_mut().poll_next(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// Whether a payload `codec` fails to decode as `T` reads as a misfit.
    fn misfit<T: DeserializeOwned>(codec: Codec, bytes: &[u8]) -> bool {
        let data = Data::new(bytes.to_vec());
        decode_in::<T>(codec, &data).err().expect("the payload does not decode").is_mismatch()
    }

    /// Q34-38: HTTP's rule on the JSON codec, JSON that does not fit `T` a misfit, a map key that
    /// is not the number `T` asks for among them, and bytes that are not JSON not one; CBOR's
    /// failures never are. Planted break: `Syntax` read as a misfit whatever the bytes.
    #[test]
    fn a_json_payload_that_parses_and_does_not_fit_is_a_misfit() {
        assert!(misfit::<u32>(Codec::Json, b"\"four\""), "a string into a `u32`");
        assert!(misfit::<HashMap<u32, u32>>(Codec::Json, br#"{"a":1}"#), "a key that is not the number asked for");
        assert!(!misfit::<u32>(Codec::Json, b"nope"), "bytes that are not JSON");
        assert!(!misfit::<String>(Codec::Json, b"\"cut off"), "JSON cut off");
        assert!(!misfit::<u32>(Codec::Json, b"12 34"), "JSON with bytes after it");
        let mut cbor = Vec::new();
        ciborium::into_writer(&"four", &mut cbor).expect("CBOR encodes");
        assert!(!misfit::<u32>(Codec::Cbor, &cbor), "a CBOR string into a `u32`");
    }
}

#[cfg(test)]
mod checker_tests {
    use std::collections::HashMap;

    use super::*;

    /// HTTP's `decode_failure` predicate as `ulo-http` writes it, for the comparison.
    fn http_mismatch(bytes: &[u8], error: &serde_json::Error) -> bool {
        match error.classify() {
            serde_json::error::Category::Data => true,
            serde_json::error::Category::Syntax => std::str::from_utf8(bytes).is_ok() && serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_ok(),
            _ => false,
        }
    }

    fn row<T: DeserializeOwned>(what: &str, bytes: &[u8]) -> (String, bool, bool) {
        let data = Data::new(bytes.to_vec());
        let rpc = decode_in::<T>(Codec::Json, &data).err().expect("the payload does not decode").is_mismatch();
        let read: &[u8] = if bytes.is_empty() { b"null" } else { bytes };
        let http = http_mismatch(bytes, &serde_json::from_slice::<T>(read).err().expect("the payload does not decode"));
        (what.to_owned(), rpc, http)
    }

    /// The RPC JSON codec's classification against HTTP's `Json`, row by row.
    #[test]
    fn rpc_json_classification_against_http() {
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        let rows = vec![
            row::<u32>("a string into u32", b"\"four\""),
            row::<HashMap<u32, u32>>("a key not the number", br#"{"a":1}"#),
            row::<u32>("not JSON", b"nope"),
            row::<String>("cut off (EOF)", b"\"cut off"),
            row::<u32>("trailing bytes", b"12 34"),
            row::<String>("invalid UTF-8 in a string", b"\"\xff\""),
            row::<String>("a lone surrogate escape", br#""\ud800""#),
            row::<f64>("a number past f64", b"1e400"),
            row::<Vec<()>>("nesting past 128", deep.as_bytes()),
            row::<u32>("empty", b""),
            row::<u32>("whitespace only", b"   "),
            row::<(u32, u32)>("an array too short", b"[1]"),
        ];
        for (what, rpc, http) in &rows {
            eprintln!("{what:28} rpc Mismatched={rpc} http Mismatched={http}");
        }
        let differing: Vec<_> = rows.iter().filter(|(_, rpc, http)| rpc != http).map(|(what, ..)| what.as_str()).collect();
        assert!(differing.is_empty(), "the RPC JSON codec classifies these unlike HTTP's `Json`: {differing:?}");
    }
}
