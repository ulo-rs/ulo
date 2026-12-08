//! The `poem::Endpoint` over the app: builds the app's `Request` from poem's, with the peer and the
//! upgrade `take_upgrade` yields, and answers through `Service::respond`.

use std::io;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body::{Frame, SizeHint};
use http_body_util::combinators::BoxBody;
use tokio_util::compat::TokioAsyncReadCompatExt;
use ulo::BoxError;
use ulo_http::{ConnInfo, HttpBody, OnUpgrade, Request, Upgraded};

use crate::Handle;

/// The endpoint a poem route mounts, from [`endpoint`]. Each call converts poem's request into the
/// app's, with the peer, the local address and the upgrade future, and answers through the
/// embedding's `Service::respond`. It never answers `Err`: every failure is the app's response.
#[derive(Clone)]
pub struct PoemEndpoint {
    pub(crate) handle: Handle,
}

/// The endpoint over `handle`, for `Route::nest(..)`, which strips the prefix, or as the fallback.
/// `Route::at` with a wildcard leaves the prefix on the path and is not supported.
pub fn endpoint(handle: &Handle) -> PoemEndpoint {
    PoemEndpoint { handle: handle.clone() }
}

impl poem::Endpoint for PoemEndpoint {
    type Output = poem::Response;

    async fn call(&self, mut req: poem::Request) -> poem::Result<Self::Output> {
        // `take_upgrade` answers `Err` for a request asking for no upgrade.
        let upgrade = req.take_upgrade().ok().map(|pending| {
            OnUpgrade::new(async move {
                let upgraded = pending.await.map_err(|error| BoxError::from(error.to_string()))?;
                Ok::<_, BoxError>(Upgraded::from_futures(upgraded.compat()))
            })
        });
        let body: BoxBody<Bytes, io::Error> = req.take_body().into();
        let (mut head, ()) = http::Request::new(()).into_parts();
        head.method = req.method().clone();
        head.uri = req.uri().clone();
        head.version = req.version();
        head.headers = req.headers().clone();
        head.extensions = req.extensions().clone();
        let conn = ConnInfo::new(req.version());
        let conn = match req.remote_addr().as_socket_addr() {
            Some(peer) => conn.peer(*peer),
            None => conn,
        };
        let conn = match req.local_addr().as_socket_addr() {
            Some(local) => conn.local(*local),
            None => conn,
        };
        let app_req = Request { head, body: HttpBody::new(body), conn, upgrade };
        let answer = self.handle.service().respond(&req, app_req);
        let response = answer.await;
        Ok(poem::Response::from(response.map(|body| SyncBody(Mutex::new(body)))))
    }
}

/// The app's body behind a mutex, which poem's boxed body requires to be `Sync`, its error as
/// poem's `io::Error`. The body is polled through `&mut`, which needs no lock; the lock is taken
/// only for `is_end_stream` and the size hint, and never contended.
struct SyncBody(Mutex<HttpBody>);

impl http_body::Body for SyncBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let body = self.get_mut().0.get_mut().unwrap_or_else(PoisonError::into_inner);
        Pin::new(body).poll_frame(cx).map(|frame| frame.map(|frame| frame.map_err(io::Error::other)))
    }

    fn is_end_stream(&self) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).size_hint()
    }
}
