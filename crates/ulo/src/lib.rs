//! A dependency-injection framework for server applications. Modules declare what they provide,
//! one container builds it, and every transport, HTTP, WebSocket, RPC or gRPC, dispatches its
//! calls into that one graph through one pipeline of guards, interceptors and error handlers.
//!
//! This crate is the core: keys, bindings, injection points, scopes, executions, modules,
//! lifecycle hooks, errors, and the traits a transport implements. It has no async runtime and
//! no socket. A runtime crate, `ulo-runtime-tokio` or `ulo-runtime-smol`, brings the executor,
//! the clock and the signals, as a [`Runtime`], a [`Timer`] and a [`Spawn`] together. A transport
//! crate, `ulo-http-hyper` or `ulo-rpc-nats` for instance, brings the server. The core's own async
//! surface is `std::future` and the [`BoxFuture`] alias.
//!
//! # Cargo.toml
//!
//! ```toml
//! [dependencies]
//! ulo = "=0.1.0-alpha.3"
//! ulo-runtime-tokio = "=0.1.0-alpha.3"
//! # For an HTTP server:
//! ulo-http = "=0.1.0-alpha.3"
//! ulo-http-hyper = "=0.1.0-alpha.3"
//! # For an `async fn main`:
//! tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
//! ```
//!
//! Each crate is pinned with `=`: Cargo takes a later pre-release of the same version for a
//! requirement on an earlier one, and an alpha may break the one before it.
//!
//! One cargo feature, off by default:
//!
//! - `serde`: `Deserialize` for [`Secret<T>`], read as the inner value, so a configuration type
//!   holds a secret field. `ulo-config` enables it.
//!
//! # Where to start
//!
//! - [`module`](macro@module) declares a module: its providers, controllers, imports and exports.
//!   [`ModuleDef`] is the value-level form the macro writes to, for a module built at run time.
//! - [`injectable`] makes a type a provider the container builds. Its fields or constructor
//!   parameters are injection points: [`Dep<T>`] for a binding, [`Many<T>`] for a collection,
//!   [`Ext<T>`] for a value of the current execution, `Option<..>` of each when it may be absent.
//! - [`controller`] and [`handlers`] declare a type whose methods a transport mounts, each method
//!   carrying its transport's attribute, such as `#[ulo_http::get("/")]`. [`guards`],
//!   [`interceptors`], [`error_handlers`] and [`meta`] attach enhancers and metadata to them; the
//!   enhancer traits are [`Guard`], [`Interceptor`] and [`ErrorHandler`].
//! - [`App`] runs an application through its phases: `wire` checks the whole graph,
//!   `connect` builds the singletons and runs their init hooks, `bind` queues a transport's
//!   server and `listen` prepares and binds every queued one, and `serve` runs until the signal
//!   future it is given resolves, then shuts down.
//! - [`TestApp`] wires an application for a test, with bindings or modules replaced.
//! - [`StartupError`] is what the startup phases fail with; its [`WiringErrors`] report lists
//!   every problem in the graph at once. [`LookupError`] is a failed lookup at run time.
//!   [`is_permanent`] and [`is_panic`] classify a failure without matching its shape.
//! - [`Secret`] keeps a credential out of every error report; [`panic`](mod@crate::panic) keeps it out of the
//!   process's panic messages.
//!
//! The guide at <https://ulo-rs.vercel.app/> covers each of these at length.
//! `cargo install ulo-cli --version 0.1.0-alpha.3` then `ulo new my-app` writes a working project,
//! and `examples/` in the repository holds one runnable application per concept.
//!
//! # A first application
//!
//! A module, one controller with one route, and the runtime crate's `run`, which serves it
//! (`examples/01-hello`), with `ulo-http`, `ulo-http-hyper` and `ulo-runtime-tokio` beside `ulo`:
//!
//! ```no_run
//! use ulo::{controller, handlers, module};
//! use ulo_http_hyper::Server;
//!
//! #[controller]
//! pub struct HelloController;
//!
//! #[handlers]
//! impl HelloController {
//!     #[ulo_http::get("/")]
//!     fn hello(&self) -> &'static str {
//!         "Hello, ulo!"
//!     }
//! }
//!
//! #[module(controllers = [HelloController])]
//! pub struct AppModule;
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     ulo_runtime_tokio::run(AppModule, Server::new("127.0.0.1:3000"))?;
//!     Ok(())
//! }
//! ```
//!
//! `run` performs the phases of [`App`]: [`App::builder`] with the runtime, `wire`, `connect`,
//! `bind`, `listen` and `serve` until SIGINT or SIGTERM (Ctrl-C or Ctrl-Close on Windows). An application that sets a builder knob
//! or reads the app between two phases writes them itself.
//!
//! # Without a server
//!
//! A job, a CLI command or a test needs no transport. The same graph is wired and connected, a
//! provider is read with [`App::get`], and [`App::close`] runs the shutdown hooks. The app is
//! driven from an `async fn main`, so this needs `ulo-runtime-tokio` and `tokio` beside `ulo`, and
//! no transport crate:
//!
//! ```
//! use ulo::{App, Dep, Signal, injectable, module};
//! use ulo_runtime_tokio::Tokio;
//!
//! #[injectable]
//! pub struct Greeter;
//!
//! impl Greeter {
//!     pub fn greet(&self, name: &str) -> String {
//!         format!("Hello, {name}!")
//!     }
//! }
//!
//! #[injectable]
//! pub struct Welcome {
//!     greeter: Dep<Greeter>,
//! }
//!
//! #[module(providers = [Greeter, Welcome])]
//! pub struct AppModule;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let app = App::builder(AppModule).runtime(Tokio::current()).wire()?.connect().await?;
//!     let welcome = app.get::<Welcome>().await?;
//!     assert_eq!(welcome.greeter.greet("ulo"), "Hello, ulo!");
//!     app.close(Signal::new("done")).await?;
//!     Ok(())
//! }
//! ```
//!
//! # Depending on `ulo` under another name
//!
//! The macros name this crate as `::ulo`. A crate that depends on it under another name,
//! `framework = { package = "ulo", .. }` in its manifest, writes `extern crate framework as ulo;`
//! at its root for any `ulo` macro to expand.

// The README blocks are compiled, not rendered: the `//!` docs above stay the crate's page.
#![warn(missing_docs)]

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct RootReadmeDoctests;

mod binding;
mod construct;
mod dependency;
mod error;
mod execution;
mod graph;
mod hooks;
mod key;
mod lifecycle;
mod module;
mod redact;
mod resolver;
mod runtime;
mod signal;
mod timer;
mod transport;
mod type_name;

pub mod app;
pub mod panic;
pub mod scope;
pub mod secrets;
pub mod testing;

/// The typestate of a binding handle, the value a registration such as `m.provide::<T>()`
/// returns: the state markers [`Handle`]'s parameters take and the traits that decide which
/// methods exist in each state, so a call that does not apply in the handle's state, such as a
/// second `.timeout(..)` on one item, does not compile. Also the marks on [`Contribute`]'s last
/// parameter: `Plain` on the builder `contribute` returns, `Enhancer` on the one `enhancer`
/// returns, which has no `qualified`.
pub mod handle {
    pub use crate::binding::contribute::{Enhancer, Plain};
    pub use crate::binding::handle::{
        AttemptTimeout, Binding, Contribution, Handle, HookHost, HookItem, Open, ReadyItem, Set,
        SingleBinding, Timeout, Unbounded,
    };
}

#[doc(hidden)]
pub mod __private;

pub use ulo_macros::{construct, controller, error_handlers, guards, handlers, injectable, interceptors, meta, module};

pub use app::{App, AppBuilder, AppHandle, Connected, Phase, Wired};
pub use binding::alias::{Alias, Input};
pub use binding::contribute::Contribute;
pub use binding::factory::{Factory, ShutdownFactory};
pub use binding::handle::Handle;
pub use construct::{Construct, ConstructError};
pub use dependency::{Dep, Dependencies, Ext, FromContainer, Many, Requirement};
pub use error::{
    Closed, ConfigureError, ConfigureErrors, ConnectError, DispatchStage, EndStream, FailureReason, GuardRejected,
    Limit, LoadError, LoadRefusal, LookupError, LookupKind, PanicRecovered, PrepareEntry, PrepareError, Shutdown, ShutdownError,
    Permanent, PreparePanicked, RuntimeMissing, ServeEnd, ShutdownFailure, StartupError, UndeclaredRead, Unreached, is_panic,
    is_permanent,
};
pub use error::wiring::{BoundItem, DifferingSetting, InputOrigin, ModuleSite, WiringError, WiringErrors};
pub use execution::extensions::Extensions;
pub use execution::notify::{Cancelled, Draining};
pub use execution::trace::{TraceContext, TraceMode, TraceOrigin, TraceSource, TraceState};
pub use execution::{CancelReason, ExecOptions, Execution, ExecutionRef, StreamOutcome};
pub use hooks::{
    BeforeApplicationShutdown, HookKind, Hooks, OnApplicationBootstrap, OnApplicationShutdown,
    OnModuleDestroy, OnModuleInit,
};
pub use key::{BindingKind, Key, KeyName};
pub use type_name::TypeName;
pub use module::dynamic::DynamicModule;
pub use module::handle::ModuleRef;
pub use module::keyed::Keyed;
pub use module::meta::Meta;
pub use module::def::{ModuleDef, ModuleHook};
pub use module::{Module, ModuleIdentity, ModuleName, ModuleSettings};
pub use redact::{Redacted, Secret};
pub use resolver::{Entries, Entry, Resolver};
pub use scope::{AllowedIn, HookCapable, Scope, ScopeKind};
pub use runtime::{Runtime, RuntimeTask, Spawn, TaskEnd, TaskHandle, ValueHandle, spawn_blocking_with, spawn_with};
pub use signal::Signal;
pub use timer::{BoxError, BoxFuture, Bound, Cut, Expiry, RUNTIME_SHUT_DOWN, Refused, RuntimeShutDown, Timer, timeout, timeout_at};
pub use transport::controller::{Controller, ControllerHandle, Handlers, Mount, MountedHandler};
pub use transport::enhancer::EnhancerSpec;
pub use transport::handler::{HandlerInfo, HandlerSpec, Shape};
pub use transport::inputs::Inputs;
pub use transport::metadata::{MetaTier, Metadata, TransportMetadata};
pub use transport::next::Next;
pub use transport::pipeline::{LateOutcome, dispatch, dispatch_late, recover};
pub use transport::server::{BoundAddr, DrainToken, InputReader, Mounted, Server, Servers};
pub use transport::{
    AnyErrorHandler, AnyGuard, AnyInterceptor, ErasedErrorHandler, ErasedGuard,
    ErasedInterceptor, ErrorHandler, Guard, Interceptor, Role, Transport,
};
pub use testing::TestApp;
