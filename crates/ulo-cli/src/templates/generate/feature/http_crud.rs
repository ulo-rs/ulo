use ulo::{Dep, controller, handlers};
use ulo_http::{Created, Json, NoContent, Path};

use super::@@pascal@@Service;
use super::dto::{New@@entity@@, Update@@entity@@, @@entity@@};
use super::error::@@pascal@@Error;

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

    #[ulo_http::get("/@@route@@/{id}")]
    fn find(&self, id: Path<u64>) -> Result<Json<@@entity@@>, @@pascal@@Error> {
        self.service.find(id.0).map(Json)
    }

    #[ulo_http::post("/@@route@@")]
    fn create(&self, input: Json<New@@entity@@>) -> Created<Json<@@entity@@>> {
        let created = self.service.create(input.0);
        Created::at(format!("/@@route@@/{}", created.id), Json(created))
    }

    #[ulo_http::patch("/@@route@@/{id}")]
    fn update(
        &self,
        id: Path<u64>,
        change: Json<Update@@entity@@>,
    ) -> Result<Json<@@entity@@>, @@pascal@@Error> {
        self.service.update(id.0, change.0).map(Json)
    }

    #[ulo_http::delete("/@@route@@/{id}")]
    fn remove(&self, id: Path<u64>) -> Result<NoContent, @@pascal@@Error> {
        self.service.remove(id.0)?;
        Ok(NoContent)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ulo::Dep;
    use ulo_http::Json;

    use super::@@pascal@@Http;
    use crate::@@snake@@::dto::New@@entity@@;

    #[test]
    fn creates_an_entry_the_list_then_holds() {
        let controller = @@pascal@@Http {
            service: Dep::from_arc(Arc::default()),
        };

        controller.create(Json(New@@entity@@ {
            name: "Ada".to_owned(),
        }));

        assert_eq!(controller.list().0.len(), 1);
    }
}
