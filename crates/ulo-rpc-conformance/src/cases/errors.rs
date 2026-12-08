//! Scenarios: how a call's failures reach the caller, each as an error of the kind it names.

use std::future::IntoFuture;
use std::time::Duration;

use futures_util::StreamExt;
use ulo::Bound;
use ulo_transport::ErrorKind;

use crate::Broker;
use crate::cases::app::{
    ADD, BOOM, CONFLICT, Fixture, GUARDED, SUBSTITUTE, SUBSTITUTE_ITEMS, SUBSTITUTED, SUBSTITUTED_STREAM, Sum,
    GARBLED_STREAM, UNENCODABLE, UNENCODABLE_STREAM, failed, streams, within,
};

const WAIT: Duration = Duration::from_secs(5);

/// A handler's domain error reaches the caller with the kind the error classifies as, `Conflict`.
pub async fn domain_error<B: Broker>() {
    let fixture = Fixture::<B>::start().await;
    failed(fixture.rpc().request::<_, ()>(CONFLICT, &()).timeout(WAIT).await, ErrorKind::Conflict);
    fixture.stop().await;
}

/// A guard's refusal reaches the caller as `Forbidden`.
pub async fn guard_refusal<B: Broker>() {
    let fixture = Fixture::<B>::start().await;
    failed(fixture.rpc().request::<_, ()>(GUARDED, &()).timeout(WAIT).await, ErrorKind::Forbidden);
    fixture.stop().await;
}

/// A handler's panic reaches the caller as `Internal`.
pub async fn panic<B: Broker>() {
    let fixture = Fixture::<B>::start().await;
    failed(fixture.rpc().request::<_, ()>(BOOM, &()).timeout(WAIT).await, ErrorKind::Internal);
    fixture.stop().await;
}

/// A `Payload<T>` that fails to decode, a string where the handler reads a struct: on a JSON link
/// the payload parses and does not fit, `Unprocessable`, and on a link declaring `binary`, whose
/// decode is the parse, `BadRequest`.
pub async fn undecodable_payload<B: Broker>() {
    let fixture = Fixture::<B>::start().await;
    let kind = if fixture.capabilities().binary { ErrorKind::BadRequest } else { ErrorKind::Unprocessable };
    failed(fixture.rpc().request::<_, Sum>(ADD, &"not an object").timeout(WAIT).await, kind);
    fixture.stop().await;
}

/// A handler's domain error an error handler claims with a value of its own, encoded by the link's
/// codec: the call is answered with that value, and, on a link carrying streamed replies, a
/// stream's error with the error handler's own stream of items.
pub async fn substituted<B: Broker>() {
    let fixture = Fixture::<B>::start().await;
    let answer = fixture.rpc().request::<_, Sum>(SUBSTITUTED, &()).timeout(WAIT).await;
    assert_eq!(answer.expect("the error handler's value answers the call"), SUBSTITUTE);
    if streams(&fixture.capabilities()) {
        let replies = fixture.rpc().stream::<_, u32>(SUBSTITUTED_STREAM, &()).idle_timeout(Bound::After(WAIT)).await.expect("the stream opens");
        let items: Vec<_> = within::<B, _>(WAIT, "the error handler's stream", replies.collect()).await;
        let items: Vec<u32> = items.into_iter().map(|item| item.expect("every item arrives")).collect();
        assert_eq!(items, SUBSTITUTE_ITEMS);
    }
    fixture.stop().await;
}

/// A reply the link's codec cannot encode, the server's own failure: answered `Internal` under the
/// call's id at once, never left to the caller's own `Timeout`. On a link carrying streamed
/// replies, an item the codec cannot encode, and an item the link's frame encoding refuses, each
/// end the stream the same way after the item before them.
pub async fn unencodable_reply<B: Broker>() {
    let fixture = Fixture::<B>::start().await;
    // Twice the wait, so a server that sends nothing fails with the caller's `Timeout` rather
    // than with this harness's own limit.
    let call = fixture.rpc().request::<_, u32>(UNENCODABLE, &()).timeout(WAIT);
    let outcome = within::<B, _>(WAIT * 2, "the unencodable call", call.into_future()).await;
    failed(outcome, ErrorKind::Internal);
    if streams(&fixture.capabilities()) {
        let replies = fixture.rpc().stream::<_, u32>(UNENCODABLE_STREAM, &()).idle_timeout(Bound::After(WAIT)).await.expect("the stream opens");
        let items: Vec<_> = within::<B, _>(WAIT * 2, "the unencodable stream", replies.collect()).await;
        match items.as_slice() {
            [Ok(1), Err(error)] if error.kind() == ErrorKind::Internal => {}
            other => panic!("expected the item `1` and then an `internal` error, got: {other:?}"),
        }
        // An item the link's frame encoding refuses, rather than one the codec refuses.
        let replies = fixture.rpc().stream::<_, u32>(GARBLED_STREAM, &()).idle_timeout(Bound::After(WAIT)).await.expect("the stream opens");
        let items: Vec<_> = within::<B, _>(WAIT * 2, "the garbled stream", replies.collect()).await;
        match items.as_slice() {
            [Ok(1), Err(error)] if error.kind() == ErrorKind::Internal => {}
            other => panic!("expected the item `1` and then an `internal` error for the garbled item, got: {other:?}"),
        }
    }
    fixture.stop().await;
}
