//! A link built on a thread with no tokio runtime current, and given none with `with_handle`,
//! takes the one current at its first use and keeps it. First used on a thread with none, it
//! refuses to connect, whatever runtime the client hands it, and a client built on it is refused
//! where it is built, each naming `.with_handle(..)`, before any I/O.

use std::sync::Arc;

use ulo::Runtime;
use ulo_rpc::{Link, RpcClient};
use ulo_rpc_rabbitmq::RabbitMq;

#[test]
fn a_link_built_outside_a_runtime_and_given_none_refuses_to_connect() {
    assert!(tokio::runtime::Handle::try_current().is_err(), "the test's thread has a tokio runtime current");
    let link = RabbitMq::url("amqp://127.0.0.1:5672");
    // A tokio link spawns on its own handle and ignores the client's runtime, a tokio one included.
    let runtime = tokio::runtime::Builder::new_current_thread().build().expect("a tokio runtime for the client");
    let client_runtime: Arc<dyn Runtime> = Arc::new(ulo_runtime_tokio::Tokio::from_handle(runtime.handle().clone()));
    match futures_executor::block_on(link.connect(&client_runtime)) {
        Ok(_) => panic!("a link with no tokio runtime connected"),
        Err(refused) => assert!(refused.to_string().contains("`.with_handle(..)`"), "the refusal names `.with_handle(..)`: {refused}"),
    }
}

#[test]
fn a_client_on_a_link_built_outside_a_runtime_and_given_none_is_refused_where_it_is_built() {
    assert!(tokio::runtime::Handle::try_current().is_err(), "the test's thread has a tokio runtime current");
    let runtime = tokio::runtime::Builder::new_current_thread().build().expect("a tokio runtime for the client");
    let built = RpcClient::new(RabbitMq::url("amqp://127.0.0.1:5672"), Arc::new(ulo_runtime_tokio::Tokio::from_handle(runtime.handle().clone())));
    match built {
        Ok(_) => panic!("a client was built on a link with no tokio runtime"),
        Err(refused) => assert!(refused.to_string().contains("`.with_handle(..)`"), "the refusal names `.with_handle(..)`: {refused}"),
    }
}

/// The shape of `run(AppModule::new(config), Server::new(..))`, where the link is an argument
/// evaluated before the runtime exists.
#[test]
fn a_link_built_outside_a_runtime_takes_the_one_current_at_its_first_use_and_keeps_it() {
    assert!(tokio::runtime::Handle::try_current().is_err(), "the test's thread has a tokio runtime current");
    let link = RabbitMq::url("amqp://127.0.0.1:5672");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a tokio runtime");
    {
        let _entered = runtime.enter();
        link.usable().expect("a link first used inside a runtime takes it");
    }
    link.usable().expect("the link keeps the runtime it took");
}
