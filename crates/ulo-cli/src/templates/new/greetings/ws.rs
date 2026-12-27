use serde::{Deserialize, Serialize};
use ulo::{Dep, controller, handlers};
use ulo_ws::Payload;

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
pub struct GreetingsWs {
    greetings: Dep<GreetingsService>,
}

#[handlers]
#[ulo_ws::gateway(path = "/ws")]
impl GreetingsWs {
    #[ulo_ws::message("greet")]
    fn greet(&self, request: Payload<Greet>) -> Greeting {
        Greeting {
            message: self.greetings.greet(&request.0.name),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ulo::Dep;
    use ulo_ws::Payload;

    use super::{Greet, GreetingsWs};
    use crate::greetings::GreetingsService;

    #[test]
    fn greets_the_name_in_the_message() {
        let gateway = GreetingsWs {
            greetings: Dep::from_arc(Arc::new(GreetingsService)),
        };

        let reply = gateway.greet(Payload(Greet {
            name: "Ada".to_owned(),
        }));

        assert_eq!(reply.message, "Hello, Ada!");
    }
}
