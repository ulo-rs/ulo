use ulo::{Dep, controller, handlers};
use ulo_grpc::Message;

use super::GreetingsService;

mod pb {
    ulo_grpc::include_proto!("greetings.v1");
}

#[controller]
pub struct GreetingsGrpc {
    greetings: Dep<GreetingsService>,
}

#[handlers]
impl GreetingsGrpc {
    #[ulo_grpc::method(pb::greetings::Greet)]
    fn greet(&self, request: Message<pb::GreetRequest>) -> pb::GreetReply {
        pb::GreetReply {
            message: self.greetings.greet(&request.0.name),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ulo::Dep;
    use ulo_grpc::Message;

    use super::{GreetingsGrpc, pb};
    use crate::greetings::GreetingsService;

    #[test]
    fn greets_the_name_in_the_request() {
        let controller = GreetingsGrpc {
            greetings: Dep::from_arc(Arc::new(GreetingsService)),
        };

        let reply = controller.greet(Message(pb::GreetRequest {
            name: "Ada".to_owned(),
        }));

        assert_eq!(reply.message, "Hello, Ada!");
    }
}
