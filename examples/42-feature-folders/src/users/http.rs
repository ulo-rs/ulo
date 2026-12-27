use ulo::{Dep, controller, handlers};
use ulo_http::Json;

use super::UsersService;

#[controller]
pub struct UsersHttp {
    users: Dep<UsersService>,
}

#[handlers]
impl UsersHttp {
    #[ulo_http::get("/users")]
    fn list(&self) -> Json<Vec<&'static str>> {
        Json(self.users.names())
    }
}
