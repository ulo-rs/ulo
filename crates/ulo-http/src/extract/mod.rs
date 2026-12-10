//! HTTP extractors: `Path<T>`, `Query<T>`, `Json<T>`, `Form<T>`, `Bytes`, `BodyStream`,
//! `Multipart`, `Header<H>`, `HeaderMap`, `LastEventId`, `Host<T>` and `HttpCx`, each a
//! `FromCall<Http>`; every container type is accepted beside them. The crate root's table is the
//! reader-facing summary, and each extractor's doc carries its own rules, so a change here is
//! mirrored there.
//!
//! `Json`, `Form`, `Bytes`, `BodyStream` and `Multipart` consume the body, so a handler declares at
//! most one of them, checked at compile time. A body over the route's limit fails with 413 before
//! deserialization. Every failure is an `ExtractError`: 400, 413, 415, 422 or 500 by variant,
//! field violations in the problem document's `details`. A body that does not parse is 400, and one
//! that parses and does not fit its type, or fails `Valid`'s rules, is 422.

mod body;
mod de;
mod head;
mod host;
mod path;
mod query;

pub use body::{BodyStream, Form, Json, Multipart};
pub use head::{Header, LastEventId};
pub use host::Host;
pub use path::Path;
pub(crate) use path::PathCheck;
pub use query::Query;
pub(crate) use query::decode as decode_query;
