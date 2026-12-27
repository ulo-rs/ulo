use ulo::{Dep, controller, handlers};
use ulo_http::Json;

use super::@@pascal@@Service;
use super::dto::@@entity@@;

/// HTTP routes under `/@@route@@`.
#[controller]
pub struct @@pascal@@Http {
    service: Dep<@@pascal@@Service>,
}

#[handlers]
impl @@pascal@@Http {
    #[ulo_http::get("/@@route@@")]
    fn list(&self) -> Json<Vec<@@entity@@>> {
        Json(self.service.list())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ulo::Dep;

    use super::@@pascal@@Http;
    use crate::@@snake@@::@@pascal@@Service;

    #[test]
    fn lists_what_the_service_holds() {
        let controller = @@pascal@@Http {
            service: Dep::from_arc(Arc::new(@@pascal@@Service)),
        };

        assert_eq!(controller.list().0.len(), 1);
    }
}
