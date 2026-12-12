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
impl Calls {
    #[ulo_rpc::message("notes.call")]
    async fn call(&self) -> Result<String, Denied> {
        Err(Denied { why: "no".into() })
    }
}

fn main() {}
