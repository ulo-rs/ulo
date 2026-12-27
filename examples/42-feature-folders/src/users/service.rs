use ulo::{Dep, injectable};

use crate::infra::Database;

#[injectable]
pub struct UsersService {
    db: Dep<Database>,
}

impl UsersService {
    pub fn names(&self) -> Vec<&'static str> {
        self.db.users.iter().map(|&(_, name)| name).collect()
    }

    pub fn name_of(&self, id: u32) -> Option<&'static str> {
        self.db
            .users
            .iter()
            .find(|user| user.0 == id)
            .map(|user| user.1)
    }
}
