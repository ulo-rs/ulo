use ulo::{Dep, controller, handlers};

use super::@@pascal@@Service;
use super::dto::@@entity@@;

/// RPC patterns under `@@snake@@.`.
#[controller]
pub struct @@pascal@@Rpc {
    service: Dep<@@pascal@@Service>,
}

#[handlers]
impl @@pascal@@Rpc {
    #[ulo_rpc::message("@@snake@@.list")]
    fn list(&self) -> Vec<@@entity@@> {
        self.service.list()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ulo::Dep;

    use super::@@pascal@@Rpc;
    use crate::@@snake@@::@@pascal@@Service;

    #[test]
    fn lists_what_the_service_holds() {
        let controller = @@pascal@@Rpc {
            service: Dep::from_arc(Arc::new(@@pascal@@Service)),
        };

        assert_eq!(controller.list().len(), 1);
    }
}
