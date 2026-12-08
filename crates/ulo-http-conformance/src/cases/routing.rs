//! Routing: a hit, the 404, 405, 501, `OPTIONS` and `HEAD` answers, and how a path is read:
//! percent-decoding, dot segments, backslashes and a trailing slash.

use http::Method;

use crate::wire::{Exchange, is_reference, same_as_reference, start};
use crate::{Host, Mode, ORIGIN};

/// A request a route matches, answered by its handler.
pub async fn hit<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    let reply = same_as_reference(&host, Exchange::get("/hit")).await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.text(), "hit");
    host.stop().await;
}

/// A path nothing matches: 404 with `NoRoute`, `Routing::NotFound`.
pub async fn not_found<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    let reply = same_as_reference(&host, Exchange::get("/nowhere")).await;
    assert_eq!(reply.status, 404);
    assert!(reply.header("content-type").is_some_and(|value| value.starts_with("application/problem+json")));
    if !is_reference::<H>() {
        assert_eq!(reply.routing(), Some("not-found"));
    }
    host.stop().await;
}

/// A matching path with a method another route answers: `POST /hit`, `POST` being `/json`'s, is
/// 405 with the path's own `Allow`.
pub async fn method_not_allowed<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    let reply = same_as_reference(&host, Exchange::new(Method::POST, "/hit")).await;
    assert_eq!(reply.status, 405);
    assert_eq!(reply.header("allow"), Some("GET, HEAD, OPTIONS"), "405 with `/hit`'s `Allow`");
    if !is_reference::<H>() {
        assert_eq!(reply.routing(), Some("method-not-allowed"));
    }
    host.stop().await;
}

/// A matching path with a method no route answers: `DELETE /hit` is 501 as a problem document,
/// `Routing::MethodNotImplemented`.
pub async fn method_not_implemented<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    let reply = same_as_reference(&host, Exchange::new(Method::DELETE, "/hit")).await;
    assert_eq!(reply.status, 501);
    assert!(reply.header("content-type").is_some_and(|value| value.starts_with("application/problem+json")));
    if !is_reference::<H>() {
        assert_eq!(reply.routing(), Some("method-not-implemented"));
    }
    host.stop().await;
}

/// `OPTIONS` without a handler: 204 with `Allow`, `Routing::Options`.
pub async fn options<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    let reply = same_as_reference(&host, Exchange::new(Method::OPTIONS, "/hit")).await;
    assert_eq!(reply.status, 204);
    assert!(reply.header("allow").is_some_and(|allow| allow.contains("GET")), "204 without `Allow: GET`");
    if !is_reference::<H>() {
        assert_eq!(reply.routing(), Some(format!("options {}", host.route("/hit")).as_str()));
    }
    host.stop().await;
}

/// `HEAD` answered from the `GET` handler, body omitted.
pub async fn head<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    let reply = same_as_reference(&host, Exchange::new(Method::HEAD, "/hit")).await;
    assert_eq!(reply.status, 200);
    assert!(reply.body.is_empty(), "a HEAD answer carries no body");
    host.stop().await;
}

/// A path parameter is percent-decoded once, after the path is split, an encoded slash excepted:
/// `a%20b%2Fc%2520` is `a b%2Fc%20` in one segment, `%2F` kept as the client wrote it and `%25`
/// not decoded a second time, as the reference host reads it.
pub async fn percent_decoded<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    let reply = same_as_reference(&host, Exchange::get("/echo/a%20b%2Fc%2520")).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.text(), "a b%2Fc%20", "the parameter is decoded once, and an encoded slash stays encoded");
    if !is_reference::<H>() {
        assert_eq!(reply.routing(), Some(format!("matched {}", host.route("/echo/{name}")).as_str()));
    }
    host.stop().await;
}

/// A path holding a `\`, raw or written `%5C` or `%5c`, in a parameter or where nothing routes,
/// answers 400 as a problem document before routing, carrying the CORS entry's headers for the
/// allowed origin: the host hands the path over as the client sent it, neither turning a `\` into
/// a `/` nor decoding it.
pub async fn backslash<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    for path in ["/echo/a\\b", "/echo/a%5Cb", "/echo/a%5cb", "/echo/a%5C..%5C..", "/nowhere\\hit", "/nowhere/%5C/hit"] {
        let reply = same_as_reference(&host, Exchange::get(path).header("origin", ORIGIN)).await;
        assert_eq!(reply.status, 400, "GET {path}: {}", reply.text());
        assert!(reply.header("content-type").is_some_and(|value| value.starts_with("application/problem+json")), "GET {path}");
        assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN), "GET {path}");
        if !is_reference::<H>() {
            assert_eq!(reply.routing(), Some("unrouted"), "GET {path}");
        }
    }
    host.stop().await;
}

/// A trailing slash is insignificant: `/hit/` reaches the handler `/hit` does, answered the same
/// and recorded as the same route.
pub async fn trailing_slash<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    for path in ["/hit", "/hit/"] {
        let reply = same_as_reference(&host, Exchange::get(path)).await;
        assert_eq!((reply.status, reply.text()), (200, "hit".to_owned()), "GET {path}");
        if !is_reference::<H>() {
            assert_eq!(reply.routing(), Some(format!("matched {}", host.route("/hit")).as_str()), "GET {path}");
        }
    }
    host.stop().await;
}

/// A path holding a `.` or `..` segment, raw or with a dot written `%2E` or `%2e`, answers 400 as
/// a problem document before routing, whatever the rest of the path names, carrying the CORS
/// entry's headers for the allowed origin: the host hands the path over as the client sent it.
pub async fn dot_segment<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    for path in ["/echo/..", "/echo/.", "/echo/%2e%2e", "/echo/%2E%2E", "/echo/.%2e", "/echo/%2e.", "/hit/../hit", "/nowhere/%2e%2e/hit", "/../hit"] {
        let reply = same_as_reference(&host, Exchange::get(path).header("origin", ORIGIN)).await;
        assert_eq!(reply.status, 400, "GET {path}: {}", reply.text());
        assert!(reply.header("content-type").is_some_and(|value| value.starts_with("application/problem+json")), "GET {path}");
        assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN), "GET {path}");
        if !is_reference::<H>() {
            assert_eq!(reply.routing(), Some("unrouted"), "GET {path}");
        }
    }
    host.stop().await;
}
