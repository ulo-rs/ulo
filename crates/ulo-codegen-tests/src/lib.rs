//! The generated code of the protos `build.rs` compiles through `ulo-build`: messages, clients,
//! the method markers `#[ulo_grpc::method]` names, and a file descriptor set the reflection tests
//! read.
//!
//! The tests in `tests/` are the integration suite of the attribute macros and the transports they
//! generate for: gRPC calls served and made through this generated code, and the same handler
//! forms on HTTP, WebSocket and RPC. `tests/ui` holds the programs the attributes must refuse to
//! compile, run by `tests/compile_fail.rs`. `fixtures/` holds the `community-*` crates, each
//! written as an outside user writes one and tested as its own workspace in CI, and `editor`, the
//! crate `scripts/editor_probe.py` opens in rust-analyzer.
//!
//! The crate is never published. It is a crate of its own because the library is the generated
//! code alone: its manifest lists no `prost`, `prost-types`, `tonic` or `tonic-prost`, so it
//! compiling shows the code `ulo-build` writes reaches them through `ulo-grpc`'s re-exports.

/// The package `codegen.v1`, a service with a method of each call shape and a
/// second service beside it.
pub mod pb {
    ulo_grpc::include_proto!("codegen.v1");
}

/// The package `codegen.probe.v1`: well-known types, the reply forms around a stream and a
/// message, deadlines, and a service behind enhancers.
pub mod probe {
    ulo_grpc::include_proto!("codegen.probe.v1");
}

/// A proto with no `package`, which prost writes to `_.rs`.
pub mod bare {
    ulo_grpc::include_proto!("_");
}

/// Services named after Rust keywords, whose marker modules are raw identifiers.
pub mod keywords {
    ulo_grpc::include_proto!("codegen.keywords.v1");
}
