//! The users feature. Other features see `UsersService` and nothing else of it.

use ulo::module;

mod http;
mod service;

pub use service::UsersService;

#[module(
    providers = [UsersService],
    controllers = [
        http::UsersHttp,
    ],
    exports = [UsersService],
)]
pub struct UsersModule;
