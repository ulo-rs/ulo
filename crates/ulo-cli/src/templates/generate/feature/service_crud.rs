use std::sync::{Mutex, MutexGuard, PoisonError};

use ulo::injectable;

use super::dto::{New@@entity@@, Update@@entity@@, @@entity@@};
use super::error::@@pascal@@Error;

#[derive(Default)]
struct Entries {
    last_id: u64,
    all: Vec<@@entity@@>,
}

/// What the @@snake@@ feature does, over a list in memory in place of a store. Injected as
/// `Dep<@@pascal@@Service>`.
#[injectable]
#[derive(Default)]
pub struct @@pascal@@Service {
    #[construct(default)]
    entries: Mutex<Entries>,
}

impl @@pascal@@Service {
    pub fn list(&self) -> Vec<@@entity@@> {
        self.entries().all.clone()
    }

    pub fn find(&self, id: u64) -> Result<@@entity@@, @@pascal@@Error> {
        let entries = self.entries();
        let found = entries.all.iter().find(|entry| entry.id == id);
        found.cloned().ok_or(@@pascal@@Error::NotFound(id))
    }

    pub fn create(&self, input: New@@entity@@) -> @@entity@@ {
        let mut entries = self.entries();
        entries.last_id += 1;
        let created = @@entity@@ {
            id: entries.last_id,
            name: input.name,
        };
        entries.all.push(created.clone());
        created
    }

    pub fn update(
        &self,
        id: u64,
        change: Update@@entity@@,
    ) -> Result<@@entity@@, @@pascal@@Error> {
        let mut entries = self.entries();
        let found = entries.all.iter_mut().find(|entry| entry.id == id);
        let entry = found.ok_or(@@pascal@@Error::NotFound(id))?;
        if let Some(name) = change.name {
            entry.name = name;
        }
        Ok(entry.clone())
    }

    pub fn remove(&self, id: u64) -> Result<@@entity@@, @@pascal@@Error> {
        let mut entries = self.entries();
        let found = entries.all.iter().position(|entry| entry.id == id);
        let at = found.ok_or(@@pascal@@Error::NotFound(id))?;
        Ok(entries.all.remove(at))
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_is_created_until_it_is_removed() {
        let service = @@pascal@@Service::default();
        let created = service.create(New@@entity@@ {
            name: "Ada".to_owned(),
        });
        let change = Update@@entity@@ {
            name: Some("Grace".to_owned()),
        };

        let updated = service.update(created.id, change).expect("it is there");
        assert_eq!(updated.name, "Grace");
        assert_eq!(service.list().len(), 1);

        service.remove(created.id).expect("it is there");
        assert!(matches!(
            service.find(created.id),
            Err(@@pascal@@Error::NotFound(_))
        ));
    }
}
