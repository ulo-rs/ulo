use ulo::injectable;

use super::dto::@@entity@@;

/// What the @@snake@@ feature does. Injected as `Dep<@@pascal@@Service>`.
#[injectable]
pub struct @@pascal@@Service;

impl @@pascal@@Service {
    /// One example entry, in place of what a store would hold.
    pub fn list(&self) -> Vec<@@entity@@> {
        vec![@@entity@@ {
            id: 1,
            name: "example".to_owned(),
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::@@pascal@@Service;

    #[test]
    fn lists_the_example() {
        assert_eq!(@@pascal@@Service.list().len(), 1);
    }
}
