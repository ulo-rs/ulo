use ulo::{Dep, controller, handlers};
use ulo_grpc::Message;

use super::@@pascal@@Service;
use super::dto::{New@@entity@@, Update@@entity@@, @@entity@@};
use super::error::@@pascal@@Error;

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

    #[ulo_grpc::method(pb::@@module@@::Find)]
    fn find(
        &self,
        request: Message<pb::FindRequest>,
    ) -> Result<pb::@@message@@, @@pascal@@Error> {
        self.service.find(request.0.id).map(Into::into)
    }

    #[ulo_grpc::method(pb::@@module@@::Create)]
    fn create(&self, request: Message<pb::CreateRequest>) -> pb::@@message@@ {
        let input = New@@entity@@ {
            name: request.0.name,
        };
        self.service.create(input).into()
    }

    #[ulo_grpc::method(pb::@@module@@::Update)]
    fn update(
        &self,
        request: Message<pb::UpdateRequest>,
    ) -> Result<pb::@@message@@, @@pascal@@Error> {
        let change = Update@@entity@@ {
            name: request.0.name,
        };
        self.service.update(request.0.id, change).map(Into::into)
    }

    #[ulo_grpc::method(pb::@@module@@::Delete)]
    fn remove(
        &self,
        request: Message<pb::DeleteRequest>,
    ) -> Result<pb::@@message@@, @@pascal@@Error> {
        self.service.remove(request.0.id).map(Into::into)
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

    #[test]
    fn creates_an_entry_the_list_then_holds() {
        let controller = @@pascal@@Grpc {
            service: Dep::from_arc(Arc::default()),
        };

        controller.create(Message(pb::CreateRequest {
            name: "Ada".to_owned(),
        }));

        let reply = controller.list(Message(pb::ListRequest {}));
        assert_eq!(reply.items.len(), 1);
    }
}
