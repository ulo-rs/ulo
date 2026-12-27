//! The orders feature. It imports `UsersModule` to name the user behind each order.

use ulo::module;

use crate::users::UsersModule;

mod http;
mod service;

pub use service::OrdersService;

#[module(
    imports = [UsersModule],
    providers = [OrdersService],
    controllers = [
        http::OrdersHttp,
    ],
)]
pub struct OrdersModule;
