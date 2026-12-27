use ulo::{Dep, controller, handlers};
use ulo_http::Json;

use super::OrdersService;

#[controller]
pub struct OrdersHttp {
    orders: Dep<OrdersService>,
}

#[handlers]
impl OrdersHttp {
    #[ulo_http::get("/orders")]
    fn list(&self) -> Json<Vec<String>> {
        Json(self.orders.summaries())
    }
}
