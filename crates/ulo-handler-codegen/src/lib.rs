//! The code generation a transport's handler attribute shares with `#[handlers]`: a plain library
//! of `syn` functions for parameter analysis, the body-consumer check, the reply probe, the
//! `use<>` rewrite on streaming returns, the hidden `__handler` protocol, key and shared-value
//! emission, the `#[meta]` transport probe, and the `cfg` gates `#[handlers]` copies from a
//! handler.
//!
//! A transport's macro crate, `ulo-http-macros` or a user-written one, depends on it as an
//! ordinary dependency; it is not a proc-macro crate. It has no cargo features. An application
//! never names it.
//!
//! ```toml
//! [dependencies]
//! ulo-handler-codegen = "=0.1.0-alpha.3"
//! proc-macro2 = "1"
//! quote = "1"
//! syn = { version = "2", features = ["full"] }
//! ```
//!
//! The code it writes names doc-hidden items of `ulo` (`ulo::__private`) and of the transport
//! crate (its `__private` module, [`Paths::transport`]). That protocol is versioned with the
//! workspace, any release may change it, and it carries no stability promise before 0.1.0, so
//! pin the exact version `ulo` is at.
//!
//! A transport attribute's expansion, in order:
//! 1. [`protocol::take_handler_attr`] removes and parses the `__handler` tokens `#[handlers]`
//!    appended; their absence means the attribute sits outside a `#[handlers]` impl, reported
//!    with [`protocol::outside_handlers`].
//! 2. [`params::analyze`] reads the receiver and the parameters.
//! 3. [`reply::rewrite_opaque_returns`] appends `+ use<>` to the return position's opaque types.
//! 4. The transport builds its handler value around [`emit::call_closure`], and
//!    [`emit::MountFn::emit`] writes the three items the protocol owes.
//! 5. [`restore::restore_item`] writes the method back with the input's own attribute groups.
//!
//! ```
//! use proc_macro2::TokenStream;
//! use quote::quote;
//! use ulo_handler_codegen::{Paths, emit, params, protocol, reply, restore};
//!
//! /// The body of a `#[demo::call]` attribute macro, for the transport `ulo_demo::Demo` whose
//! /// handler value is the call closure itself.
//! fn expand(item: TokenStream) -> syn::Result<TokenStream> {
//!     let mut method: syn::ImplItemFn = syn::parse2(item.clone())?;
//!     let tokens = protocol::take_handler_attr(&mut method.attrs)?
//!         .ok_or_else(|| protocol::outside_handlers("demo::call"))?;
//!     let sig = params::analyze(&method.sig)?;
//!     reply::rewrite_opaque_returns(&mut method.sig);
//!     let paths = Paths::new("ulo_demo", "Demo");
//!     let call = emit::call_ident();
//!     let route = tokens.name();
//!     let items = emit::MountFn {
//!         tokens: &tokens,
//!         sig: &sig,
//!         key: "demo",
//!         paths: &paths,
//!         handler_value: quote!(#call),
//!         route: Some(quote!(#route)),
//!         shape: None,
//!     }
//!     .emit();
//!     let method = restore::restore_item(&item, &method);
//!     Ok(quote!(#method #items))
//! }
//!
//! // What `#[handlers]` hands the attribute for a handler with no enhancers or metadata.
//! let item = quote! {
//!     #[::ulo::__private::__handler(ping, controller(), method(), meta(controller(), method()))]
//!     async fn ping(&self) -> &'static str {
//!         "pong"
//!     }
//! };
//! let expanded = expand(item).unwrap().to_string();
//! assert!(expanded.contains("__ulo_mount_ping"));
//! assert!(expanded.contains("__ULO_KEY_ping"));
//! ```

#![warn(missing_docs)]

pub mod body;
pub mod cfg;
pub mod emit;
pub mod keys;
pub mod params;
pub mod paths;
pub mod protocol;
pub mod reply;
pub mod restore;
pub mod shared;
pub mod util;

pub use paths::Paths;
