//! Every attribute and derive macro the framework exports, expanded as a user's crate expands
//! them, so CI's `cargo clippy -p ulo-macro-lints --all-targets --no-deps -- -D warnings` fails on
//! the first lint generated code trips. Nothing here runs: each item exists to be expanded, and
//! the hand-written bodies are as small as the macros allow, so a warning names generated code.
//! The crate is never published and nothing depends on it. It holds the expansions apart from any
//! framework crate, so the clippy run reports the generated code alone.
//!
//! The handlers cover the forms each transport's attribute expands differently: sync and `async`,
//! a plain value, a `Result` and a stream, the body-consuming parameters, the three enhancer
//! spellings (a type, `value = ..`, `with = || ..`) at both tiers, `#[meta]`, and parameters behind
//! a `#[cfg]` that is off and one that is on. `self: Arc<Self>` is written on an HTTP and an RPC
//! handler. The generic controller, the controller declared inside a fn body and the two written
//! by a `macro_rules!` macro are HTTP's alone. Each transport has a handler taking `Dep<dyn Timer>`
//! and `Dep<dyn Runtime>`, and HTTP one taking `Json<Cow<'static, str>>`: parameter types carrying
//! a lifetime, whose handler futures are `Send` only through the `+ Send` each
//! `ulo_transport::__private::Param` impl writes on `extract`.

pub mod derives;
pub mod di;
pub mod enhancers;
pub mod grpc;
pub mod http;
pub mod rpc;
pub mod ws;

/// The package `lints.v1`: one method per call shape. The module is named as the service, so the
/// marker module `ulo-build` writes is `lints::lints`.
pub mod lints {
    ulo_grpc::include_proto!("lints.v1");
}

/// The root module, `#[module]` over a controller of each transport and [`di`]'s injectables.
#[ulo::module(
    imports = [ulo_ws::WsModule::for_root()],
    controllers = [
        http::Pages,
        http::Generic<u8>,
        ws::Chat,
        rpc::Orders,
        grpc::LintsService,
    ],
    providers = [di::Store, di::Clock, di::Named, di::Defaulted, di::GatedCtor, di::GatedFields, di::GatedTuple],
    exports = [di::Store],
)]
pub struct AppModule;
