use ulo::module;

use crate::infra::Infra;
use crate::orders::OrdersModule;
use crate::users::UsersModule;

/// The root module: `Infra`, then one import per feature.
#[module(imports = [Infra, UsersModule, OrdersModule])]
pub struct AppModule;
