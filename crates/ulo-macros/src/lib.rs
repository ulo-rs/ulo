//! The attribute macros of `ulo`: `#[injectable]`, `#[controller]`, `#[construct]`, `#[module]`,
//! `#[handlers]`, and the markers `#[guards]`, `#[interceptors]`, `#[error_handlers]` and
//! `#[meta]` that `#[handlers]` reads.
//!
//! An application depends on `ulo` and writes these through its re-exports, `ulo::injectable`
//! and the rest; it does not name this crate in `Cargo.toml`. The crate has no cargo features.
//! A handler's own attribute, `#[ulo_http::get("/")]` or `#[ulo_rpc::message("orders.create")]`,
//! comes from its transport's crate.
//!
//! | Macro | Written on | Writes |
//! | --- | --- | --- |
//! | `#[injectable]` | a struct, or the inherent impl holding its constructor | `impl ulo::Construct` |
//! | `#[controller]` | the same | `impl ulo::Construct` and `impl ulo::Controller` |
//! | `#[construct]` | a constructor fn, or `#[construct(default)]` on a field | nothing: the two above read it |
//! | `#[module]` | a struct | `impl ulo::Module` |
//! | `#[handlers]` | a controller's inherent impl holding its handlers | `impl ulo::Handlers` |
//! | `#[guards]`, `#[interceptors]`, `#[error_handlers]`, `#[meta]` | a `#[handlers]` impl, or one of its handlers | nothing: `#[handlers]` reads them |
//!
//! Each macro expands to an impl of a trait `ulo` exports (`Construct`, `Controller`, `Module`,
//! `Handlers`) whose body calls the value-level API (`ModuleDef`, `Mount`, `EnhancerSpec`), beside
//! compile-time checks through the doc-hidden `ulo::__private`. An integration crate writes those
//! impls by hand.
//!
//! The code the macros write names the core as `::ulo`. A crate depending on `ulo` under another
//! name, `framework = { package = "ulo", .. }`, writes `extern crate framework as ulo;` at its
//! root. A marker the macros read and remove, `#[construct]` and the four `#[handlers]` reads, is
//! written bare or under `ulo`, `#[ulo::guards(..)]`; any other qualifier is a compile error at
//! the attribute.
//!
//! A compile error points at the field, parameter, entry or attribute it is about rather than at
//! the macro invocation.
//!
//! ```
//! use ulo::{App, Dep, injectable, module};
//!
//! #[injectable]
//! struct Greeting {
//!     #[construct(default)]
//!     punctuation: String,
//! }
//!
//! #[injectable]
//! struct Greeter {
//!     greeting: Dep<Greeting>,
//! }
//!
//! impl Greeter {
//!     fn greet(&self, name: &str) -> String {
//!         format!("hello, {name}{}", self.greeting.punctuation)
//!     }
//! }
//!
//! #[module(providers = [Greeting, Greeter], exports = [Greeter])]
//! struct GreetModule;
//!
//! #[module(imports = [GreetModule])]
//! struct AppModule;
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! let app = App::builder(AppModule).wire().unwrap().connect().await.unwrap();
//! assert_eq!(app.get::<Greeter>().await.unwrap().greet("ulo"), "hello, ulo");
//! # }
//! ```

#![warn(missing_docs)]

mod construct;
mod construct_attr;
mod enhancers;
mod handlers;
mod module_attr;
mod shared;

use proc_macro::TokenStream;

/// Declares a type the container builds and injects into others: a provider, listed under a
/// module's `providers`.
///
/// It writes `impl ulo::Construct` for the type, in one of two forms:
///
/// - On a struct, every field is an injection point, read in declaration order, except a field
///   marked `#[construct(default)]`, which is set from `Default::default()`. Named, tuple and unit
///   structs are accepted.
/// - On the type's inherent impl block, the constructor is the fn named `new`, or the one fn
///   marked `#[construct]`. Its parameters are the injection points, each named by a plain
///   identifier; it takes no `self`, may be `async`, and returns `Self` or a
///   `Result<Self, E>` with `E: Into<BoxError>`, an alias of `Result` included. An `Err` fails
///   the construction. The struct itself carries no attribute in this form.
///
/// An injection point's type implements `ulo::FromContainer`: `Dep<T>` (`Dep<T, Q>` for a
/// qualified binding), `Many<T>`, `Ext<T>`, `ModuleRef`, `ExecutionRef`, or an `Option` of one.
/// A field or parameter behind a `#[cfg]` that is off is neither declared nor read.
///
/// # Arguments
///
/// Both optional, in either order, each written once:
///
/// - a scope: `singleton` (built once during `connect`), `execution` (built once per execution)
///   or `transient` (built for every injection point that reads it). With none the scope is
///   `Auto`. A provider under `Auto` is a singleton, and `wire()` refuses one that reads execution
///   data, an `Ext<T>`, an `ExecutionRef` or an execution-scoped binding, with a hint to declare
///   it `execution`. A type a handler names as a guard, interceptor or error handler,
///   `#[guards(ApiKey)]`, is under `Auto` a singleton unless something it reads needs an
///   execution, and is then built per execution. A declared `singleton` reading an `Ext<T>` or an
///   `ExecutionRef`, or an `Option` of one, fails to compile at that field or parameter, and one
///   reading an execution-scoped binding through `Dep` is refused by `wire()`.
/// - `timeout = <expr>`, a `std::time::Duration` that bounds the construction wherever it runs,
///   `Construct::CONSTRUCT_TIMEOUT`. Expiry fails the construction as timed out. `wire()` refuses
///   the binding on an app with no `Timer`.
///
/// The generated `Construct::hooks` registers the lifecycle hooks the type implements:
/// `OnModuleInit`, `OnApplicationBootstrap`, `OnModuleDestroy`, `BeforeApplicationShutdown` and
/// `OnApplicationShutdown`. A hook runs on a singleton alone: implementing one of those traits for
/// an `execution` or `transient` type fails to compile, and `wire()` refuses an `Auto` type with a
/// hook that comes out per execution.
///
/// A type whose handlers a transport calls is a controller and takes `#[controller]` instead. An
/// `#[injectable]` type is not a `Controller`, so `#[handlers]` on it and `#[module]`'s
/// `controllers` both refuse it at compile time.
///
/// # Compile errors
///
/// On anything but a struct or an inherent impl; on an impl with neither `new` nor a
/// `#[construct]` fn, or with two `#[construct]` fns; on a constructor taking `self`, or a
/// parameter whose pattern is not a plain identifier, `_` included; on an argument other than the
/// three scope words and `timeout`, or one written twice.
///
/// # Example
///
/// ```
/// use ulo::{App, Dep, injectable, module};
///
/// #[injectable]
/// struct Settings {
///     #[construct(default)]
///     pool_size: u8,
/// }
///
/// struct Pool {
///     size: u8,
/// }
///
/// #[injectable(singleton)]
/// impl Pool {
///     async fn new(settings: Dep<Settings>) -> Result<Self, std::io::Error> {
///         Ok(Pool { size: settings.pool_size.max(4) })
///     }
/// }
///
/// #[injectable(execution)]
/// struct Session {
///     pool: Dep<Pool>,
/// }
///
/// #[module(providers = [Settings, Pool, Session])]
/// struct AppModule;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// let app = App::builder(AppModule).wire().unwrap().connect().await.unwrap();
/// assert_eq!(app.get::<Pool>().await.unwrap().size, 4);
/// # }
/// ```
#[proc_macro_attribute]
pub fn injectable(attr: TokenStream, item: TokenStream) -> TokenStream {
    construct::expand(construct::Kind::Injectable, attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Declares a controller: a type the container builds and a transport reaches through the
/// handlers of its `#[handlers]` impl, listed under a module's `controllers`.
///
/// It writes what `#[injectable]` writes, `impl ulo::Construct`, from a struct (a field marked
/// `#[construct(default)]` is set from `Default`, every other field is injected) or from the
/// inherent impl's `new` or `#[construct]` fn, and takes the same arguments: a scope word
/// (`singleton`, `execution`, `transient`) and `timeout = <Duration>`. With no scope it is
/// `Auto`: a singleton if nothing it reads needs an execution, and built per call otherwise.
///
/// It also writes `impl ulo::Controller`, the mark that makes a type a controller:
///
/// - `#[module]` accepts under `controllers` only a type implementing `ulo::Handlers`, which
///   `#[handlers]` writes, so a `#[controller]` type with no handler impl compiles and is refused
///   at that entry.
/// - `#[module]` refuses a controller under `providers` at compile time, and `wire()` refuses one
///   registered as a provider by hand.
/// - Only another controller injects a controller; `wire()` refuses a read of one by any other
///   binding. A module exports a controller for another module's controller to read.
///
/// A WebSocket gateway is a controller and takes `#[controller]` too. A controller whose handlers
/// are mounted by hand implements `ulo::Handlers` itself, a gateway implementing `Gateway` among
/// them, or is registered with `m.controller_with::<T>(|mount| ..)` in a hand-written module.
///
/// It takes no route prefix: `#[controller("/users")]` is a compile error. A module mounts a
/// controller under a prefix with `m.controller::<T>().at("/users")`, which applies to HTTP
/// routes and WebSocket gateway paths.
///
/// On an impl block it stacks with `#[handlers]` in either order, so the constructor and the
/// handlers share one impl: `#[controller] #[handlers] impl Greeter { fn new(..) -> Self { .. } .. }`.
///
/// Rust resolves the attribute's own path, so any path that reaches it is accepted, a re-export
/// or a renamed dependency's name among them.
///
/// # Example
///
/// ```ignore
/// # // reason: the handler attribute comes from ulo-http, which this crate does not depend on
/// use ulo::{Dep, controller, handlers, injectable, module};
///
/// #[injectable]
/// pub struct Clock;
///
/// pub struct StatusController {
///     clock: Dep<Clock>,
/// }
///
/// #[controller]
/// #[handlers]
/// impl StatusController {
///     fn new(clock: Dep<Clock>) -> Self {
///         StatusController { clock }
///     }
///
///     #[ulo_http::get("/status")]
///     fn status(&self) -> &'static str {
///         "up"
///     }
/// }
///
/// #[module(providers = [Clock], controllers = [StatusController])]
/// pub struct AppModule;
/// ```
#[proc_macro_attribute]
pub fn controller(attr: TokenStream, item: TokenStream) -> TokenStream {
    construct::expand(construct::Kind::Controller, attr.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Marks the constructor of an `#[injectable]` or `#[controller]` impl, or a struct field set
/// from `Default` rather than injected.
///
/// - `#[construct]` on a fn of an `#[injectable]` or `#[controller]` impl makes that fn the
///   constructor in place of `new`. It takes no arguments, and one fn per impl carries it.
/// - `#[construct(default)]` on a field of an `#[injectable]` or `#[controller]` struct sets the
///   field from `Default::default()`; every other field is injected. `default` is the only
///   argument.
///
/// The attribute on the impl or the struct reads and removes it, so it expands to nothing. It is
/// written bare or as `#[ulo::construct]`. On any other item it is a compile error, and on a field
/// of any other struct rustc refuses it.
///
/// # Example
///
/// ```
/// use ulo::{App, Dep, injectable, module};
///
/// #[injectable]
/// struct Retries {
///     #[construct(default)]
///     attempts: u32,
/// }
///
/// struct Client {
///     attempts: u32,
/// }
///
/// #[injectable]
/// impl Client {
///     #[construct]
///     fn connect(retries: Dep<Retries>) -> Self {
///         Client { attempts: retries.attempts + 1 }
///     }
/// }
///
/// #[module(providers = [Retries, Client])]
/// struct AppModule;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// let app = App::builder(AppModule).wire().unwrap().connect().await.unwrap();
/// assert_eq!(app.get::<Client>().await.unwrap().attempts, 1);
/// # }
/// ```
#[proc_macro_attribute]
pub fn construct(attr: TokenStream, item: TokenStream) -> TokenStream {
    construct_attr::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Declares a module: its imports, bindings, collection contributions, controllers and exports,
/// lowered to `impl ulo::Module` whose `register` calls the `ModuleDef` API.
///
/// Written on a struct: a unit struct, or a struct with fields, which is a configured module.
///
/// # Arguments
///
/// All optional, in any order, each written once; a list takes a trailing comma.
///
/// | Argument | Meaning |
/// | --- | --- |
/// | `imports = [expr, ..]` | module values to import, `DbModule` or `CacheModule::new(..)` (`m.import(..)`) |
/// | `providers = [entry, ..]` | bindings and contributions, below |
/// | `controllers = [Type, ..]` | controllers, each implementing `ulo::Handlers` (`m.controller::<T>()`) |
/// | `exports = [entry, ..]` | keys this module's importers see, below |
/// | `global` | the exports are visible to every module, imported or not (`m.global()`) |
/// | `identity = type` | identify a struct with fields by its type, below |
///
/// `register` writes `global`, then the secrets, the imports, the providers, the controllers and
/// the exports. Imports and providers keep the order written, which is part of collection order.
///
/// # Providers
///
/// | Entry | Binds | `ModuleDef` call |
/// | --- | --- | --- |
/// | `Type` | a type implementing `Construct`, by `#[injectable]` or by hand | `provide::<Type>()` |
/// | `Type as dyn Trait` | the type, and the same instance under `dyn Trait` | `provide::<Type>().also_as::<dyn Trait>(..)` |
/// | `expr` | a value under its own type | `value(expr)` |
/// | `expr?` | the `Ok` of a `Result`; `wire()` reports an `Err` | `try_value(expr)` |
/// | `{ CONST }` | a constant by value: a bare path reads as a type | `value(CONST)` |
/// | `with = \|p: Ty, ..\| expr` | the closure's output, `Auto` scope | `with(..)`, or `try_with(..)` for a `Result` output |
/// | `with(<scope>) = \|..\| expr` | the same in `singleton`, `execution` or `transient` scope | `singleton(..)`, `execution(..)`, `transient(..)` or the `try_` form |
/// | `\|p: Ty, ..\| expr` | as `with = ..` | |
/// | `K: with = ..`, `K: with(<scope>) = ..` | the closure's output, also under the key `K` | the same, then `.also_as::<K>(..)` |
/// | `into K: [item, ..]` | contributions to the collection `K` | `contribute::<K>()` per item |
///
/// A closure's parameters are injection points and each needs its type written. A synchronous
/// body is wrapped in `async move`; an `async` closure is kept. `K` comes first in `K: with = ..`
/// because a closure's body extends as far as it can: in `with = |c: Dep<Cfg>| Redis::new(c) as
/// dyn Cache`, the `as` would parse as a cast inside the body. As with `Type as dyn Trait`, the
/// concrete type stays bound too.
///
/// A path with parenthesized arguments, `Config::default()`, is a call and reads as an
/// expression. A type entry or a value entry whose type is a controller is a compile error at the
/// entry; a controller is listed under `controllers`. A closure entry is not checked, since what it
/// builds is known only from its future's output. `Type as AnyGuard<Http>` is a compile error: a
/// role key takes contributions, written `into AnyGuard<Http>: [..]`.
///
/// # Qualifiers
///
/// A qualified binding is written `@ Q`, the notation reports print for a key. In `providers`,
/// `Type @ Q`, `Type as dyn Trait @ Q` (both keys qualified), `expr @ Q` and `expr? @ Q` append
/// `.qualified::<Q>()`; in `exports`, `Type @ Q` and `reexport Type @ Q` call `export_qualified`
/// and `reexport_qualified`. A closure entry and an `into` item take no qualifier, and an entry
/// takes one `@`:
///
/// ```
/// use ulo::{App, Dep, injectable, module};
///
/// struct Primary;
/// struct Replica;
///
/// #[derive(Debug, PartialEq)]
/// struct Db(&'static str);
///
/// #[module(
///     providers = [Db("primary") @ Primary, Db("replica") @ Replica],
///     exports = [Db @ Primary, Db @ Replica],
/// )]
/// struct DbModule;
///
/// #[injectable]
/// struct Writer {
///     db: Dep<Db, Primary>,
/// }
///
/// #[module(imports = [DbModule], providers = [Writer])]
/// struct AppModule;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// let app = App::builder(AppModule).wire().unwrap().connect().await.unwrap();
/// assert_eq!(app.get::<Writer>().await.unwrap().db.0, "primary");
/// # }
/// ```
///
/// # Contributions
///
/// An `into K: [..]` list takes, whatever `K` is:
///
/// | Item | Contributes |
/// | --- | --- |
/// | `Type` | an instance of `Type`, built as its own binding with its hooks run on it |
/// | `Type`, where the same list binds `Type` or `Type as dyn T` unqualified | that binding's instance, in that binding's scope, its hooks run once |
/// | `value = expr` | a shared value; the macro writes the `Arc::new` |
/// | `value = expr?` | the `Ok` of a `Result`; `wire()` reports an `Err` |
/// | `with = \|..\| ..`, `with(<scope>) = \|..\| ..` | a closure's output, as in `providers` |
///
/// The reuse of a binding is matched by spelling, so `Alpha` and `crate::Alpha` are two types
/// here. An expression is written `value = expr`.
///
/// A global enhancer is a contribution under a role key, `into AnyGuard<Http>: [AuthGuard]`,
/// which the core recognises by the key's type. A `K` that is module metadata, a type
/// implementing `ulo::Meta` such as `ulo_http::PreDispatch`, is not a contribution key and fails
/// to compile with an error naming it; a transport reads metadata through `m.meta::<K>()`.
///
/// # Scope of a closure
///
/// `with` says how an item is built; how long it lives is a separate word, written as on
/// `#[injectable]`. `with = ..` declares `Auto`, whose meaning depends on the key:
///
/// - A binding in `providers`, and a contribution to any key but a role key, is under `Auto` a
///   singleton, and `wire()` refuses one whose closure reads execution data, naming
///   `with(execution)` in its hint.
/// - A contribution under a role key, `into AnyGuard<Http>: [with = ..]`, is a global enhancer,
///   built once unless what the closure reads needs an execution, then built per execution.
///
/// `with(singleton) = ..`, `with(execution) = ..` and `with(transient) = ..` write the scope
/// instead.
///
/// Inference reads what a closure takes, not what it does. A closure that creates per-call state
/// but reads nothing per call, such as `|| RequestTimer::start()`, is built once under `Auto` and
/// is written `with(execution) = || RequestTimer::start()`.
///
/// # Exports
///
/// `Type` exports a binding this module makes (`m.export::<Type>()`); `reexport Type` passes on
/// one an import provides (`m.reexport::<Type>()`). A controller may be exported, for another
/// module's controller to read.
///
/// # Identity and secrets
///
/// A unit struct is identified by its type. A struct with fields is identified by its value,
/// which needs fields that are `Eq + Hash + Clone`. `identity = type` identifies a struct with
/// fields by its type instead, for fields that are `Clone` but not `Eq + Hash`, such as a
/// `ulo_config::Config`. Such a module is registered once: a second `import` or `load` of its type
/// is refused as `WiringError::RegisteredTwice`, naming both sites. A module imported from
/// several places is written without the option and identified by its fields, or by
/// `Module::settings`. On a struct without fields the option changes nothing; any value but
/// `type` is a compile error.
///
/// ```
/// use ulo::{App, module};
///
/// #[derive(Clone)]
/// struct Settings(u8); // not `Eq + Hash`
///
/// #[module(identity = type)]
/// struct AppModule {
///     settings: Settings,
/// }
///
/// assert!(App::builder(AppModule { settings: Settings(1) }).wire().is_ok());
/// ```
///
/// The secrets a configured module's fields hold are registered for redaction, decided by each
/// field's type: a `Secret<_>`, through an alias or a path as well, or an `Option`, `Vec`,
/// `BTreeMap` or `HashMap` of one. A `Secret<_>` inside another type, a struct of the
/// application's holding one, is not reached: register it with `m.secret(..)` in a hand-written
/// module, or read it through configuration, which registers each secret as it reads it. On a
/// tuple struct only the last field may carry a `#[cfg]`.
///
/// # Written by hand instead
///
/// A module that needs a readiness check (`.ready(..)`), a closure hook (`.on_init(..)`,
/// `.on_destroy(..)`), a qualified closure binding or collection, the `enhancer` mark, module
/// metadata such as `ulo_http::PreDispatch`, or `controller_with` implements `ulo::Module` by
/// hand and calls those on the `ModuleDef`. It imports and is imported by `#[module]` modules like
/// any other.
#[proc_macro_attribute]
pub fn module(attr: TokenStream, item: TokenStream) -> TokenStream {
    module_attr::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Declares a controller's handlers: written on the inherent impl block holding them, it writes
/// `impl ulo::Handlers`, whose `mount` registers each handler with its transport.
///
/// A handler is a method carrying its transport's attribute: `#[ulo_http::get("/users/{id}")]`,
/// `#[ulo_rpc::message("orders.create")]`, `#[ulo_ws::message("chat")]` or `#[ulo_grpc::method]`.
/// One impl may hold handlers of several transports. A module listing the controller under
/// `controllers` mounts them through `Handlers::mount`. The attribute takes no arguments, and a
/// trait impl is refused.
///
/// The controller is declared with `#[controller]`, on the struct or on this impl, above or below
/// `#[handlers]`. `Handlers` requires `Controller`, so on a type that is not a controller, one
/// declared `#[injectable]` among them, `#[handlers]` is a compile error naming `Controller`.
///
/// # Handlers
///
/// A handler takes `&self`, or `self: Arc<Self>` for a reply that outlives the call, such as a
/// stream that reads the controller. It may be `async`. It declares no type or const parameter;
/// the controller itself may be generic. Each parameter is read from the call or from the
/// container by its type, as its transport's attribute documents.
///
/// A method is taken for a handler when it carries an attribute other than `doc`, `allow`,
/// `warn`, `deny`, `forbid`, `expect`, `cfg`, `inline`, `must_use`, `deprecated`, `track_caller`,
/// `cold`, `target_feature`, `no_mangle`, `export_name`, `link_section`, an unsafe attribute
/// (`#[unsafe(no_mangle)]`), `instrument`, a path under one of the tools `rustfmt`, `clippy`,
/// `rustc`, `rustdoc`, `rust_analyzer`, `miri` or `diagnostic` (`rustfmt::skip`, `clippy::..`),
/// `#[construct]` and the markers below, read through `cfg_attr`. A method carrying none stays a
/// plain method. A helper carrying any other attribute, `#[tokio::test]` among them, is taken for a
/// transport's and fails to compile with "no transport attribute read this handler's enhancers"
/// and errors naming `__ulo_mount_<method>`; it goes in a separate impl block.
///
/// # Enhancers and metadata
///
/// `#[guards]`, `#[interceptors]`, `#[error_handlers]` and `#[meta]` on the impl are the controller
/// tier, applying to every handler in it; on a handler, its method tier. On the impl they go below
/// `#[handlers]`: one above it expands first and fails with an error saying so. `#[handlers]` reads
/// and removes each, and writes beside the impl a hidden import of each through which an editor
/// answers hover and go-to-definition on the marker. A marker is written bare or under `ulo`,
/// `#[ulo::guards]`; any other qualifier, `#[framework::guards]` or a typo, is a compile error at
/// the attribute.
///
/// An impl-level `value = expr` is built once by `Handlers::mount` and shared by every handler it
/// applies to, so a rate limiter declared on the impl limits the controller as a whole. An
/// impl-level entry scoped to a transport, `#[guards(http = AuthGuard)]`, applies to that
/// transport's handlers alone; a key no handler's transport carries, `htpp`, is a compile error
/// spanned on the key.
///
/// # Conditional handlers
///
/// A handler behind `#[cfg]` is mounted, and its transport key counted, only in a build that
/// compiles it. `cfg_attr` is read at any depth:
///
/// - `#[cfg_attr(feature = "x", ulo_http::get("/beta"))]` makes the method a handler only where
///   the predicate holds. Elsewhere it is a plain method, dead code unless something calls it;
///   `#[cfg(feature = "x")]` removes it instead.
/// - `#[cfg_attr(feature = "x", guards(..))]`, and likewise `interceptors`, `error_handlers` and
///   `meta`, on a handler applies its entries only where the predicate holds.
/// - One `cfg_attr` may hold several of these beside unrelated attributes,
///   `#[cfg_attr(feature = "x", ulo_http::get("/beta"), guards(AuthGuard), inline)]`;
///   `#[handlers]` takes the enhancers and `meta` and leaves the rest in place.
///
/// With an attribute macro written outside any `cfg_attr`, the method is a handler in every build.
/// When every one sits inside a `cfg_attr`, the first decides, so the transport attribute goes
/// first. A transport attribute inside `cfg_attr` beside another attribute macro outside one fails
/// to compile where the predicate fails.
///
/// On the impl, an entry scoped to a transport whose handlers all sit behind
/// `#[cfg(feature = "rpc")]` goes in `#[cfg_attr(feature = "rpc", guards(rpc = ..))]`, which rustc
/// evaluates before `#[handlers]` reads the impl's attributes.
///
/// # Generated items
///
/// Beside `impl Handlers`, each transport attribute adds hidden associated items named
/// `__ULO_KEY_<method>`, `__ULO_CHECKS_<method>` and `__ulo_mount_<method>` to the impl.
///
/// # Example
///
/// ```ignore
/// # // reason: the handler attribute comes from ulo-http, which this crate does not depend on
/// use ulo::{BoxError, Dep, Guard, controller, handlers, injectable, module};
/// use ulo_http::{Http, HttpCx, Path};
///
/// #[injectable]
/// pub struct Greetings;
///
/// impl Greetings {
///     fn greet(&self, name: &str) -> String {
///         format!("hello, {name}")
///     }
/// }
///
/// /// Admits a request carrying an `x-api-key` header.
/// pub struct ApiKey;
///
/// impl Guard<Http> for ApiKey {
///     async fn can_activate(&self, cx: &HttpCx) -> Result<bool, BoxError> {
///         Ok(cx.headers().contains_key("x-api-key"))
///     }
/// }
///
/// #[controller]
/// pub struct GreetController {
///     greetings: Dep<Greetings>,
/// }
///
/// #[handlers]
/// #[guards(value = ApiKey)]
/// impl GreetController {
///     #[ulo_http::get("/hello/{name}")]
///     fn hello(&self, name: Path<String>) -> String {
///         self.greetings.greet(&name.0)
///     }
/// }
///
/// #[module(providers = [Greetings], controllers = [GreetController])]
/// pub struct AppModule;
/// ```
#[proc_macro_attribute]
pub fn handlers(attr: TokenStream, item: TokenStream) -> TokenStream {
    handlers::expand(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Declares guards on a `#[handlers]` impl, for every handler in it, or on one handler.
///
/// A guard decides whether a call proceeds; it implements `ulo::Guard<T>` for the transport `T`
/// of each handler it applies to. Guards run global first, then the impl's, then the handler's,
/// each tier in the order written, and each is built only once the one before it has admitted
/// the call. A refusal skips the interceptors and the handler and goes to the error handlers.
///
/// # Entries
///
/// A comma list, each entry one of:
///
/// | Entry | The guard |
/// | --- | --- |
/// | `Type` | the binding of `Type`, resolved with the controller module's visibility; `wire()` refuses one the module cannot see |
/// | `value = expr` | the value, built once: on a handler when it mounts, on the impl by `Handlers::mount` and shared by every handler it applies to |
/// | `with = \|p: Ty, ..\| expr` | the closure's output, its parameters injection points, in `Auto` scope |
/// | `with(singleton) = ..`, `with(execution) = ..`, `with(transient) = ..` | the same in the scope written |
/// | `key = Type`, `key(value = ..)`, `key(with = ..)`, `key(with(<scope>) = ..)` | one of the above for the handlers of the transport whose key is `key`: `http`, `ws`, `rpc` or `grpc` (`ws_connect`, a gateway's connection phase, is carried by no method, so no entry names it) |
///
/// Each of a closure's parameters has its type written. A synchronous body is wrapped in
/// `async move`, and an `async` closure is kept. `with = ..` declares `Auto`: built once and
/// shared unless what the closure reads needs an execution, then built per execution. Inference
/// reads what a closure takes, not what it does: a closure that creates per-call state but reads
/// nothing per call, such as `|| RequestTimer::start()`, is built once under `Auto` and is
/// written `with(execution) = || RequestTimer::start()`.
///
/// # Placement
///
/// `#[handlers]` reads and removes the attribute, so on the impl it goes below `#[handlers]`; on a
/// handler it may sit inside `cfg_attr`. Anywhere else it is a compile error. Several attributes,
/// or several entries in one, keep the order written.
///
/// # Compile errors
///
/// An entry whose guard does not implement the role for a handler's transport fails at the entry,
/// "`AuthGuard` is not a guard for `Rpc`". A transport key on the impl that no handler's transport
/// carries fails at the key. On a handler, an entry scoped to another transport than the
/// handler's fails, since it applies to nothing. A scope word in a key's place,
/// `execution = AuthGuard`, and a scope on a value, `value(execution) = ..`, are refused.
///
/// # Example
///
/// ```ignore
/// # // reason: the handler attribute comes from ulo-http, which this crate does not depend on
/// use ulo::{BoxError, Dep, Guard, controller, handlers, injectable, module};
/// use ulo_http::{Http, HttpCx, Method};
///
/// #[injectable]
/// pub struct Keys;
///
/// impl Keys {
///     fn accepts(&self, key: Option<&str>) -> bool {
///         key == Some("secret")
///     }
/// }
///
/// /// Admits a request whose `x-api-key` the application accepts.
/// #[injectable]
/// pub struct ApiKey {
///     keys: Dep<Keys>,
/// }
///
/// impl Guard<Http> for ApiKey {
///     async fn can_activate(&self, cx: &HttpCx) -> Result<bool, BoxError> {
///         let key = cx.headers().get("x-api-key").and_then(|v| v.to_str().ok());
///         Ok(self.keys.accepts(key))
///     }
/// }
///
/// /// Admits only `GET`.
/// pub struct ReadOnly;
///
/// impl Guard<Http> for ReadOnly {
///     async fn can_activate(&self, cx: &HttpCx) -> Result<bool, BoxError> {
///         Ok(cx.method() == Method::GET)
///     }
/// }
///
/// /// Admits a request carrying the named header.
/// pub struct Requires(&'static str);
///
/// impl Guard<Http> for Requires {
///     async fn can_activate(&self, cx: &HttpCx) -> Result<bool, BoxError> {
///         Ok(cx.headers().contains_key(self.0))
///     }
/// }
///
/// #[controller]
/// pub struct AdminController;
///
/// #[handlers]
/// #[guards(ApiKey)]
/// impl AdminController {
///     #[ulo_http::get("/report")]
///     #[guards(value = ReadOnly)]
///     fn report(&self) -> &'static str {
///         "report"
///     }
///
///     #[ulo_http::post("/reset")]
///     #[guards(with(execution) = || Requires("x-confirm"))]
///     fn reset(&self) -> &'static str {
///         "reset"
///     }
/// }
///
/// #[module(providers = [Keys, ApiKey], controllers = [AdminController])]
/// pub struct AppModule;
/// ```
#[proc_macro_attribute]
pub fn guards(attr: TokenStream, item: TokenStream) -> TokenStream {
    enhancers::marker("guards", attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Declares interceptors on a `#[handlers]` impl, for every handler in it, or on one handler.
///
/// An interceptor wraps the handler and the interceptors inside it; it implements
/// `ulo::Interceptor<T>` for the transport `T` of each handler it applies to, and runs the rest
/// of the chain through `Next::run`. Interceptors run only once every guard has admitted the call,
/// global outermost, then the impl's, then the handler's, each tier in the order written, the
/// first written outermost.
///
/// The entries, their scopes, the placement below `#[handlers]` and the compile errors are those
/// of `#[guards]`: `Type`, `value = expr`, `with = |..| ..`, `with(<scope>) = |..| ..`, and each
/// scoped to one transport's handlers with `key = Type` or `key(..)`.
///
/// # Example
///
/// ```ignore
/// # // reason: the handler attribute comes from ulo-http, which this crate does not depend on
/// use std::time::Instant;
/// use ulo::{BoxError, Interceptor, Next, controller, handlers, module};
/// use ulo_http::{Http, HttpCx, Response};
///
/// /// Logs how long each call took.
/// pub struct Timing;
///
/// impl Interceptor<Http> for Timing {
///     async fn intercept(&self, cx: &HttpCx, next: Next<'_, Http>) -> Result<Response, BoxError> {
///         let started = Instant::now();
///         let reply = next.run().await;
///         eprintln!("{} {} took {:?}", cx.method(), cx.uri().path(), started.elapsed());
///         reply
///     }
/// }
///
/// #[controller]
/// pub struct ReportsController;
///
/// #[handlers]
/// #[interceptors(value = Timing)]
/// impl ReportsController {
///     #[ulo_http::get("/reports")]
///     fn list(&self) -> &'static str {
///         "[]"
///     }
/// }
///
/// #[module(controllers = [ReportsController])]
/// pub struct AppModule;
/// ```
#[proc_macro_attribute]
pub fn interceptors(attr: TokenStream, item: TokenStream) -> TokenStream {
    enhancers::marker("interceptors", attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Declares error handlers on a `#[handlers]` impl, for every handler in it, or on one handler.
///
/// An error handler implements `ulo::ErrorHandler<T>` for the transport `T` of each handler it
/// applies to. It is offered every error of the call: a handler's or an interceptor's `Err`, a
/// guard's refusal as `GuardRejected`, and a panic as `PanicRecovered`. Error handlers run the
/// handler's first, then the impl's, then the global ones, each tier last-declared first; the
/// first to answer `Ok` claims the error, and an `Err` hands the next one the error it returns.
///
/// The entries, their scopes, the placement below `#[handlers]` and the compile errors are those
/// of `#[guards]`: `Type`, `value = expr`, `with = |..| ..`, `with(<scope>) = |..| ..`, and each
/// scoped to one transport's handlers with `key = Type` or `key(..)`.
///
/// # Example
///
/// ```ignore
/// # // reason: the handler attribute comes from ulo-http, which this crate does not depend on
/// use ulo::{BoxError, ErrorHandler, controller, handlers, module};
/// use ulo_http::{Http, HttpBody, HttpCx, Path, Response, StatusCode};
///
/// #[derive(Debug)]
/// pub struct UnknownUser(pub u64);
///
/// impl std::fmt::Display for UnknownUser {
///     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
///         write!(f, "no user {}", self.0)
///     }
/// }
///
/// impl std::error::Error for UnknownUser {}
///
/// /// Answers `UnknownUser` with a 404 and hands every other error on.
/// pub struct NotFound;
///
/// impl ErrorHandler<Http> for NotFound {
///     async fn handle(&self, err: BoxError, _cx: &HttpCx) -> Result<Response, BoxError> {
///         let Some(unknown) = err.downcast_ref::<UnknownUser>() else { return Err(err) };
///         let mut reply = Response::new(HttpBody::from(unknown.to_string()));
///         *reply.status_mut() = StatusCode::NOT_FOUND;
///         Ok(reply)
///     }
/// }
///
/// #[controller]
/// pub struct UsersController;
///
/// #[handlers]
/// #[error_handlers(value = NotFound)]
/// impl UsersController {
///     #[ulo_http::get("/users/{id}")]
///     fn get(&self, id: Path<u64>) -> Result<String, UnknownUser> {
///         Err(UnknownUser(id.0))
///     }
/// }
///
/// #[module(controllers = [UsersController])]
/// pub struct AppModule;
/// ```
#[proc_macro_attribute]
pub fn error_handlers(attr: TokenStream, item: TokenStream) -> TokenStream {
    enhancers::marker("error_handlers", attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Declares metadata on a handler, or on its `#[handlers]` impl for every handler in it: values
/// a guard, an interceptor or an error handler reads to decide what to do for that handler.
///
/// `#[meta(expr, ..)]` takes a comma list of expressions, each a `Send + Sync + 'static` value,
/// evaluated once per handler as the handler mounts. One written on the impl is evaluated for each
/// handler too, so each has its own value; state the handlers share goes in an impl-level
/// `#[guards(value = ..)]` or a provider. An enhancer reads the values through the call's
/// execution, `cx.exec().handler()`, which answers `Some` of the handler's `ulo::HandlerInfo`
/// inside a dispatched call: `meta::<T>()` gives the handler's declaration of `T` when it has one
/// and the impl's otherwise, and `meta_all::<T>()` every declaration, the handler's first. Several
/// values of one type are kept, the first written answering `meta::<T>()`.
///
/// A type implementing `ulo::TransportMetadata` means something on one transport alone, such as
/// `ulo_http::Timeout`; written on a handler of another transport it fails to compile at the
/// value. A type implementing nothing is valid on every transport.
///
/// `#[handlers]` reads and removes the attribute, so on the impl it goes below `#[handlers]`; on a
/// handler it may sit inside `cfg_attr`. Anywhere else, and on a method that is not a handler, it
/// is a compile error.
///
/// # Example
///
/// ```ignore
/// # // reason: the handler attribute comes from ulo-http, which this crate does not depend on
/// use ulo::{BoxError, Guard, controller, handlers, module};
/// use ulo_http::{Http, HttpCx};
///
/// /// The role a handler requires.
/// pub struct Role(pub &'static str);
///
/// /// Admits a request whose `x-role` header names the handler's `Role`, or any request to a
/// /// handler that declares none.
/// pub struct RoleGuard;
///
/// impl Guard<Http> for RoleGuard {
///     async fn can_activate(&self, cx: &HttpCx) -> Result<bool, BoxError> {
///         let needed = cx.exec().handler().and_then(|handler| handler.meta::<Role>()).map(|role| role.0);
///         let given = cx.headers().get("x-role").and_then(|value| value.to_str().ok());
///         Ok(needed.is_none_or(|needed| given == Some(needed)))
///     }
/// }
///
/// #[controller]
/// pub struct AdminController;
///
/// #[handlers]
/// #[guards(value = RoleGuard)]
/// #[meta(Role("staff"))]
/// impl AdminController {
///     #[ulo_http::get("/dashboard")]
///     fn dashboard(&self) -> &'static str {
///         "dashboard"
///     }
///
///     #[ulo_http::get("/payroll")]
///     #[meta(Role("admin"))]
///     fn payroll(&self) -> &'static str {
///         "payroll"
///     }
/// }
///
/// #[module(controllers = [AdminController])]
/// pub struct AppModule;
/// ```
#[proc_macro_attribute]
pub fn meta(attr: TokenStream, item: TokenStream) -> TokenStream {
    enhancers::meta_marker(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Carries one handler's controller-tier and method-tier enhancers and metadata from
/// `#[handlers]` to its transport attribute, which removes it (`ulo_handler_codegen::protocol`).
/// Re-exported as `ulo::__private::__handler`. Expanding means no transport attribute removed it,
/// and is a compile error.
#[doc(hidden)]
#[proc_macro_attribute]
pub fn __handler(attr: TokenStream, item: TokenStream) -> TokenStream {
    enhancers::unconsumed_handler(attr.into(), item.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}

/// Called by a transport attribute's generated mount function, through
/// `ulo::__private::__enhancer_specs!`, with the transport type, its key, the name of the mount
/// function's `shared` parameter and the tokens `__handler` carried: expands to the handler's two
/// `EnhancerSpec`s, controller tier then method tier, with one role assertion naming the handler
/// per entry. An impl-level `value` entry has none here: its role is the mount function's bound.
#[doc(hidden)]
#[proc_macro]
pub fn __enhancer_specs(input: TokenStream) -> TokenStream {
    enhancers::specs(input.into()).unwrap_or_else(syn::Error::into_compile_error).into()
}
