use ulo::{Dep, controller, handlers};

use super::@@pascal@@Service;
use super::dto::@@entity@@;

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
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ulo::Dep;

    use super::@@pascal@@Ws;
    use crate::@@snake@@::@@pascal@@Service;

    #[test]
    fn lists_what_the_service_holds() {
        let controller = @@pascal@@Ws {
            service: Dep::from_arc(Arc::new(@@pascal@@Service)),
        };

        assert_eq!(controller.list().len(), 1);
    }
}
