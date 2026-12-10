//! The upgrade handshake: the 101 and its `Sec-WebSocket-Accept`, the refusals RFC 6455 §4.2.1
//! names and the drain's 503, the default `Origin` check, the subprotocol the 101 echoes, and the
//! connection phase refusing before the upgrade under `refuse = handshake`, with the status and
//! headers HTTP answers the refusal's error with, and an extension offer declined. A handshake
//! two readers could read differently, or one with no `Host`, is refused 400 and its connection
//! closed.
//!
//! A request that carries no `Upgrade` header at all is no upgrade request: on the HTTP server's
//! port the HTTP application answers it, so no refusal scenario sends one. Each refusal here keeps
//! the header and spoils something else. The drain scenario sends one for a path no gateway
//! serves, which both servers answer 404, to leave a connection idle between requests.

use futures_util::AsyncReadExt;
use serde_json::json;
use ulo::StartupError;
use ulo_ws::Port;

use super::{Served, suite_app};
use crate::app::{
    AS_NOT_FOUND, AS_PRECONDITION, AS_RATE_LIMITED, AS_REFUSED, AS_UNAVAILABLE, BY_ERROR, OWN, Probe, REFUSE, RETRY_AFTER, TOKEN, USER, WHO,
    within_for,
};
use crate::{DRAIN, Host, report};
use crate::client::{Answer, Request, read_answer, read_response, write};

/// RFC 6455 §1.3's sample key and the accept value it derives.
const RFC_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const RFC_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

/// The type every handshake refusal's reason is written in.
const PLAIN: &str = "text/plain; charset=utf-8";

/// `answer` is a handshake refusal with `status`: the reason as a plain-text body, not empty.
fn refused<S>(what: &str, answer: &Answer<S>, status: u16) {
    assert_eq!(answer.status, status, "{what}: {}", answer.body);
    assert!(answer.socket.is_none(), "{what}: refused, yet switched protocols");
    assert_eq!(answer.header("content-type"), Some(PLAIN), "{what}");
    assert!(!answer.body.is_empty(), "{what}: the refusal carries no reason");
}

/// What a host declaring no upgrades refuses the suite's app with: `ulo-http`'s `Embed` check
/// names the adapter's declaration.
const NO_UPGRADES: &str = "is declared without `upgrades`";

/// The host serves upgrades as [`Host::why_not_upgrades`] declares. Having them, an upgrade to a
/// gateway on its port switches protocols and the connection answers a message; declared without
/// them, `listen()` refuses the app, which serves gateways on that port, naming the declaration and
/// its reason, before the host serves anything.
pub async fn as_declared<H: Host>() {
    let Some(reason) = H::why_not_upgrades() else {
        let app = Served::<H>::start().await;
        let answer = app.upgrade(&Request::upgrade("/echo")).await;
        assert_eq!(
            answer.status, 101,
            "the host declares upgrades, and an upgrade to a gateway on its port did not switch protocols: {}",
            answer.body
        );
        let mut conn = app.conn(answer, "/echo");
        assert_eq!(conn.exchange(json!({ "event": "echo", "id": 1, "data": "upgraded" })).await, json!({ "id": 1, "data": "upgraded" }));
        conn.hang_up().await;
        app.stop().await;
        return;
    };
    let (app, _host) = H::bind(suite_app::<H>(&Probe::new()).await);
    match app.listen().await {
        Ok(_) => panic!("the host is declared without upgrades ({reason}), and the app listened with gateways on its port"),
        Err(StartupError::Configure(errors)) => {
            let text = errors.to_string();
            assert!(
                text.contains(NO_UPGRADES) && text.contains(reason),
                "the host is declared without upgrades, and its refusal does not name the declaration and its reason `{reason}`: {text}"
            );
        }
        Err(other) => panic!("the host is declared without upgrades, and `listen()` refused otherwise: {}", report(&other)),
    }
}

/// A valid upgrade request is answered 101 with `Upgrade: websocket`, `Connection: upgrade`, the
/// `Sec-WebSocket-Accept` RFC 6455 §1.3's sample key derives, and no `Sec-WebSocket-Protocol`, and
/// the connection answers a message.
pub async fn switches<H: Host>() {
    let app = Served::<H>::start().await;
    let answer = app.upgrade(&Request::upgrade("/echo").key(RFC_KEY)).await;
    assert_eq!(answer.status, 101, "a valid upgrade request: {}", answer.body);
    assert_eq!(answer.header("sec-websocket-accept"), Some(RFC_ACCEPT), "RFC 6455 §1.3's sample key");
    assert!(answer.header("upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket")), "{:?}", answer.headers);
    assert!(answer.header("connection").is_some_and(|value| value.eq_ignore_ascii_case("upgrade")), "{:?}", answer.headers);
    assert_eq!(answer.header("sec-websocket-protocol"), None, "a subprotocol nobody offered");
    let mut conn = app.conn(answer, "/echo");
    assert_eq!(conn.exchange(json!({ "event": "echo", "id": 1, "data": "switched" })).await, json!({ "id": 1, "data": "switched" }));
    conn.hang_up().await;
    app.stop().await;
}

/// The `Origin` check under the default `origins`: an upgrade from a page on the origin the
/// `Host` header names switches, and one from another site is refused 403 before the upgrade,
/// so a host hands the gateway the `Host` and `Origin` the client sent.
pub async fn origin<H: Host>() {
    if H::why_not_upgrades().is_some() {
        return;
    }
    let app = Served::<H>::start().await;
    let own = format!("http://{}", app.host());
    let answer = app.upgrade(&Request::upgrade("/echo").header("Origin", &own)).await;
    assert_eq!(answer.status, 101, "a page on the server's own origin, {own}: {}", answer.body);
    app.conn(answer, "/echo").hang_up().await;
    let answer = app.upgrade(&Request::upgrade("/echo").header("Origin", "https://evil.example")).await;
    refused("a page on another site", &answer, 403);
    assert!(answer.body.contains("`origins([..])`"), "the refusal names the setting: {}", answer.body);
    app.stop().await;
}

/// An upgrade to a path no gateway serves is answered 404 and does not switch protocols.
pub async fn no_gateway<H: Host>() {
    let app = Served::<H>::start().await;
    let answer = app.upgrade(&Request::upgrade("/nowhere")).await;
    // The status alone: on the HTTP server's port a path off the gateways is the HTTP
    // application's, which answers its own 404.
    assert_eq!(answer.status, 404, "an upgrade to a path no gateway serves: {}", answer.body);
    assert!(answer.socket.is_none());
    app.stop().await;
}

/// RFC 6455 §4.2.1 requires `Host` in a handshake: an HTTP/1.1 one without it is refused, an
/// absolute-form target included, the field being required whatever the target (RFC 9112 §3.2).
pub async fn missing_host<H: Host>() {
    let app = Served::<H>::start().await;
    let host = app.host();
    let upgrade = Request::upgrade("/echo");
    refused_and_closed(&app, "a handshake with no `Host`", &upgrade.head_with_hosts(&[])).await;
    let absolute = Request::upgrade(&format!("http://{host}/echo"));
    refused_and_closed(&app, "an absolute-form target with no `Host`", &absolute.head_with_hosts(&[])).await;
    app.stop().await;
}

/// More than one `Host` line is refused, the values equal or differing (RFC 9112 §3.2).
pub async fn two_host_lines<H: Host>() {
    let app = Served::<H>::start().await;
    let host = app.host();
    let upgrade = Request::upgrade("/echo");
    for (what, second) in [("two equal `Host` lines", host.as_str()), ("two differing `Host` lines", "other.example")] {
        refused_and_closed(&app, what, &upgrade.head_with_hosts(&[&host, second])).await;
    }
    app.stop().await;
}

/// A handshake has no body, and a 101 hands the connection over unread, so one carrying
/// `Transfer-Encoding` is refused (RFC 9112 §6.1). It is sent twice: with its empty chunked body,
/// which a server reading on by `Transfer-Encoding` passes before answering the handshake behind
/// it, and with no body, the handshake behind it where a server reading on by `Content-Length`
/// alone looks for the next request. Either answers that handshake with a 101 and keeps the
/// connection, so its reading on is seen whatever a reset discards.
pub async fn transfer_encoding<H: Host>() {
    let app = Served::<H>::start().await;
    let head = Request::upgrade("/echo").header("Transfer-Encoding", "chunked").head(&app.host());
    refused_and_closed(&app, "a handshake with `Transfer-Encoding` and its body", &format!("{head}{EMPTY_CHUNKED}")).await;
    refused_and_closed(&app, "a handshake with `Transfer-Encoding` and no body", &head).await;
    app.stop().await;
}

/// `Content-Length` beside `Transfer-Encoding`, in either order, is refused (RFC 9112 §6.3). A
/// stack may drop the `Content-Length` as it parses the head, hyper among them, and the
/// `Transfer-Encoding` left is refused all the same. The `Content-Length` claims more than the
/// client sends, so a server that reads the body it frames before refusing waits for bytes that
/// never come, and the pipelined handshake is read as that body.
pub async fn content_length_beside_transfer_encoding<H: Host>() {
    let app = Served::<H>::start().await;
    let length = "65536";
    let (coding, sized) = (("Transfer-Encoding", "chunked"), ("Content-Length", length));
    for (what, first, second) in [("`Content-Length` first", sized, coding), ("`Transfer-Encoding` first", coding, sized)] {
        let request = Request::upgrade("/echo").header(first.0, first.1).header(second.0, second.1);
        refused_and_closed(&app, what, &(request.head(&app.host()) + EMPTY_CHUNKED)).await;
    }
    app.stop().await;
}

/// The chunked body that holds nothing.
const EMPTY_CHUNKED: &str = "0\r\n\r\n";

/// Writes `request` on a connection of its own with a valid handshake pipelined behind it, and
/// reads until the server ends the connection: one answer, a 400, and the handshake behind it
/// never answered. A reset ends the connection as a close does, since a server closing with the
/// rest of the request unread may send one.
async fn refused_and_closed<H: Host>(app: &Served<H>, what: &str, request: &str) {
    let mut stream = app.stream().await;
    let pipelined = Request::upgrade("/echo").head(&app.host());
    write(&mut stream, &format!("{request}{pipelined}")).await;
    let mut answer = Vec::new();
    crate::app::within(app.timer(), &format!("{what}: the server's close after its refusal"), async {
        let mut chunk = [0u8; 1024];
        while let Ok(read @ 1..) = stream.read(&mut chunk).await {
            answer.extend_from_slice(&chunk[..read]);
            // A switch keeps the connection open: its status line is answer enough, the refused
            // request's or the one pipelined behind it.
            if answer.windows(13).any(|line| line == b"HTTP/1.1 101 ") {
                break;
            }
        }
    })
    .await;
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.starts_with("HTTP/1.1 400 "), "{what}: expected a 400, read {answer:?}");
    // `HTTP/1.x`, a space and a status code, which a refusal's body naming `HTTP/1.1` does not
    // hold.
    let status_lines = answer
        .match_indices("HTTP/1.")
        .filter(|(at, _)| answer.as_bytes().get(at + 9..at + 12).is_some_and(|code| code.iter().all(u8::is_ascii_digit)))
        .count();
    assert_eq!(status_lines, 1, "{what}: the handshake pipelined behind the refused one was answered: {answer:?}");
}

/// An upgrade request under `POST` is refused 405 with `Allow: GET`.
pub async fn method<H: Host>() {
    let app = Served::<H>::start().await;
    let answer = app.upgrade(&Request::upgrade("/echo").method("POST").header("Content-Length", "0")).await;
    refused("a POST", &answer, 405);
    assert_eq!(answer.header("allow"), Some("GET"), "a 405 names the method a handshake takes");
    app.stop().await;
}

/// An upgrade request under HTTP/1.0 is refused: RFC 6455 §4.2.1 requires HTTP/1.1, and RFC 9110
/// §7.8 has a server ignore `Upgrade` in an HTTP/1.0 request.
pub async fn http_1_0<H: Host>() {
    let app = Served::<H>::start().await;
    refused("HTTP/1.0", &app.upgrade(&Request::upgrade("/echo").version("HTTP/1.0")).await, 400);
    app.stop().await;
}

/// An upgrade to another protocol, one without `Connection: Upgrade`, and one without
/// `Sec-WebSocket-Key` are each refused 400 with a plain-text reason.
pub async fn malformed<H: Host>() {
    let app = Served::<H>::start().await;
    let cases = [
        ("an upgrade to another protocol", Request::upgrade("/echo").set("Upgrade", "h2c")),
        ("no `Connection: Upgrade`", Request::upgrade("/echo").set("Connection", "keep-alive")),
        ("no `Sec-WebSocket-Key`", Request::upgrade("/echo").without("Sec-WebSocket-Key")),
    ];
    for (what, request) in cases {
        refused(what, &app.upgrade(&request).await, 400);
    }
    app.stop().await;
}

/// An upgrade request naming `Sec-WebSocket-Version: 12` is refused 426 with
/// `Sec-WebSocket-Version: 13`.
pub async fn version<H: Host>() {
    let app = Served::<H>::start().await;
    let answer = app.upgrade(&Request::upgrade("/echo").set("Sec-WebSocket-Version", "12")).await;
    refused("version 12", &answer, 426);
    assert_eq!(answer.header("sec-websocket-version"), Some("13"), "a 426 names the version the server speaks");
    app.stop().await;
}

/// The drain refuses an upgrade request in progress when it begins: a fresh connection carries
/// half the request head, the server's count shows it has read from that connection, the drain
/// begins, which an idle WebSocket connection's 1001 shows, and the rest of the head follows. A
/// standalone server answers with the handshake's own 503 and `Retry-After`, and the HTTP server's
/// port with the HTTP server's own. The server's count is what shows the request in progress, since a server
/// stops accepting at its drain and drops what it has not accepted, and hyper closes as idle a
/// connection it has read nothing from; no accept order is assumed. A host whose server cannot
/// count fails here, and declares the scenario not applicable.
///
/// A connection idle between requests when the drain begins, one whose request for a path no
/// gateway serves was answered 404, is closed by a host declaring [`Host::CLOSES_IDLE_AT_DRAIN`],
/// read as the stream's end with nothing written on it; on any other host an upgrade request it
/// carries during the drain is answered 503 as the busy one's is.
pub async fn draining<H: Host>() {
    let app = Served::<H>::start().await;
    let mut conn = app.stream().await;
    write(&mut conn, &format!("GET /nowhere HTTP/1.1\r\nHost: {}\r\n\r\n", app.host())).await;
    let before = crate::app::within(app.timer(), "the answer to a request before the drain", read_response(&mut conn)).await;
    assert_eq!(before.status, 404, "a request for a path no gateway serves, before the drain: {}", before.body);
    let mut idle = app.connect("/echo", &[]).await;

    let Some(counted) = app.connections_read() else {
        panic!(
            "the host's server reports no count of the connections it read from, so nothing shows a connection carrying half an \
             upgrade request was in progress before the drain: declare `handshake_refuses_during_the_drain` not applicable with \
             the reason it cannot count"
        )
    };
    let mut pending = app.stream().await;
    let upgrade = Request::upgrade("/echo");
    let head = upgrade.head(&app.host());
    let (first, rest) = head.split_at(head.find("Sec-WebSocket-Key").expect("the upgrade head carries its key"));
    write(&mut pending, first).await;
    app.read_past(counted, "the server's count including the connection carrying half an upgrade request").await;

    let closing = app.close_in_background();
    assert_eq!(idle.close_frame().await, Some((1001, ulo_transport::SHUTDOWN_MESSAGE.to_owned())), "the drain's close");
    write(&mut pending, rest).await;
    let answer =
        crate::app::within(app.timer(), "the answer to an upgrade request finished during the drain", read_answer(pending, upgrade.sent_key()))
            .await;
    refused_at_drain::<H, _>("an upgrade request finished during the drain", &answer);

    if H::CLOSES_IDLE_AT_DRAIN {
        // Bounded by half the drain window: a server that ends the connection only when the
        // window runs out, by aborting it, has kept it open through the drain.
        let mut written = Vec::new();
        let read = within_for(app.timer(), DRAIN / 2, "the end of the connection idle at the drain", conn.read_to_end(&mut written)).await;
        assert!(
            written.is_empty(),
            "a connection idle at the drain was written to rather than closed ({read:?}): {:?}",
            String::from_utf8_lossy(&written)
        );
    } else {
        let request = Request::upgrade("/echo");
        write(&mut conn, &request.head(&app.host())).await;
        let answer =
            crate::app::within(app.timer(), "the answer to an upgrade request during the drain", read_answer(conn, request.sent_key())).await;
        refused_at_drain::<H, _>("an upgrade request on a connection idle at the drain", &answer);
    }
    idle.hang_up().await;
    app.closed(closing).await;
}

/// `answer` is the drain's refusal of an upgrade request on `H`'s port. On a gateway's own port
/// it carries `Retry-After`, one second, as the HTTP server's drain refusal does unset.
fn refused_at_drain<H: Host, S>(what: &str, answer: &Answer<S>) {
    match H::PORT {
        Port::Own => {
            refused(what, answer, 503);
            assert_eq!(answer.header("retry-after"), Some("1"), "{what}: `Retry-After`");
        }
        Port::Http => {
            // The status alone: on the HTTP port, the HTTP server's drain and load shedding
            // answer first, with the HTTP server's own 503 (F368; the rule is stated in
            // `ulo-ws`'s hand-off docs, `WsModule`'s among them).
            assert_eq!(answer.status, 503, "{what}: {}", answer.body);
            assert!(answer.socket.is_none(), "{what}: switched protocols");
        }
    }
}

/// The 101 echoes the first subprotocol in the gateway's list that the client offered, across one
/// header line or two, and none when the client offered none the gateway lists; the connection's
/// `UpgradeHead` carries the same choice.
pub async fn subprotocol<H: Host>() {
    let app = Served::<H>::start().await;
    let cases: [(&str, &[&str], Option<&str>); 5] = [
        ("both offered, the gateway's first listed", &["v1.chat, v2.chat"], Some("v2.chat")),
        ("one offered", &["v1.chat"], Some("v1.chat")),
        ("an unknown one offered first", &["other, v1.chat"], Some("v1.chat")),
        ("offers over two header lines", &["other", "v1.chat"], Some("v1.chat")),
        ("none the gateway lists", &["graphql-ws"], None),
    ];
    for (what, offers, chosen) in cases {
        let request = offers.iter().fold(Request::upgrade("/versioned"), |request, offer| request.header("Sec-WebSocket-Protocol", offer));
        let answer = app.upgrade(&request).await;
        assert_eq!(answer.status, 101, "{what}: {}", answer.body);
        assert_eq!(answer.header("sec-websocket-protocol"), chosen, "{what}");
        let mut conn = app.conn(answer, "/versioned");
        let which = conn.exchange(json!({ "event": "which", "id": 1 })).await;
        assert_eq!(which, json!({ "id": 1, "data": chosen }), "{what}: the subprotocol the connection's `UpgradeHead` carries");
        conn.hang_up().await;
    }
    app.stop().await;
}

/// RFC 6455 §9.1: a server accepts an extension by listing it in its own
/// `Sec-WebSocket-Extensions`; none listed, none is in use. The server negotiates none, so it
/// answers an offer of `permessage-deflate` (RFC 7692) without the header, and the connection
/// speaks uncompressed frames, whose reserved bits the client's library refuses when set.
pub async fn extension_declined<H: Host>() {
    let app = Served::<H>::start().await;
    let request = Request::upgrade("/echo").header("Sec-WebSocket-Extensions", "permessage-deflate; client_max_window_bits");
    let answer = app.upgrade(&request).await;
    assert_eq!(answer.status, 101, "{}", answer.body);
    assert_eq!(answer.header("sec-websocket-extensions"), None, "the server accepted an extension");
    let mut conn = app.conn(answer, "/echo");
    let long = "z".repeat(512);
    assert_eq!(conn.exchange(json!({ "event": "echo", "id": 1, "data": long })).await, json!({ "id": 1, "data": long }));
    conn.hang_up().await;
    app.stop().await;
}

/// Under `refuse = handshake`, a connect guard's `Ok(false)` is answered 403 before the upgrade,
/// and `OnConnect`'s `Unauthorized` 401 with `WWW-Authenticate: Bearer` and the body
/// `unauthorized: <reason>`; a request both admit switches protocols.
pub async fn refused_before_upgrade<H: Host>() {
    let app = Served::<H>::start().await;
    let forbidden = app.upgrade(&Request::upgrade("/strict").header(USER, "ada")).await;
    refused("a connect guard's refusal", &forbidden, 403);

    let unauthorized = app.upgrade(&Request::upgrade("/strict").header(TOKEN.0, TOKEN.1)).await;
    refused("`OnConnect`'s `Unauthorized`", &unauthorized, 401);
    assert_eq!(unauthorized.header("www-authenticate"), Some("Bearer"), "a 401 carries its challenge");
    // The body is the close reason a `refuse = close` gateway writes, the kind ahead of it.
    assert_eq!(unauthorized.body, format!("unauthorized: {WHO}"), "the refusal's own reason");

    let mut admitted = app.connect("/strict", &[TOKEN, (USER, "ada")]).await;
    assert_eq!(admitted.exchange(json!({ "event": "echo", "id": 1, "data": "in" })).await, json!({ "id": 1, "data": "in" }));
    admitted.hang_up().await;
    app.stop().await;
}

/// A connect guard's error under `refuse = handshake`, answered as HTTP answers it: the kind's
/// status, `NotFound` 404; `TooManyRequests` 429 and `Unavailable` 503, each with `Retry-After`
/// from its `RetryAfter` detail; and the status `WithHttpStatus` names, a `Conflict` sent as 412.
/// The body is the refusal's reason, the kind ahead of the message since each of the four kinds
/// shares its close code with another. A `ConnectRefused` the guard boxed into its `Err` has no
/// kind and is answered 403 with its own reason.
pub async fn refused_by_status<H: Host>() {
    let app = Served::<H>::start().await;
    let retry_after = RETRY_AFTER.as_secs().to_string();
    let cases: [(&str, &str, u16, Option<&str>, String); 5] = [
        ("`NotFound`", AS_NOT_FOUND, 404, None, format!("not_found: {BY_ERROR}")),
        ("`TooManyRequests`", AS_RATE_LIMITED, 429, Some(&retry_after), format!("too_many_requests: {BY_ERROR}")),
        ("`Unavailable`", AS_UNAVAILABLE, 503, Some(&retry_after), format!("unavailable: {BY_ERROR}")),
        ("`WithHttpStatus`", AS_PRECONDITION, 412, None, format!("conflict: {BY_ERROR}")),
        ("a boxed `ConnectRefused`", AS_REFUSED, 403, None, OWN.1.to_owned()),
    ];
    for (what, how, status, after, body) in cases {
        let request = Request::upgrade("/strict").header(TOKEN.0, TOKEN.1).header(USER, "ada").header(REFUSE, how);
        let answer = app.upgrade(&request).await;
        refused(what, &answer, status);
        assert_eq!(answer.header("retry-after"), after, "{what}: `Retry-After`");
        assert_eq!(answer.body, body, "{what}: the refusal's reason");
    }
    app.stop().await;
}
