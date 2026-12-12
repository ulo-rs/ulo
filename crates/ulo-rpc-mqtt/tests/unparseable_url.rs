//! A url the MQTT link cannot parse is refused where a client takes the link, as `UnusableLink`
//! carrying the parse failure, rather than failing each call `Unavailable`: no retry mends it.
//! Nothing here reaches the network.

use std::error::Error;
use std::sync::Arc;

use ulo_rpc::{Link, RpcClient};
use ulo_rpc_mqtt::Mqtt;
use ulo_runtime_tokio::Tokio;

/// Planted break: `usable` without the parse, which builds every one of these clients.
#[tokio::test]
async fn a_client_on_an_unparseable_url_is_refused_where_it_takes_the_link() {
    for url in ["broker:1883", "bogus://broker", "mqtt://[::1", "mqtt://broker:notaport", "mqtt://"] {
        let refused = match RpcClient::new(Mqtt::url(url), Arc::new(Tokio::current())) {
            Ok(_) => panic!("a client was built on the url {url:?}"),
            Err(refused) => refused,
        };
        assert_eq!(refused.link(), Mqtt::NAME);
        let cause = refused.source().expect("the refusal carries its cause").to_string();
        assert!(cause.contains("the MQTT link's url does not parse"), "the refusal of {url:?} does not say the url does not parse: {cause}");
    }
}
