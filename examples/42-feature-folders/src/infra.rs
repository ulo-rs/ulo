use ulo::module;

/// In-memory rows in place of a connection pool.
pub struct Database {
    /// `(id, name)`
    pub users: Vec<(u32, &'static str)>,
    /// `(user id, item)`
    pub orders: Vec<(u32, &'static str)>,
}

impl Database {
    fn seeded() -> Self {
        Database {
            users: vec![(1, "Ada"), (2, "Grace")],
            orders: vec![(2, "compiler"), (1, "keyboard")],
        }
    }
}

/// Global: every feature may inject what it exports without importing it.
#[module(global, providers = [Database::seeded()], exports = [Database])]
pub struct Infra;
