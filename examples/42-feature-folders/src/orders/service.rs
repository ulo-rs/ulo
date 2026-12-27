use ulo::{Dep, injectable};

use crate::infra::Database;
use crate::users::UsersService;

#[injectable]
pub struct OrdersService {
    db: Dep<Database>,
    users: Dep<UsersService>,
}

impl OrdersService {
    pub fn summaries(&self) -> Vec<String> {
        self.db
            .orders
            .iter()
            .filter_map(|&(user, item)| Some(format!("{item} for {}", self.users.name_of(user)?)))
            .collect()
    }
}
