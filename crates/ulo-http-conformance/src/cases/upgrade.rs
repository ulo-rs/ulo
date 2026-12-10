//! The hand-off of an upgraded connection from the host to the app's upgrade handler.

use crate::wire::{start, status_of};
use crate::{Host, Mode};

/// An upgrade request to `/echo` answered 101, and four bytes written on the upgraded connection
/// echoed back, where the host declares `upgrades`. Where it does not, the app carries no upgrade
/// handler, since `prepare` refuses one, and the same request must not be answered 101.
pub async fn echo<H: Host>(mode: Mode) {
    let host = start::<H>(mode).await;
    let mut raw = host.raw().await;
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: suite\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        host.target("/echo")
    );
    raw.write(request.as_bytes()).await;
    let head = raw.read_until(b"\r\n\r\n", "the upgrade request").await.expect("the host answers the upgrade request");
    let status = status_of(&head);
    if H::limits().upgrades() {
        assert_eq!(status, Some(101), "the host declares `upgrades` and did not switch protocols");
        raw.write(b"ping").await;
        let echoed = raw.read_until(b"ping", "the echoed frame").await;
        assert!(echoed.is_some(), "the upgraded connection did not echo the frame");
    } else {
        assert_ne!(status, Some(101), "the host is declared without `upgrades` and switched protocols");
    }
    host.stop().await;
}
