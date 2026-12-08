//! The close codes a connection ends with after its 101: 3003 for a connect guard's `Ok(false)`;
//! by the refusal's kind, 3000 for `Unauthorized`, 3008 for `Timeout`, 1008 for the client's other
//! mistakes, 1013 for `TooManyRequests` and `Unavailable`, and 1011 for `Internal`, a panic and
//! `Unimplemented`; a code `OnConnect`, an error or a connect guard's boxed `ConnectRefused` sets
//! itself; and the drain's 1001.
//!
//! A close by kind carries the kind ahead of the reason, `unauthorized: <message>`; a code set by
//! `OnConnect`, an error or a `ConnectRefused` carries the reason alone. A refused connect is
//! answered with the Close frame and no envelope.

use serde_json::json;
use ulo_ws::DisconnectReason;

use super::Served;
use crate::Host;
use crate::app::{
    AS_NOT_FOUND, AS_OWN_CODE, AS_REFUSED, AS_TIMEOUT, AS_UNAUTHORIZED, AS_UNAVAILABLE, AS_UNIMPLEMENTED, BUSY, BY_ERROR, BY_GUARD, ERROR_CODE,
    FAULT, OWN, OWN_CODE, PANIC, REFUSE,
};

/// The close code and reason a connection to `/refused` refused `how` ends with.
async fn refused_with<H: Host>(app: &Served<H>, how: &str) -> Option<(u16, String)> {
    let mut conn = app.connect("/refused", &[(REFUSE, how)]).await;
    let close = conn.close_frame().await;
    conn.hang_up().await;
    close
}

/// A connect guard answering `Ok(false)` closes the connection with 3003.
pub async fn guard_refusal<H: Host>() {
    let app = Served::<H>::start().await;
    assert_eq!(refused_with(&app, BY_GUARD).await.map(|(code, _)| code), Some(3003), "a connect guard's refusal");
    app.stop().await;
}

/// A connect guard's error closes by its kind, the kind ahead of the message: the IANA registry's
/// 3000 and 3008 for `Unauthorized` and `Timeout`, 1008 for `NotFound`; and the code
/// `WithCloseCode` set in place of the kind's, with the message alone; a `ConnectRefused` the guard
/// boxed into its `Err` closes with its own code and reason.
pub async fn by_kind<H: Host>() {
    let app = Served::<H>::start().await;
    assert_eq!(refused_with(&app, AS_UNAUTHORIZED).await, Some((3000, format!("unauthorized: {BY_ERROR}"))), "`Unauthorized`");
    assert_eq!(refused_with(&app, AS_TIMEOUT).await, Some((3008, format!("timeout: {BY_ERROR}"))), "`Timeout`");
    assert_eq!(refused_with(&app, AS_NOT_FOUND).await, Some((1008, format!("not_found: {BY_ERROR}"))), "`NotFound`");
    assert_eq!(refused_with(&app, AS_OWN_CODE).await, Some((ERROR_CODE, BY_ERROR.to_owned())), "`WithCloseCode`");
    assert_eq!(refused_with(&app, AS_REFUSED).await, Some((OWN.0.get(), OWN.1.to_owned())), "a boxed `ConnectRefused`");
    app.stop().await;
}

/// 1013 for both kinds that share it, each reason naming its kind.
pub async fn rate_limited<H: Host>() {
    let app = Served::<H>::start().await;
    assert_eq!(refused_with(&app, BUSY).await, Some((1013, "too_many_requests: try again later".to_owned())), "`TooManyRequests`");
    assert_eq!(refused_with(&app, AS_UNAVAILABLE).await, Some((1013, format!("unavailable: {BY_ERROR}"))), "`Unavailable`");
    app.stop().await;
}

/// 1011 for `Internal`, a panic among them, and `Unimplemented`, each reason naming its kind.
pub async fn faulted<H: Host>() {
    let app = Served::<H>::start().await;
    assert_eq!(refused_with(&app, FAULT).await, Some((1011, "internal: the connect hook failed".to_owned())), "`Internal`");
    let panicked = refused_with(&app, PANIC).await;
    assert!(
        panicked.as_ref().is_some_and(|(code, reason)| *code == 1011 && reason.starts_with("internal: ")),
        "a panic in `OnConnect`: {panicked:?}"
    );
    assert_eq!(refused_with(&app, AS_UNIMPLEMENTED).await, Some((1011, format!("unimplemented: {BY_ERROR}"))), "`Unimplemented`");
    app.stop().await;
}

/// `OnConnect` refusing with `ConnectRefused::code` closes with that code, 4406, and its reason.
pub async fn own_code<H: Host>() {
    let app = Served::<H>::start().await;
    assert_eq!(refused_with(&app, OWN_CODE).await, Some((OWN.0.get(), OWN.1.to_owned())), "`ConnectRefused::code`");
    app.stop().await;
}

/// An admitted, idle connection is closed with 1001 and the shutdown message when the drain
/// begins, and departs as `Drain`.
pub async fn drain<H: Host>() {
    let app = Served::<H>::start().await;
    let mut conn = app.connect("/echo", &[]).await;
    // The 101 is written before `/echo`'s connection phase runs, and a drain that begins first
    // refuses the connection with 1001 and runs no hook, `on_disconnect` included (F385). An
    // answered message shows the phase admitted it, so the drain meets an admitted, idle connection.
    assert_eq!(conn.exchange(json!({ "event": "echo", "id": 1, "data": "admitted" })).await, json!({ "id": 1, "data": "admitted" }));
    let closing = app.close_in_background();
    assert_eq!(conn.close_frame().await, Some((1001, ulo_transport::SHUTDOWN_MESSAGE.to_owned())), "an idle connection at the drain");
    conn.hang_up().await;
    let probe = app.probe.clone();
    app.closed(closing).await;
    assert_eq!(probe.departures.snapshot(), vec![("/echo".to_owned(), DisconnectReason::Drain)], "`on_disconnect` at the drain");
}
