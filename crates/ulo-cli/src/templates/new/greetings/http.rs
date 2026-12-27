use serde::Serialize;
use ulo::{Dep, controller, handlers};
use ulo_http::{Json, Path};

use super::GreetingsService;

#[derive(Debug, Serialize)]
pub struct Greeting {
    pub message: String,
}

#[controller]
pub struct GreetingsHttp {
    greetings: Dep<GreetingsService>,
}

#[handlers]
impl GreetingsHttp {
    #[ulo_http::get("/greetings/{name}")]
    fn greet(&self, name: Path<String>) -> Json<Greeting> {
        Json(Greeting {
            message: self.greetings.greet(&name.0),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ulo::Dep;
    use ulo_http::Path;

    use super::GreetingsHttp;
    use crate::greetings::GreetingsService;

    #[test]
    fn greets_the_name_in_the_path() {
        let controller = GreetingsHttp {
            greetings: Dep::from_arc(Arc::new(GreetingsService)),
        };

        let reply = controller.greet(Path("Ada".to_owned()));

        assert_eq!(reply.0.message, "Hello, Ada!");
    }
}
