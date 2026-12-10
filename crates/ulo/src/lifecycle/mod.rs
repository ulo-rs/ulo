//! The lifecycle: the phase machine ([`phase`]), the bounded runner every hook, construction and
//! readiness check goes through ([`run`]), the connect walk ([`connect`]) and the shutdown
//! sequence ([`shutdown`]). `App` and `AppHandle` drive them; nothing here is public.

pub(crate) mod connect;
pub(crate) mod phase;
pub(crate) mod run;
pub(crate) mod shutdown;
