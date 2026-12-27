//! The @@snake@@ feature: its service and the handlers that answer with it.

use ulo::module;

@@modules@@

pub use service::@@pascal@@Service;

#[module(
    providers = [@@pascal@@Service],
    controllers = [
        @@controllers@@,
    ],
    exports = [@@pascal@@Service],
)]
pub struct @@pascal@@Module;
