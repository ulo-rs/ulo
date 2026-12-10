use std::any::Any;
use std::fmt;
use std::net::SocketAddr;

use http::request::Parts;
use http::{HeaderMap, Method, Uri, Version};
use ulo::{Inputs, Transport};

use crate::cx::HttpCx;
use crate::handler::HttpHandler;
use crate::response::Response;

/// The HTTP transport, key `"http"`: `#[guards(http = AuthGuard)]` scopes an entry to its
/// handlers. Its inputs, [`RequestHead`] and [`ClientAddr`], are seeded into every request's
/// execution and declared by the transport itself, so an application imports no module for them.
pub struct Http;

impl Transport for Http {
    const KEY: &'static str = "http";
    const READS_PREFIX: bool = true;

    type Cx = HttpCx;
    type Reply = Response;

    fn inputs(d: &mut Inputs) {
        d.input::<RequestHead>().input::<ClientAddr>();
    }

    /// The [`HttpHandler`]'s method; `None` for any other value, which the server refuses when it
    /// prepares.
    fn request_method(handler: &dyn Any) -> Option<&str> {
        handler.downcast_ref::<HttpHandler>().map(|handler| handler.method().as_str())
    }
}

/// A transport whose requests are `http::Request`s, which the pre-dispatch stage runs for:
/// [`PreDispatch<T>`](crate::PreDispatch) is bounded by it, so `m.meta::<PreDispatch<Ws>>()` is
/// E0277. [`Http`] implements it here and `ulo_grpc::Grpc` in `ulo-grpc`; the two are the
/// transports whose calls are HTTP requests.
///
/// Sealed through a doc-hidden supertrait in `ulo_http::__private`, which only those two
/// implement.
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no pre-dispatch stage",
    label = "`PreDispatch<{Self}>` needs a transport whose calls are HTTP requests",
    note = "the stage runs for `Http` and for `Grpc`; on WebSocket and RPC, guards and interceptors cover what middleware would"
)]
pub trait HttpCarried: Transport + crate::__private::Carried {}

impl crate::__private::Carried for Http {}

impl HttpCarried for Http {}

/// The request line and headers, as an execution input: `Dep<RequestHead>` in an execution-scoped
/// service. Read as `Option<Dep<RequestHead>>` in a service shared with another transport, where
/// it is `None`.
///
/// The seeded input is the head as the client sent it, before any pre-dispatch rewrite;
/// [`HttpCx::head`](crate::HttpCx::head) is the head as the stage left it.
#[derive(Clone)]
pub struct RequestHead {
    pub(crate) parts: Parts,
}

/// Header values and the query are left out: the head carries `Authorization`, `Cookie` and
/// tokens in a query, and `{:?}` of it lands in logs.
impl fmt::Debug for RequestHead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.parts.headers.keys().map(|name| name.as_str()).collect();
        f.debug_struct("RequestHead")
            .field("method", &self.parts.method)
            .field("path", &self.parts.uri.path())
            .field("version", &self.parts.version)
            .field("header_names", &names)
            .finish_non_exhaustive()
    }
}

impl RequestHead {
    /// The request method.
    pub fn method(&self) -> &Method {
        &self.parts.method
    }

    /// The request target.
    pub fn uri(&self) -> &Uri {
        &self.parts.uri
    }

    /// The HTTP version.
    pub fn version(&self) -> Version {
        self.parts.version
    }

    /// The request headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.parts.headers
    }

    /// The path of the target, without the query: as the client sent it on the seeded
    /// `Dep<RequestHead>`, as the pre-dispatch stage left it on [`HttpCx::head`](crate::HttpCx::head).
    pub fn path(&self) -> &str {
        self.parts.uri.path()
    }

    /// The `http` crate's request parts, extensions included.
    pub fn parts(&self) -> &Parts {
        &self.parts
    }
}

/// The peer's address, as an execution input. Behind a proxy it is the proxy's, and
/// [`HttpCx::client_ip`](crate::HttpCx::client_ip) answers the client's under the server's
/// `behind_proxy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientAddr(pub SocketAddr);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_s_debug_output_carries_no_header_value_and_no_query() {
        let (parts, ()) = http::Request::builder()
            .method("POST")
            .uri("/users?token=q7")
            .header("authorization", "Bearer s3cr3t")
            .header("cookie", "sid=abc")
            .body(())
            .unwrap()
            .into_parts();
        let text = format!("{:?}", RequestHead { parts });
        for secret in ["s3cr3t", "sid=abc", "q7"] {
            assert!(!text.contains(secret), "{secret} appears in {text}");
        }
        for kept in ["POST", "/users", "authorization", "cookie"] {
            assert!(text.contains(kept), "{kept} is kept: {text}");
        }
    }
}
