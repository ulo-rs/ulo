//! The RPC extractors that consume the call's payload: [`Payload<T>`], [`Inbound<T>`] and a bare
//! `Bytes`, read as `Payload<Bytes>` is. `CallHeaders` and `RpcCx` implement `FromCall` beside
//! their own types.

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

/// The payload of a request or an event, decoded as `T` by the link's codec.
///
/// Use it for a call carrying one value; a streamed request is read with [`Inbound<T>`] instead.
/// A frame with no payload decodes as `null`, which `()` and `Option<U>` accept.
/// `Payload<Bytes>`, like a bare `Bytes` parameter, takes the raw bytes; it needs a link whose
/// codec is CBOR, and the server refuses the handler at startup on a JSON link. `Valid<Payload<T>>`
/// runs `T`'s [`Validate`] check after decoding and fails the call `unprocessable` with the field
/// violations.
///
/// ```
/// use ulo::{controller, handlers};
/// use ulo_rpc::Payload;
///
/// #[derive(serde::Deserialize)]
/// struct NewInvoice {
///     customer: String,
///     cents: u64,
/// }
///
/// #[controller]
/// struct Invoices;
///
/// #[handlers]
/// impl Invoices {
///     #[ulo_rpc::message("invoices.create")]
///     async fn create(&self, Payload(invoice): Payload<NewInvoice>) -> String {
///         format!("{} owes {}", invoice.customer, invoice.cents)
///     }
/// }
/// ```
///
/// # Errors
///
/// A payload that does not decode fails the call before the handler runs, with an
/// [`ExtractError`] the error handlers see:
///
/// - `Mismatched`, answered `unprocessable`, for JSON that parses and does not fit `T`, as HTTP
///   answers such a body 422;
/// - `Malformed`, answered `bad_request`, for bytes that are not JSON, and for CBOR that does not
///   decode as `T`.
#[derive(Clone, Debug)]
pub struct Payload<T>(pub T);

impl<T> Payload<T> {
    /// The decoded value.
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
/// or naming the category alone when the payload does not parse as one, or is past
/// `ParsedValue::DESCRIBED_UP_TO`, followed by the byte offset when `ciborium` reports one; the
/// decoder's own error stays on the source.
fn decode_in<T: DeserializeOwned>(codec: Codec, data: &Data) -> Result<T, DecodeFailure> {
    match codec {
        Codec::Json => {
            let bytes: &[u8] = if data.is_empty() { b"null" } else { data.as_bytes() };
            decode_json(bytes)
        }
        Codec::Cbor => {
            let bytes: &[u8] = if data.is_empty() { &CBOR_NULL } else { data.as_bytes() };
            ciborium::from_reader::<T, _>(bytes).map_err(|raw| {
                let parsed = (bytes.len() <= ParsedValue::DESCRIBED_UP_TO).then(|| ciborium::from_reader::<ParsedValue, _>(bytes).ok()).flatten();
                let message = match parsed.and_then(|parsed| parsed.misfit::<T>()) {
                    Some(misfit) => misfit.to_string(),
                    None => cbor_category(&raw),
                };
                DecodeFailure::malformed(Box::new(raw), message)
            })
        }
    }
}

/// The category of a CBOR failure no `Misfit` describes, with the byte offset `ciborium` carries:
/// on a syntax error, at the header it refused or at the start of a text whose UTF-8 does not
/// decode, and on the two semantic errors it raises at an item, a value where a `bool` is read and
/// an item where an enum's tag is read. Every other semantic error carries none: a wrong type
/// anywhere else, which `ciborium` reports through serde's `invalid_type`, a missing field and a
/// type's own refusal, all three raised through `custom`; nor do a read that ended early and
/// nesting past `ciborium`'s limit. The offset counts the payload as the server holds it, from
/// its first byte, and a link that carries the frame whole holds `d` re-encoded, so a payload
/// written in a longer form than CBOR's shortest is counted in the shortest. The offset is a
/// count, never a byte of the payload, and the error's own text, which may quote one, is not
/// read.
fn cbor_category(raw: &ciborium::de::Error<std::io::Error>) -> String {
    use ciborium::de::Error;
    match raw {
        Error::Syntax(offset) | Error::Semantic(Some(offset), _) => format!("{CBOR_CATEGORY} at byte {offset}"),
        Error::Semantic(None, _) | Error::Io(_) | Error::RecursionLimitExceeded => CBOR_CATEGORY.to_owned(),
    }
}

const CBOR_CATEGORY: &str = "it does not decode as the expected type";

/// A streamed request's items, each decoded as `T`: a parameter of this type makes the handler's
/// call shape client-streaming, or bidirectional when the handler also returns a stream. A client
/// sends one with [`RpcClient::send_stream`](crate::RpcClient::send_stream) or
/// [`RpcClient::duplex`](crate::RpcClient::duplex).
///
/// It is a [`Stream`] of `Result<T, ExtractError>` that ends once the caller sends `in_end`. The
/// items wait in a queue bounded by the server's
/// [`max_queued_items`](crate::Server::max_queued_items) and
/// [`max_queued_bytes`](crate::Server::max_queued_bytes) until the handler reads them, on its own
/// task or another. `Inbound<Bytes>` takes each item's raw bytes, on a CBOR link only.
///
/// ```
/// use futures_util::StreamExt;
/// use ulo::{controller, handlers};
/// use ulo_rpc::{ExtractError, Inbound};
///
/// #[derive(serde::Deserialize)]
/// struct Row {
///     cents: u64,
/// }
///
/// #[controller]
/// struct Imports;
///
/// #[handlers]
/// impl Imports {
///     #[ulo_rpc::message("rows.import")]
///     async fn import(&self, mut rows: Inbound<Row>) -> Result<u64, ExtractError> {
///         let mut total = 0;
///         while let Some(row) = rows.next().await {
///             total += row?.cents;
///         }
///         Ok(total)
///     }
/// }
/// ```
///
/// # Errors
///
/// A failure yields one `Err` item and ends the stream:
///
/// - an item that does not decode as `T`: `Mismatched` or `Malformed`, as [`Payload`] reports them;
/// - an item arriving with `max_queued_items` items waiting: [`ExtractError::Overflowed`]; one that
///   would take the bytes waiting past `max_queued_bytes`: [`ExtractError::OverflowedBytes`]. The
///   unread items are dropped, and the call is answered `unavailable` with the reason `overflow`
///   whatever the handler returns;
/// - an item over `max_queued_bytes` on its own, or one the link refused for its size, such as the
///   TCP link's `max_frame`: [`ExtractError::TooLarge`] naming that bound, and the call is answered
///   `bad_request` with the reason `payload_too_large`;
/// - the call ending before `in_end` while another task still reads the stream: that task reads
///   the items that had arrived, then [`ExtractError::Cancelled`] when the caller left (its
///   `cancel` arrived or its link lost it), or [`ExtractError::CallEnded`] when the server ended the
///   call (its handler answered, its deadline passed, the drain ended it, or a reply frame failed
///   to send through a fault on the server's side).
pub struct Inbound<T> {
    pub(crate) items: BoxStream<'static, Result<T, ExtractError>>,
}

/// Notes a streamed request, which makes its handler's shape client-streaming or bidi, and
/// `Inbound<Bytes>` notes [`PayloadKind::Binary`] as `Payload<Bytes>` does, so a JSON link refuses
/// it when the server prepares.
impl<T: DeserializeOwned + Send + 'static> FromCall<Rpc> for Inbound<T> {
    const CONSUMES_BODY: bool = true;

    fn notes(notes: &mut ParamNotes) {
        notes.note(StreamedRequest);
        if TypeId::of::<T>() == TypeId::of::<Bytes>() {
            notes.note(PayloadKind::Binary);
        }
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

    /// HTTP's rule on the JSON codec, JSON that does not fit `T` a misfit, a map key that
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

    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)]
    struct Flag {
        ok: bool,
    }

    /// `{"pad": "xxx..", "ok": <ok>}` as CBOR, the pad pushing the payload past the described bound.
    fn padded(pad: usize, ok: &[u8]) -> Vec<u8> {
        let mut cbor = vec![0xa2, 0x63];
        cbor.extend_from_slice(b"pad");
        cbor.push(0x7a);
        cbor.extend_from_slice(&u32::try_from(pad).expect("a pad that fits").to_be_bytes());
        cbor.extend(std::iter::repeat_n(b'x', pad));
        cbor.extend_from_slice(&[0x62]);
        cbor.extend_from_slice(b"ok");
        cbor.extend_from_slice(ok);
        cbor
    }

    fn cbor_message<T: DeserializeOwned>(bytes: Vec<u8>) -> String {
        let data = Data::new(bytes);
        decode_in::<T>(Codec::Cbor, &data).err().expect("the payload does not decode").message().to_owned()
    }

    /// Past the described bound a CBOR failure is not parsed again, and names the byte offset
    /// `ciborium` reports. Planted break: the offset dropped from the message.
    #[test]
    fn a_cbor_failure_past_the_described_bound_carries_the_offset() {
        let pad = ParsedValue::DESCRIBED_UP_TO;
        // A header CBOR does not define (0x1c): a syntax error at the byte it stopped on.
        let syntax = padded(pad, &[0x1c]);
        assert!(syntax.len() > ParsedValue::DESCRIBED_UP_TO);
        let at = syntax.len() - 1;
        assert_eq!(cbor_message::<Flag>(syntax), format!("it does not decode as the expected type at byte {at}"));

        // A type refused at an item: a semantic error at the item's start.
        let wrong = padded(pad, &[0x01]);
        let at = wrong.len() - 1;
        assert_eq!(cbor_message::<Flag>(wrong), format!("it does not decode as the expected type at byte {at}"));
    }

    /// Under the bound a payload that does not parse as a `ParsedValue` names the offset too.
    /// Planted break: the offset kept for a payload past the bound alone.
    #[test]
    fn a_cbor_payload_under_the_bound_that_does_not_parse_carries_the_offset() {
        assert_eq!(cbor_message::<(u32, u32)>(vec![0x82, 0x01, 0x1c]), "it does not decode as the expected type at byte 2");
    }

    /// A failure `ciborium` reports without an offset names the category alone: a wrong type it
    /// reports through serde's `invalid_type`, which reaches `custom`, past the bound, and a read
    /// that ends early. Planted break: an offset invented for them.
    #[test]
    fn a_cbor_failure_without_an_offset_names_the_category_alone() {
        #[derive(Debug, serde::Deserialize)]
        #[allow(dead_code)]
        struct Aged {
            age: u32,
        }
        let mut long = vec![0xa2, 0x63];
        long.extend_from_slice(b"pad");
        long.push(0x7a);
        long.extend_from_slice(&u32::try_from(ParsedValue::DESCRIBED_UP_TO).expect("a pad that fits").to_be_bytes());
        long.extend(std::iter::repeat_n(b'x', ParsedValue::DESCRIBED_UP_TO));
        long.extend_from_slice(&[0x63]);
        long.extend_from_slice(b"age");
        long.extend_from_slice(&[0x63]);
        long.extend_from_slice(b"old");
        assert_eq!(cbor_message::<Aged>(long), "it does not decode as the expected type");

        let mut cut = vec![0x78, 0x40];
        cut.extend_from_slice(b"planted");
        assert_eq!(cbor_message::<String>(cut), "it does not decode as the expected type");
    }

    /// The text `ciborium` carries on a semantic error, which a type's own `Deserialize` writes
    /// and may quote the input in, is not in the message. Planted break: that text printed.
    #[test]
    fn a_cbor_failure_message_holds_no_text_of_the_input() {
        struct Quoting;

        impl<'de> serde::Deserialize<'de> for Quoting {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                Err(serde::de::Error::custom(format!("refused {text}")))
            }
        }

        let mut cbor = Vec::new();
        let text = format!("hunter2-planted{}", "x".repeat(ParsedValue::DESCRIBED_UP_TO));
        ciborium::into_writer(&text, &mut cbor).expect("CBOR encodes");
        let message = cbor_message::<Quoting>(cbor);
        assert!(!message.contains("planted"), "{message}");
        assert_eq!(message, "it does not decode as the expected type");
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
