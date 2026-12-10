//! Structured error details, chosen to map one-to-one onto `google.rpc` error details, so gRPC
//! carries them natively and every other transport writes them as stable JSON.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::Duration;

use serde::ser::{Serialize, SerializeMap, Serializer};

/// A list of typed entries, written as the `details` member of an HTTP problem document and of
/// the WebSocket and RPC error envelope, and as `grpc-status-details-bin` on gRPC. Its `Serialize`
/// impl documents the JSON form. A [`CallError`](crate::CallError) carries one through
/// [`with_details`](crate::CallError::with_details), and every string in it is redacted as it is
/// sent.
///
/// ```
/// use std::collections::BTreeMap;
/// use std::time::Duration;
/// use ulo_transport::{CallError, Detail, Details, ErrorKind, FieldViolation};
///
/// let details = Details::new()
///     .with(Detail::FieldViolations(vec![FieldViolation::new("email", "not an email address")]))
///     .with(Detail::error_info("QUOTA", "billing.example", BTreeMap::new()))
///     .with(Detail::RetryAfter(Duration::from_millis(1500)));
/// let error = CallError::new(ErrorKind::TooManyRequests, "slow down").with_details(details);
///
/// assert_eq!(error.details().retry_after(), Some(Duration::from_millis(1500)));
/// let json = serde_json::to_value(error.details()).unwrap();
/// assert_eq!(json[2], serde_json::json!({ "type": "retry_after", "seconds": 2 }));
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Details(Vec<Detail>);

/// One structured detail. `#[non_exhaustive]`: a `match` outside this crate carries a wildcard
/// arm, and `ErrorInfo` is built through [`Detail::error_info`].
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub enum Detail {
    /// `google.rpc.BadRequest`.
    FieldViolations(Vec<FieldViolation>),
    /// `google.rpc.ErrorInfo`.
    #[non_exhaustive]
    ErrorInfo {
        /// A machine-readable cause, such as `QUOTA_EXCEEDED`.
        reason: String,
        /// The service or namespace `reason` belongs to, such as `billing.example.com`.
        domain: String,
        /// Further key-value context.
        metadata: BTreeMap<String, String>,
    },
    /// `google.rpc.RetryInfo`; HTTP writes the first one as `Retry-After` on a 429 or a 503, in
    /// whole seconds rounded up.
    RetryAfter(Duration),
    /// `google.rpc.Help`.
    Help(Vec<Link>),
    /// Anything else; gRPC carries it as a `google.protobuf.Value` packed in an `Any`.
    Json(serde_json::Value),
}

/// One field that failed validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldViolation {
    /// The field's path, as the request names it: `email`, `address.city`, `items[0]`.
    pub field: String,
    /// What the rule requires, written for the caller: `must be an email address`.
    pub description: String,
}

/// A link a `Help` detail points the caller to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// What the link is about.
    pub description: String,
    /// Where it points.
    pub url: String,
}

impl Details {
    /// No details.
    pub fn new() -> Self {
        Details::default()
    }

    /// Appends `detail` in place.
    pub fn push(&mut self, detail: Detail) -> &mut Self {
        self.0.push(detail);
        self
    }

    /// Appends `detail`, by value for chaining.
    pub fn with(mut self, detail: Detail) -> Self {
        self.0.push(detail);
        self
    }

    /// The entries in the order added.
    pub fn iter(&self) -> std::slice::Iter<'_, Detail> {
        self.0.iter()
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there are no entries.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The first `RetryAfter`, which HTTP writes as `Retry-After` on a 429 or a 503.
    pub fn retry_after(&self) -> Option<Duration> {
        self.0.iter().find_map(|detail| match detail {
            Detail::RetryAfter(after) => Some(*after),
            _ => None,
        })
    }
}

/// What [`Details::redacted`] passes each string through: borrowed back when it replaces nothing.
pub(crate) type Redact<'r> = &'r dyn for<'t> Fn(&'t str) -> Cow<'t, str>;

impl Details {
    /// A copy with every string `redact` changes replaced, map keys and JSON object keys included,
    /// or `None` when it changes none, which is checked before anything is copied.
    pub(crate) fn redacted(&self, redact: Redact<'_>) -> Option<Details> {
        let mut changed = false;
        for detail in &self.0 {
            detail.each_str(&mut |text| changed |= matches!(redact(text), Cow::Owned(_)));
        }
        changed.then(|| Details(self.0.iter().map(|detail| detail.redacted(redact)).collect()))
    }
}

impl Detail {
    /// `google.rpc.ErrorInfo`: a machine-readable `reason` within `domain`, with `metadata`.
    pub fn error_info(reason: impl Into<String>, domain: impl Into<String>, metadata: BTreeMap<String, String>) -> Self {
        Detail::ErrorInfo { reason: reason.into(), domain: domain.into(), metadata }
    }

    fn each_str(&self, f: &mut dyn FnMut(&str)) {
        match self {
            Detail::FieldViolations(violations) => violations.iter().for_each(|v| {
                f(&v.field);
                f(&v.description);
            }),
            Detail::ErrorInfo { reason, domain, metadata } => {
                f(reason);
                f(domain);
                metadata.iter().for_each(|(key, value)| {
                    f(key);
                    f(value);
                });
            }
            Detail::RetryAfter(_) => {}
            Detail::Help(links) => links.iter().for_each(|link| {
                f(&link.description);
                f(&link.url);
            }),
            Detail::Json(value) => json_strs(value, f),
        }
    }

    fn redacted(&self, redact: Redact<'_>) -> Detail {
        let text = |text: &str| redact(text).into_owned();
        match self {
            Detail::FieldViolations(violations) => {
                Detail::FieldViolations(violations.iter().map(|v| FieldViolation::new(text(&v.field), text(&v.description))).collect())
            }
            Detail::ErrorInfo { reason, domain, metadata } => Detail::ErrorInfo {
                reason: text(reason),
                domain: text(domain),
                metadata: metadata.iter().map(|(key, value)| (text(key), text(value))).collect(),
            },
            Detail::RetryAfter(after) => Detail::RetryAfter(*after),
            Detail::Help(links) => Detail::Help(links.iter().map(|link| Link::new(text(&link.description), text(&link.url))).collect()),
            Detail::Json(value) => Detail::Json(json_redacted(value, redact)),
        }
    }
}

fn json_strs(value: &serde_json::Value, f: &mut dyn FnMut(&str)) {
    match value {
        serde_json::Value::String(text) => f(text),
        serde_json::Value::Array(items) => items.iter().for_each(|item| json_strs(item, f)),
        serde_json::Value::Object(map) => map.iter().for_each(|(key, item)| {
            f(key);
            json_strs(item, f);
        }),
        _ => {}
    }
}

fn json_redacted(value: &serde_json::Value, redact: Redact<'_>) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => serde_json::Value::String(redact(text).into_owned()),
        serde_json::Value::Array(items) => serde_json::Value::Array(items.iter().map(|item| json_redacted(item, redact)).collect()),
        serde_json::Value::Object(map) => {
            serde_json::Value::Object(map.iter().map(|(key, item)| (redact(key).into_owned(), json_redacted(item, redact))).collect())
        }
        other => other.clone(),
    }
}

impl FromIterator<Detail> for Details {
    fn from_iter<I: IntoIterator<Item = Detail>>(iter: I) -> Self {
        Details(iter.into_iter().collect())
    }
}

impl<'a> IntoIterator for &'a Details {
    type Item = &'a Detail;
    type IntoIter = std::slice::Iter<'a, Detail>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl FieldViolation {
    /// A violation of `field`, described by `description`.
    pub fn new(field: impl Into<String>, description: impl Into<String>) -> Self {
        FieldViolation { field: field.into(), description: description.into() }
    }
}

impl Link {
    /// A link to `url`, described by `description`.
    pub fn new(description: impl Into<String>, url: impl Into<String>) -> Self {
        Link { description: description.into(), url: url.into() }
    }
}

/// The stable JSON form: an array of objects, each tagged by `"type"`, so a client matches on the
/// tag the way a gRPC client matches on the `Any`'s type URL. `field`, `description`, `reason`,
/// `domain`, `metadata`, `links` and `url` are the `google.rpc` messages' own field names:
///
/// ```json
/// [
///   { "type": "field_violations", "violations": [{ "field": "email", "description": "not an email address" }] },
///   { "type": "error_info", "reason": "QUOTA", "domain": "billing.example", "metadata": { "plan": "free" } },
///   { "type": "retry_after", "seconds": 30 },
///   { "type": "help", "links": [{ "description": "plans", "url": "https://example.com/plans" }] },
///   { "type": "json", "value": { "anything": true } }
/// ]
/// ```
///
/// `seconds` is whole, a fraction rounded up, so a client honouring it never retries early.
impl Serialize for Details {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(TaggedDetail))
    }
}

struct TaggedDetail<'a>(&'a Detail);

impl Serialize for TaggedDetail<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Detail::FieldViolations(violations) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "field_violations")?;
                map.serialize_entry("violations", &Violations(violations))?;
                map.end()
            }
            Detail::ErrorInfo { reason, domain, metadata } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("type", "error_info")?;
                map.serialize_entry("reason", reason)?;
                map.serialize_entry("domain", domain)?;
                map.serialize_entry("metadata", metadata)?;
                map.end()
            }
            Detail::RetryAfter(after) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "retry_after")?;
                map.serialize_entry("seconds", &whole_seconds(*after))?;
                map.end()
            }
            Detail::Help(links) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "help")?;
                map.serialize_entry("links", &Links(links))?;
                map.end()
            }
            Detail::Json(value) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "json")?;
                map.serialize_entry("value", value)?;
                map.end()
            }
        }
    }
}

fn whole_seconds(after: Duration) -> u64 {
    let rounded_up = u64::from(after.subsec_nanos() > 0);
    after.as_secs().saturating_add(rounded_up)
}

struct Violations<'a>(&'a [FieldViolation]);

impl Serialize for Violations<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|violation| {
            Pair { first: ("field", violation.field.as_str()), second: ("description", violation.description.as_str()) }
        }))
    }
}

struct Links<'a>(&'a [Link]);

impl Serialize for Links<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(
            self.0
                .iter()
                .map(|link| Pair { first: ("description", link.description.as_str()), second: ("url", link.url.as_str()) }),
        )
    }
}

/// An object of two string members, in the order given.
struct Pair<'a> {
    first: (&'static str, &'a str),
    second: (&'static str, &'a str),
}

impl Serialize for Pair<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry(self.first.0, self.first.1)?;
        map.serialize_entry(self.second.0, self.second.1)?;
        map.end()
    }
}
