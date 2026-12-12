// A handler's `Result` whose `Err` type is only `Serialize` is refused; answering it as data
// would send a failure to the caller as a success.
// Refused at: the handler's call, naming the `Err` type.
use serde::Serialize;
use ulo::{controller, handlers};

#[derive(Serialize)]
struct Denied {
    why: String,
}

#[controller]
struct Calls;

#[handlers]
#[ulo_ws::gateway(path = "/notes")]
impl Calls {
    #[ulo_ws::message("notes.call")]
    async fn call(&self) -> Result<String, Denied> {
        Err(Denied { why: "no".into() })
    }
}

fn main() {}
