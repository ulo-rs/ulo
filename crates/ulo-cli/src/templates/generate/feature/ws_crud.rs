use serde::Deserialize;
use ulo::{Dep, controller, handlers};
use ulo_ws::Payload;

use super::@@pascal@@Service;
use super::dto::{New@@entity@@, Update@@entity@@, @@entity@@};
use super::error::@@pascal@@Error;

/// The payload of `update`.
#[derive(Debug, Deserialize)]
pub struct @@entity@@Change {
    pub id: u64,
    pub change: Update@@entity@@,
}

/// A WebSocket gateway at `/ws/@@route@@`, on the HTTP server's port.
#[controller]
pub struct @@pascal@@Ws {
    service: Dep<@@pascal@@Service>,
}

#[handlers]
#[ulo_ws::gateway(path = "/ws/@@route@@")]
impl @@pascal@@Ws {
    #[ulo_ws::message("list")]
    fn list(&self) -> Vec<@@entity@@> {
        self.service.list()
    }

    #[ulo_ws::message("find")]
    fn find(&self, id: Payload<u64>) -> Result<@@entity@@, @@pascal@@Error> {
        self.service.find(id.0)
    }

    #[ulo_ws::message("create")]
    fn create(&self, input: Payload<New@@entity@@>) -> @@entity@@ {
        self.service.create(input.0)
    }

    #[ulo_ws::message("update")]
    fn update(
        &self,
        input: Payload<@@entity@@Change>,
    ) -> Result<@@entity@@, @@pascal@@Error> {
        self.service.update(input.0.id, input.0.change)
    }

    #[ulo_ws::message("delete")]
    fn remove(&self, id: Payload<u64>) -> Result<@@entity@@, @@pascal@@Error> {
        self.service.remove(id.0)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ulo::Dep;
    use ulo_ws::Payload;

    use super::@@pascal@@Ws;
    use crate::@@snake@@::dto::New@@entity@@;

    #[test]
    fn creates_an_entry_the_list_then_holds() {
        let controller = @@pascal@@Ws {
            service: Dep::from_arc(Arc::default()),
        };

        controller.create(Payload(New@@entity@@ {
            name: "Ada".to_owned(),
        }));

        assert_eq!(controller.list().len(), 1);
    }
}
