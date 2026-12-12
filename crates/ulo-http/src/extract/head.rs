use std::fmt;
use std::ops::Deref;

use http::HeaderMap;
use ulo_transport::{ExtractError, FromCall};

use crate::cx::HttpCx;
use crate::transport::Http;

const LAST_EVENT_ID: &str = "last-event-id";

/// One typed header from the `headers` crate: `Header<headers::Authorization<Bearer>>`. Reads no
/// body, so it sits anywhere in the signature beside a body extractor; it runs where its parameter
/// sits, after every guard, and reads the headers as the pre-dispatch stage left them.
///
/// Absent is `ExtractError::Missing` (400) naming the header, so `Option<Header<H>>` is `None`
/// then; present and unparsable is `Malformed` (400). Every line of the header is handed to
/// `H::decode`. `Debug` prints the header's name and no value.
///
/// ```
/// # use ulo::{controller, handlers};
/// use ulo_http::Header;
/// use ulo_http::headers::UserAgent;
/// # #[controller]
/// # struct Agents;
///
/// #[handlers]
/// impl Agents {
///     #[ulo_http::get("/agent")]
///     fn agent(&self, agent: Option<Header<UserAgent>>) -> String {
///         agent.map_or_else(|| "unknown".to_owned(), |Header(agent)| agent.as_str().to_owned())
///     }
/// }
/// # fn main() {}
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Header<H>(pub H);

/// The header's name only: `Authorization` and `Cookie` print their credentials through their own
/// `Debug`, and `{:?}` of an extractor lands in logs.
impl<H: headers::Header> fmt::Debug for Header<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Header").field(&H::name().as_str()).finish_non_exhaustive()
    }
}

impl<H> Deref for Header<H> {
    type Target = H;

    fn deref(&self) -> &H {
        &self.0
    }
}

impl<H: headers::Header + Send + 'static> FromCall<Http> for Header<H> {
    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        let name = H::name();
        let param = name.as_str();
        let mut values = cx.headers().get_all(name).iter().peekable();
        if values.peek().is_none() {
            return Err(ExtractError::missing(param));
        }
        H::decode(&mut values).map(Header).map_err(|error| ExtractError::malformed(param, cx.app().redact(Box::new(error))))
    }
}

/// Every request header, cloned, as the pre-dispatch stage left them. Reads no body and never
/// fails.
impl FromCall<Http> for HeaderMap {
    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        Ok(cx.headers().clone())
    }
}

/// The `Last-Event-ID` a reconnecting SSE client sends. It hands over what the client sent and
/// resumes nothing; the handler decides what it means. Reads no body.
///
/// A header extractor: a request without the header, a first connection, fails with
/// `ExtractError::Missing` (400) naming `last-event-id`, so a stream that also serves first
/// connections takes `Option<LastEventId>`, `None` there. A value that is not UTF-8 is
/// `ExtractError::Malformed` (400). `Debug` prints no id, which is the caller's resumption token.
///
/// ```
/// # use ulo::{controller, handlers};
/// use ulo_http::LastEventId;
/// # #[controller]
/// # struct Feed;
///
/// #[handlers]
/// impl Feed {
///     #[ulo_http::get("/resume")]
///     fn resume(&self, last: Option<LastEventId>) -> String {
///         last.map_or_else(|| "from the start".to_owned(), |LastEventId(id)| format!("after {id}"))
///     }
/// }
/// # fn main() {}
/// ```
#[derive(Clone, Default, PartialEq, Eq)]
pub struct LastEventId(pub String);

impl std::fmt::Debug for LastEventId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LastEventId").finish_non_exhaustive()
    }
}

impl FromCall<Http> for LastEventId {
    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        let Some(value) = cx.headers().get(LAST_EVENT_ID) else {
            return Err(ExtractError::missing(LAST_EVENT_ID));
        };
        match std::str::from_utf8(value.as_bytes()) {
            Ok(id) => Ok(LastEventId(id.to_owned())),
            Err(error) => Err(ExtractError::malformed(LAST_EVENT_ID, cx.app().redact(Box::new(error)))),
        }
    }
}

/// The context itself, as a handler parameter: a clone sharing the request. Reads no body and never
/// fails; a body taken through it with [`HttpCx::take_body`] leaves none for a body extractor.
impl FromCall<Http> for HttpCx {
    async fn from_call(cx: &HttpCx) -> Result<Self, ExtractError> {
        Ok(cx.clone())
    }
}

#[cfg(test)]
mod tests {
    use headers::{Authorization, Cookie, HeaderMapExt};

    use super::*;

    #[test]
    fn a_typed_header_s_debug_output_carries_its_name_and_no_value() {
        let bearer = Header(Authorization::bearer("s3cr3t").expect("a valid token"));
        let mut map = HeaderMap::new();
        map.insert("cookie", "sid=abc".parse().expect("a valid value"));
        let cookie = Header(map.typed_get::<Cookie>().expect("the cookie parses"));
        for (text, name) in [(format!("{bearer:?}"), "authorization"), (format!("{cookie:#?}"), "cookie")] {
            assert!(!text.contains("s3cr3t") && !text.contains("sid=abc"), "a value appears in {text}");
            assert!(text.contains(name), "{name} is kept: {text}");
        }
    }

    #[test]
    fn a_last_event_id_s_debug_output_carries_no_id() {
        let sent = LastEventId("tok-s3cr3t".to_owned());
        for text in [format!("{sent:?}"), format!("{sent:#?}")] {
            assert!(!text.contains("s3cr3t"), "the id appears in {text}");
            assert!(text.contains("LastEventId"), "{text}");
        }
    }
}
