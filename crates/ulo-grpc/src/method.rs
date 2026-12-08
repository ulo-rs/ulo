//! The method marker `ulo-build` writes per RPC method, beside tonic's output, and a handler binds
//! to.

pub use ulo::Shape;

/// One RPC method, as a marker type: the path it is dialled on, its call shape, and its request
/// and response messages. `ulo-build` writes one per method of every service it compiles, under a
/// module named after the service, `pb::user_service::GetUser`, and
/// [`#[ulo_grpc::method(Marker)]`](macro@crate::method) and
/// [`GrpcHandler::new`](crate::GrpcHandler::new) take it. A hand-written impl is the same thing
/// `ulo-build` writes:
///
/// ```
/// # use ulo_grpc::Shape;
/// # #[derive(Clone, PartialEq, prost::Message)]
/// # pub struct GetUserRequest {}
/// # #[derive(Clone, PartialEq, prost::Message)]
/// # pub struct User {}
/// pub struct GetUser;
/// impl ulo_grpc::Method for GetUser {
///     const PATH: &'static str = "/users.v1.UserService/GetUser";
///     const SHAPE: Shape = Shape::Unary;
///     type Request = GetUserRequest;
///     type Response = User;
/// }
/// ```
///
/// `#[ulo_grpc::method(Marker)]` checks the handler's signature against `Request`, `Response` and
/// `SHAPE` through trait bounds, so a mismatch fails to compile. Two handlers for one `PATH` fail
/// `listen()` with `StartupError::Configure`, naming both.
pub trait Method: Send + Sync + 'static {
    /// The HTTP/2 `:path` the method is dialled on: `/<package>.<Service>/<Method>`. The server
    /// routes a call to the handler whose marker's `PATH` equals the call's path, byte for byte.
    const PATH: &'static str;
    /// Whether the request, the reply, both or neither is a stream: the proto's `stream`
    /// keywords. It decides which extractor and which return type the handler may take.
    const SHAPE: Shape;
    /// The request message, `GetUserRequest`; `()` for `google.protobuf.Empty`.
    type Request: prost::Message + Default + Send + 'static;
    /// The reply message, `User`; `()` for `google.protobuf.Empty`.
    type Response: prost::Message + Default + Send + 'static;
}
