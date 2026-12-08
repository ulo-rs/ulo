//! A test-only crate holding `tests/smol_drop.rs` and nothing else; it is never published and
//! nothing depends on it.
//!
//! The test builds SQLx with `runtime-smol` beside `runtime-tokio`, as feature unification can
//! build it in an application, and checks where a `PoolConnection` dropped on a thread with no tokio
//! context returns to its pool: on smol's global executor. The test is a crate of its own because a
//! `runtime-smol` dev-dependency of `ulo-db-sqlx` would unify into every test target there, and
//! those would no longer build SQLx as production does.
