//! An application in feature folders: `app` imports `infra` and one module per feature, and each
//! feature is a module file beside a folder of its parts.

use ulo::{App, AppBuilder};

mod app;
mod infra;
mod orders;
mod users;

pub fn builder() -> AppBuilder {
    App::builder(app::AppModule)
}
