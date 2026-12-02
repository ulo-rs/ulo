//! One HTTP handler attribute over `ulo-handler-codegen`.
//!
//! The expansion is the method, its `+ use<>` rewrite applied, and the three items the
//! `__handler` protocol owes (`ulo_handler_codegen::emit::MountFn`), the handler value being the
//! public `ulo_http::HttpHandler` a hand-written controller builds:
//!
//! ```text
//! ::ulo_http::__private::noted(::ulo_http::HttpHandler::new(::ulo_http::Method::GET, __ulo_call), &<notes>)
//! ```
//!
//! with `<notes>` every parameter's notes (`ulo_handler_codegen::emit::notes`), from which
//! `noted` records each `Path<T>` check and `Host<T>` read as `reads_path::<T>()` and
//! `reads_host::<T>()` record them, and the route `"/users/{id}"` as `HandlerSpec::route`, which
//! the router reads.

use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::{Ident, ImplItemFn, LitStr};
use ulo_handler_codegen::emit::{self, MountFn};
use ulo_handler_codegen::params::{self, HandlerSig};
use ulo_handler_codegen::restore::restore_item;
use ulo_handler_codegen::{Paths, protocol, reply};

/// The transport's key, which equals `<ulo_http::Http as ulo::Transport>::KEY`.
pub(crate) const KEY: &str = "http";

/// `#[<method>("<pattern>")]` on `item`. `method` is the HTTP method's name as `http::Method`'s
/// associated constant spells it.
pub(crate) fn expand(method: &'static str, attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    let attr_name = method.to_ascii_lowercase();
    if attr.is_empty() {
        return Err(syn::Error::new(
            Span::call_site(),
            format!("#[{attr_name}] takes the route pattern, as in #[{attr_name}(\"/users/{{id}}\")]"),
        ));
    }
    let pattern: LitStr = syn::parse2(attr)?;
    if let Err(reason) = crate::pattern::check(&pattern.value()) {
        return Err(syn::Error::new(pattern.span(), format!("invalid route pattern: {reason}")));
    }
    let original = item.clone();
    let mut item: ImplItemFn = syn::parse2(item)?;
    let Some(tokens) = protocol::take_handler_attr(&mut item.attrs)? else {
        return Err(protocol::outside_handlers(&attr_name));
    };
    let sig = params::analyze(&item.sig)?;
    reply::rewrite_opaque_returns(&mut item.sig);

    let paths = Paths::new("ulo_http", "Http");
    let mount = MountFn {
        tokens: &tokens,
        sig: &sig,
        key: KEY,
        paths: &paths,
        handler_value: handler_value(method, &sig, &paths),
        route: Some(quote!(#pattern)),
        shape: None,
    }
    .emit();

    let item = restore_item(&original, &item);
    Ok(quote! {
        #item
        #mount
    })
}

/// The `HttpHandler` the mount function hands `HandlerSpec::new`: the method and the call
/// closure, with what the parameters note. A generic handler never reaches this value:
/// `MountFn::emit` refuses it.
fn handler_value(method: &str, sig: &HandlerSig, paths: &Paths) -> TokenStream {
    let this = &paths.this;
    let method = Ident::new(method, Span::call_site());
    let call = emit::call_ident();
    let notes = emit::notes(sig, paths);
    quote! {
        #this::__private::noted(#this::HttpHandler::new(#this::Method::#method, #call), &#notes)
    }
}
