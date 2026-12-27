//! The greetings feature: its service and the handlers that answer with it.

use ulo::module;

@@modules@@

pub use service::GreetingsService;

#[module(
    providers = [GreetingsService],
    controllers = [
@@controllers@@    ],
    exports = [GreetingsService],
)]
pub struct GreetingsModule;
