//! A url the NATS link cannot parse is refused where a client takes the link, as `UnusableLink`
//! carrying the parse failure, rather than failing each call `Unavailable`: no retry mends it.
//! Nothing here reaches the network.

use std::error::Error;
use std::sync::Arc;

use ulo_rpc::{Link, RpcClient};
use ulo_rpc_nats::Nats;
use ulo_runtime_tokio::Tokio;

/// Planted break: `usable` without the parse, which builds every one of these clients.
#[tokio::test]
async fn a_client_on_an_unparseable_url_is_refused_where_it_takes_the_link() {
    for (url, why) in [("nats://[::1", "does not parse"), ("nats://broker:notaport", "does not parse"), (" , ", "names no server")] {
        let refused = match RpcClient::new(Nats::url(url), Arc::new(Tokio::current())) {
            Ok(_) => panic!("a client was built on the url {url:?}"),
            Err(refused) => refused,
        };
        assert_eq!(refused.link(), Nats::NAME);
        let cause = refused.source().expect("the refusal carries its cause").to_string();
        assert!(cause.contains(why), "the refusal of {url:?} does not say the url {why}: {cause}");
    }
}
