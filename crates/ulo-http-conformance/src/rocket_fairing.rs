//! [`RoutingFairing`], which copies `Routing` from rocket's request-local cache onto the response
//! header the suite reads, since rocket's `Response` carries no extensions for a middleware to read
//! it from. Behind the `rocket` feature.

use rocket::fairing::{Fairing, Info, Kind};
use rocket::{Request, Response};
use ulo_http::Routing;

use crate::{ROUTING_HEADER, routing_label};

/// The fairing a rocket host attaches to its `Rocket<Build>` in its conformance host, in place of
/// the middleware other hosts write. It reads the `Option<Routing>` the rocket adapter caches per
/// request and writes [`ROUTING_HEADER`] from it; a response the app did not give finds `None` and
/// gets no header. Needs the `rocket` feature.
#[derive(Clone, Copy, Debug, Default)]
pub struct RoutingFairing;

#[rocket::async_trait]
impl Fairing for RoutingFairing {
    fn info(&self) -> Info {
        Info { name: "ulo routing", kind: Kind::Response }
    }

    async fn on_response<'r>(&self, req: &'r Request<'_>, res: &mut Response<'r>) {
        if let Some(routing) = req.local_cache(|| None::<Routing>) {
            res.set_raw_header(ROUTING_HEADER, routing_label(routing));
        }
    }
}
