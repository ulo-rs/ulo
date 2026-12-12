//! A method in a `#[handlers]` impl carrying only a tool attribute, `tracing`'s `instrument` or a
//! language attribute that is no transport's stays a plain method. The impl compiles and the helpers are callable; read
//! as a transport attribute, either would fail the impl with "no transport attribute read this
//! handler's enhancers".

use ulo::{controller, handlers};

#[controller]
struct Notes;

#[handlers]
impl Notes {
    #[ulo_http::get("/notes")]
    async fn list(&self) -> String {
        self.label()
    }

    #[rustfmt::skip]
    fn skipped(&self) -> u8 { 1 }

    #[cold]
    fn cold_path(&self) -> u8 {
        3
    }

    #[forbid(unsafe_code)]
    #[tracing::instrument(skip_all)]
    fn traced(&self) -> u8 {
        5
    }

    fn label(&self) -> String {
        format!("{}", self.skipped() + self.cold_path() + self.traced())
    }
}

#[test]
fn helpers_with_tool_and_language_attributes_stay_plain_methods() {
    assert_eq!(Notes.label(), "9");
}
