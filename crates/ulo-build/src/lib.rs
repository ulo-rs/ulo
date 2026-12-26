//! `build.rs` code generation for `ulo-grpc`: compiles `.proto` files into the messages (prost), a
//! client per service (tonic), and one method marker per RPC, the `ulo_grpc::Method` type a handler
//! binds to with `#[ulo_grpc::method(..)]`. No server trait is generated: handlers bind to the
//! markers, and the server calls them by path.
//!
//! Start from [`configure`]. The crate is a build dependency; the generated code is read with
//! `ulo_grpc::include_proto!`:
//!
//! ```toml
//! [dependencies]
//! ulo-grpc = "=0.1.0-alpha.4"
//!
//! [build-dependencies]
//! ulo-build = "=0.1.0-alpha.4"
//! ```
//!
//! ```no_run
//! // build.rs
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     ulo_build::configure().compile(&["proto/users.proto"], &["proto"])?;
//!     println!("cargo::rerun-if-changed=proto");
//!     Ok(())
//! }
//! ```
//!
//! One file is written per protobuf package, `$OUT_DIR/<package>.rs`, which
//! `ulo_grpc::include_proto!("<package>")` includes. Files with no `package` share `_.rs`, included
//! as `include_proto!("_")`. For `service UserService` with the method
//! `GetUser` in the package `users.v1` it holds the messages, the client module
//! `user_service_client` with `UserServiceClient`, and the marker module `user_service`:
//!
//! ```text
//! pub mod user_service {
//!     pub struct GetUser;
//!     impl ::ulo_grpc::Method for GetUser {
//!         const PATH: &'static str = "/users.v1.UserService/GetUser";
//!         const SHAPE: ::ulo_grpc::Shape = ::ulo_grpc::Shape::Unary;
//!         type Request = super::GetUserRequest;
//!         type Response = super::User;
//!     }
//! }
//! impl ::ulo_grpc::GrpcClient for user_service_client::UserServiceClient<::ulo_grpc::tonic::transport::Channel> { .. }
//! ```
//!
//! A marker is named after the RPC in UpperCamelCase, and its module after the service in
//! snake_case, as tonic names its client module without the `_client` suffix. A module name that
//! is a Rust keyword is written as a raw identifier, `r#match`; `self`, `super` and `crate` gain a
//! trailing `_`. `google.protobuf.Empty` is `()`, and the other well-known types are the types of
//! `ulo_grpc::prost_types`.
//!
//! # Features
//!
//! - `vendored-protoc` (default): a `protoc` binary and the well-known `.proto` includes shipped
//!   with the crate, so no system `protoc` is needed. A `PROTOC` environment variable wins over
//!   it. Without the feature, prost-build finds `protoc` through `PROTOC` or the `PATH`.
//!
//! The generated code reaches `prost`, `prost-types`, `tonic` and `tonic-prost` through
//! `ulo-grpc`'s re-exports, so the crate running the build step names none of them in its
//! manifest. prost-build writes `::ulo_grpc::prost` and `::ulo_grpc::prost_types` paths, and the
//! codec is `::ulo_grpc::__private::ProstCodec`. tonic-build writes bare `tonic::` paths with no
//! setting for them, so the client code it writes is parsed with `syn` and each module in it gains
//! `use ::ulo_grpc::tonic;` as its first item, whatever lines tonic-build writes around it.

#![warn(missing_docs)]

mod markers;

use std::io;
use std::path::{Path, PathBuf};

use crate::markers::Markers;

/// The build step's configuration, from [`configure`]; [`compile`](Self::compile) runs it.
#[derive(Clone, Debug)]
pub struct Builder {
    pub(crate) out_dir: Option<PathBuf>,
    pub(crate) file_descriptor_set_path: Option<PathBuf>,
    pub(crate) build_client: bool,
}

/// The build step with every setting at its default: clients generated, written to `OUT_DIR`, no
/// descriptor set. Call it from a build script.
pub fn configure() -> Builder {
    Builder { out_dir: None, file_descriptor_set_path: None, build_client: true }
}

impl Builder {
    /// Where the generated files go; `OUT_DIR` unless set. `ulo_grpc::include_proto!` reads
    /// `OUT_DIR`, so code written elsewhere is included with `include!` by path.
    pub fn out_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.out_dir = Some(dir.as_ref().to_owned());
        self
    }

    /// Writes the encoded file descriptor set of every compiled file here, and ends each
    /// package's generated file with `pub const FILE_DESCRIPTOR_SET: &[u8]`, an `include_bytes!` of
    /// it, which `ulo_grpc::Server::file_descriptor_set` takes for reflection. A relative path is
    /// taken from the directory the build script runs in, the package's root. Unset, no set is
    /// written and no constant generated.
    pub fn file_descriptor_set_path(mut self, path: impl AsRef<Path>) -> Self {
        self.file_descriptor_set_path = Some(path.as_ref().to_owned());
        self
    }

    /// Whether a client is generated per service; `true` unless set. A client gets the
    /// `ulo_grpc::GrpcClient` impl `GrpcClientModule` builds it through. The markers are written
    /// either way.
    pub fn build_client(mut self, enabled: bool) -> Self {
        self.build_client = enabled;
        self
    }

    /// Compiles `protos`, each found under one of `includes`, writing the messages, the clients and
    /// the method markers. With `vendored-protoc` and no `PROTOC`, the well-known types' directory
    /// is added to `includes`.
    ///
    /// It prints no `cargo::rerun-if-changed` line, so cargo reruns the build script whenever any
    /// file of the package changes; the script prints its own for the proto directory to narrow
    /// that.
    ///
    /// # Errors
    ///
    /// An [`io::Error`] when no output directory is set and `OUT_DIR` is not, outside a build
    /// script; when the vendored `protoc` is not available for the host; when the current
    /// directory cannot be read to resolve a relative descriptor set path; when `protoc` cannot be
    /// run or fails, a syntax error or an import not found among `includes`, its message in the
    /// error; and when a generated file cannot be written.
    pub fn compile(self, protos: &[impl AsRef<Path>], includes: &[impl AsRef<Path>]) -> io::Result<()> {
        let out_dir = match self.out_dir {
            Some(dir) => dir,
            None => std::env::var_os("OUT_DIR").map(PathBuf::from).ok_or_else(|| {
                io::Error::other("`ulo_build::configure().compile(..)` writes to `OUT_DIR`, which cargo sets only for a build script; set `out_dir` elsewhere")
            })?,
        };
        #[cfg_attr(not(feature = "vendored-protoc"), allow(unused_mut))]
        let mut includes: Vec<PathBuf> = includes.iter().map(|include| include.as_ref().to_owned()).collect();
        let mut config = prost_build::Config::new();
        config.out_dir(&out_dir);
        config.prost_path("::ulo_grpc::prost").prost_types_path("::ulo_grpc::prost_types");

        #[cfg(feature = "vendored-protoc")]
        if std::env::var_os("PROTOC").is_none() {
            let protoc = protoc_bin_vendored::protoc_bin_path().map_err(|error| io::Error::other(format!("vendored protoc: {error}")))?;
            config.protoc_executable(protoc);
            let well_known = protoc_bin_vendored::include_path().map_err(|error| io::Error::other(format!("vendored protoc: {error}")))?;
            includes.push(well_known);
        }

        // `include_bytes!` resolves a relative path against the generated file, in `OUT_DIR`, not
        // against the package, so the path the markers write is made absolute first.
        let descriptor = match self.file_descriptor_set_path {
            Some(path) if path.is_relative() => Some(std::env::current_dir()?.join(path)),
            other => other,
        };
        if let Some(path) = &descriptor {
            config.file_descriptor_set_path(path);
        }

        let tonic = tonic_prost_build::configure()
            .build_client(self.build_client)
            .build_server(false)
            .codec_path("::ulo_grpc::__private::ProstCodec")
            .service_generator();
        config.service_generator(Box::new(Markers { tonic, build_client: self.build_client, descriptor }));
        config.compile_protos(protos, &includes)
    }
}
