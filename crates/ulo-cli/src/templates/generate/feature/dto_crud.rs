use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize)]
pub struct @@entity@@ {
    pub id: u64,
    pub name: String,
}

/// What a caller sends to create one.
#[derive(Debug, Deserialize)]
pub struct New@@entity@@ {
    pub name: String,
}

/// What a caller sends to change one. A field left out stays as it is.
#[derive(Debug, Deserialize)]
pub struct Update@@entity@@ {
    pub name: Option<String>,
}
