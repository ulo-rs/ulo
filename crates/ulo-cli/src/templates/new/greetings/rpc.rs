use serde::{Deserialize, Serialize};
use ulo::{Dep, controller, handlers};
use ulo_rpc::Payload;

use super::GreetingsService;

#[derive(Debug, Deserialize)]
pub struct Greet {
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct Greeting {
    pub message: String,
}

#[controller]
pub struct GreetingsRpc {
    greetings: Dep<GreetingsService>,
}

#[handlers]
impl GreetingsRpc {
    #[ulo_rpc::message("greetings.greet")]
    async fn greet(&self, request: Payload<Greet>) -> Greeting {
        Greeting {
            message: self.greetings.greet(&request.0.name),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ulo::Dep;
    use ulo_rpc::Payload;

    use super::{Greet, GreetingsRpc};
    use crate::greetings::GreetingsService;

    #[tokio::test]
    async fn greets_the_name_in_the_payload() {
        let controller = GreetingsRpc {
            greetings: Dep::from_arc(Arc::new(GreetingsService)),
        };

        let reply = controller
            .greet(Payload(Greet {
                name: "Ada".to_owned(),
            }))
            .await;

        assert_eq!(reply.message, "Hello, Ada!");
    }
}
