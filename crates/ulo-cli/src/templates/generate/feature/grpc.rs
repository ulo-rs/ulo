use ulo::{Dep, controller, handlers};
use ulo_grpc::Message;

use super::@@pascal@@Service;
use super::dto::@@entity@@;

mod pb {
    ulo_grpc::include_proto!("@@snake@@.v1");
}

/// gRPC methods of `@@snake@@.v1.@@pascal@@`, declared in `proto/@@snake@@.proto`.
#[controller]
pub struct @@pascal@@Grpc {
    service: Dep<@@pascal@@Service>,
}

#[handlers]
impl @@pascal@@Grpc {
    #[ulo_grpc::method(pb::@@module@@::List)]
    fn list(&self, _request: Message<pb::ListRequest>) -> pb::ListReply {
        let items = self.service.list().into_iter().map(Into::into);
        pb::ListReply {
            items: items.collect(),
        }
    }
}

impl From<@@entity@@> for pb::@@message@@ {
    fn from(found: @@entity@@) -> Self {
        pb::@@message@@ {
            id: found.id,
            name: found.name,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ulo::Dep;
    use ulo_grpc::Message;

    use super::{@@pascal@@Grpc, pb};
    use crate::@@snake@@::@@pascal@@Service;

    #[test]
    fn lists_what_the_service_holds() {
        let controller = @@pascal@@Grpc {
            service: Dep::from_arc(Arc::new(@@pascal@@Service)),
        };

        let reply = controller.list(Message(pb::ListRequest {}));

        assert_eq!(reply.items.len(), 1);
    }
}
