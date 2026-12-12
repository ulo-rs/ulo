//! `#[message("event")]`: one `Ws` handler over `ulo-handler-codegen`, whose handler value calls
//! `<Self as GatewayConfig>::mount_gateway` through the mount function's `Mount`.
//!
//! The expansion is the method, its `+ use<>` rewrite applied, and the three items the
//! `__handler` protocol owes, the handler value being the public `ulo_ws::WsHandler` a hand-written
//! gateway builds:
//!
//! ```text
//! {
//!     __ulo_m.once::<Self>(<Self as ::ulo_ws::GatewayConfig>::mount_gateway);
//!     ::ulo_ws::WsHandler::new(__ulo_call)
//! }
//! ```
//!
//! the event as `HandlerSpec::route`, which the gateway table reads, and the shape
//! `::ulo_ws::__private::shape((&&&__ulo_reply).__ulo_streams())`, read at the type the handler
//! returns through `ReplyShapeProbe` over a closure that names the handler's call and is never
//! run, so an alias or an opaque type reads as the type it stands for: the table refuses a message
//! without an `id` to a handler whose shape streams. The generated call reaches `Param`,
//! `controller` and the reply probe through `::ulo_ws::__private::reply`, whose probe answers
//! `()`, any `Serialize` value, a `Frame` and a stream, which `ulo-transport`'s `IntoReply`-only
//! probe cannot.

use proc_macro2::{Span, TokenStream};
use quote::{quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Ident, ImplItemFn, LitStr};
use ulo_handler_codegen::emit::{self, MountFn};
use ulo_handler_codegen::params::{HandlerSig, Receiver};
use ulo_handler_codegen::restore::restore_item;
use ulo_handler_codegen::{Paths, params, protocol, reply};

/// The transport's key, which equals `<ulo_ws::Ws as ulo::Transport>::KEY`.
pub(crate) const KEY: &str = "ws";

pub(crate) fn expand(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    if attr.is_empty() {
        return Err(syn::Error::new(Span::call_site(), "#[message] takes the event, as in #[message(\"chat.send\")]"));
    }
    let event: LitStr = syn::parse2(attr)?;
    match event.value().as_str() {
        "" => return Err(syn::Error::new(event.span(), "an event name is not empty")),
        "cancel" => {
            return Err(syn::Error::new(
                event.span(),
                "`cancel` is the envelope's reserved event: a client sends `{\"event\":\"cancel\",\"id\":..}` to cancel a message",
            ));
        }
        _ => {}
    }
    let original = item.clone();
    let mut item: ImplItemFn = syn::parse2(item)?;
    let Some(tokens) = protocol::take_handler_attr(&mut item.attrs)? else {
        return Err(protocol::outside_handlers("message"));
    };
    let sig = params::analyze(&item.sig)?;
    let output_span = match &item.sig.output {
        syn::ReturnType::Default => item.sig.ident.span(),
        syn::ReturnType::Type(_, ty) => ty.span(),
    };
    reply::rewrite_opaque_returns(&mut item.sig);

    let paths = Paths {
        core: quote!(::ulo),
        transport: quote!(::ulo_ws::__private::reply),
        this: quote!(::ulo_ws),
        marker: quote!(::ulo_ws::Ws),
    };
    let mount = MountFn {
        tokens: &tokens,
        sig: &sig,
        key: KEY,
        paths: &paths,
        handler_value: handler_value(),
        route: Some(quote!(#event)),
        shape: Some(shape(&sig, output_span, &paths)),
    }
    .emit();

    let item = restore_item(&original, &item);
    Ok(quote! {
        #item
        #mount
    })
}

/// The gateway's connect handler mounted once per controller type, then the `WsHandler`.
fn handler_value() -> TokenStream {
    let m = emit::mount_param_ident();
    let call = emit::call_ident();
    quote! {
        {
            #m.once::<Self>(<Self as ::ulo_ws::GatewayConfig>::mount_gateway);
            ::ulo_ws::WsHandler::new(#call)
        }
    }
}

/// `.shape(..)`'s argument: `Shape::ServerStreaming` when the handler's output is a stream, read
/// through `ReplyShapeProbe`.
fn shape(sig: &HandlerSig, output_span: Span, paths: &Paths) -> TokenStream {
    let this = &paths.this;
    let reply = Ident::new("__ulo_reply", Span::mixed_site());
    let probe = reply_probe(sig, &reply, paths);
    let streams = quote_spanned! {output_span=> (&&&#reply).__ulo_streams() };
    quote! {
        {
            #[allow(unused_imports)]
            use #this::__private::{StreamsBare as _, StreamsInResult as _, StreamsNot as _};
            #probe
            #this::__private::shape(#streams)
        }
    }
}

/// `let <reply> = ReplyShapeProbe::of(&|| async move { .. });`, the closure calling the handler
/// with the receiver and every parameter bound to `unreachable!()`, so its future's output is the
/// handler's output type. The closure is never called; it exists for its type. The `allow`s cover
/// what the `unreachable!()` bindings trip in the user's crate: rustc's `unreachable_code` and
/// clippy's `diverging_sub_expression`.
fn reply_probe(sig: &HandlerSig, reply: &Ident, paths: &Paths) -> TokenStream {
    let this = &paths.this;
    let receiver = Ident::new("__ulo_this", Span::mixed_site());
    let receiver_ty = match sig.receiver {
        Receiver::Ref => quote!(&Self),
        Receiver::Arc => quote!(::std::sync::Arc<Self>),
    };
    let args: Vec<Ident> =
        sig.params.iter().map(|param| Ident::new(&format!("__ulo_arg{}", param.index), Span::mixed_site())).collect();
    let bindings = sig.params.iter().zip(&args).map(|(param, arg)| {
        let ty = &param.ty;
        let gates = &param.gates;
        quote_spanned! {param.span=> #(#gates)* let #arg: #ty = ::core::unreachable!(); }
    });
    let args = emit::gated_args(sig, &args);
    let method = &sig.ident;
    let awaited = sig.is_async.then(|| quote!(.await));
    quote! {
        #[allow(unreachable_code, clippy::diverging_sub_expression)]
        let #reply = #this::__private::ReplyShapeProbe::of(&|| async move {
            let #receiver: #receiver_ty = ::core::unreachable!();
            #(#bindings)*
            Self::#method(#receiver, #(#args),*) #awaited
        });
    }
}
