//! `#[message("pattern")]`: one `Rpc` request-reply handler over `ulo-handler-codegen`, and the
//! expansion `#[event]` shares.
//!
//! The expansion is the method, its `+ use<>` rewrite applied, and the three items the
//! `__handler` protocol owes (`ulo_handler_codegen::emit::MountFn`), the handler value being the
//! public `ulo_rpc::RpcHandler` a hand-written controller builds:
//!
//! ```text
//! ::ulo_rpc::__private::noted(::ulo_rpc::RpcHandler::message(__ulo_call), &<notes>)
//! ```
//!
//! with `<notes>` every parameter's notes (`ulo_handler_codegen::emit::notes`), from which
//! `noted` sets the payload kind, and, for `#[message]`, `replying` wrapped around it, which sets
//! the reply's payload kind from the same reply probe the shape reads (`Bytes`, bare or in a
//! `Result`, or a stream of `Bytes` items); the pattern `"invoices.create"` as `HandlerSpec::route`, which
//! the server reads; and the shape
//! `::ulo_rpc::__private::shape(::ulo_rpc::__private::streams_request(&<notes>), (&&&__ulo_reply).__ulo_streams())`,
//! the request side read from the parameters' notes and the reply side at the type the handler
//! returns, through `ReplyShapeProbe` over a closure that names the handler's call and is never
//! run, so an alias or an opaque type reads as the type it stands for. The handler value and the
//! shape each collect the notes when the handler mounts. The generated call names
//! `::ulo_rpc::__private` for `Param`, `controller` and the reply probe, `ulo-rpc`'s own (see that
//! module).

use proc_macro2::{Span, TokenStream};
use quote::{quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Ident, ImplItemFn, LitStr};
use ulo_handler_codegen::emit::{self, MountFn};
use ulo_handler_codegen::params::{self, HandlerSig, Receiver};
use ulo_handler_codegen::restore::restore_item;
use ulo_handler_codegen::{Paths, protocol, reply};

/// The transport's key, which equals `<ulo_rpc::Rpc as ulo::Transport>::KEY`.
pub(crate) const KEY: &str = "rpc";

/// Which attribute is expanding.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Message,
    Event,
}

impl Kind {
    fn attr_name(self) -> &'static str {
        match self {
            Kind::Message => "message",
            Kind::Event => "event",
        }
    }
}

pub(crate) fn expand(attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    expand_kind(Kind::Message, attr, item)
}

pub(crate) fn expand_kind(kind: Kind, attr: TokenStream, item: TokenStream) -> syn::Result<TokenStream> {
    let attr_name = kind.attr_name();
    if attr.is_empty() {
        return Err(syn::Error::new(
            Span::call_site(),
            format!("#[{attr_name}] takes the pattern, as in #[{attr_name}(\"invoices.create\")]"),
        ));
    }
    let Args { pattern, every_instance } = syn::parse2(attr)?;
    if let Some(option) = &every_instance
        && kind == Kind::Message
    {
        return Err(syn::Error::new(
            option.span(),
            "`every_instance` is an `#[event]` option: a request reaches one instance, and its caller takes one reply",
        ));
    }
    if let Err(reason) = check_pattern(&pattern.value()) {
        return Err(syn::Error::new(pattern.span(), format!("invalid pattern: {reason}")));
    }
    let original = item.clone();
    let mut item: ImplItemFn = syn::parse2(item)?;
    let Some(tokens) = protocol::take_handler_attr(&mut item.attrs)? else {
        return Err(protocol::outside_handlers(attr_name));
    };
    let sig = params::analyze(&item.sig)?;
    let output_span = match &item.sig.output {
        syn::ReturnType::Default => item.sig.ident.span(),
        syn::ReturnType::Type(_, ty) => ty.span(),
    };
    reply::rewrite_opaque_returns(&mut item.sig);

    let paths = rpc_paths();
    let mount = MountFn {
        tokens: &tokens,
        sig: &sig,
        key: KEY,
        paths: &paths,
        handler_value: handler_value(kind, every_instance.is_some(), &sig, &paths),
        route: Some(quote!(#pattern)),
        shape: Some(shape(kind, &sig, output_span, &paths)),
    }
    .emit();

    let item = restore_item(&original, &item);
    Ok(quote! {
        #item
        #mount
    })
}

/// The attribute's arguments: the pattern, then, on `#[event]` alone, `every_instance`.
struct Args {
    pattern: LitStr,
    every_instance: Option<Ident>,
}

impl syn::parse::Parse for Args {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let pattern: LitStr = input.parse()?;
        if input.is_empty() {
            return Ok(Args { pattern, every_instance: None });
        }
        input.parse::<syn::Token![,]>()?;
        if input.is_empty() {
            return Ok(Args { pattern, every_instance: None });
        }
        let option: Ident = input.parse()?;
        if option != "every_instance" {
            return Err(syn::Error::new(option.span(), format!("unknown option `{option}`; the one option is `every_instance`, on `#[event]`")));
        }
        if input.peek(syn::Token![=]) {
            return Err(input.error("`every_instance` takes no value: write it bare, as in #[event(\"prices.changed\", every_instance)]"));
        }
        input.parse::<Option<syn::Token![,]>>()?;
        if !input.is_empty() {
            return Err(input.error("`every_instance` is the last argument"));
        }
        Ok(Args { pattern, every_instance: Some(option) })
    }
}

/// `ulo-rpc`'s paths, `transport` naming `ulo-rpc` itself: the generated call reads `Param` and
/// `controller` through `::ulo_rpc::__private`, which re-exports them from `ulo-transport`, and
/// takes the reply probe there too.
fn rpc_paths() -> Paths {
    Paths { core: quote!(::ulo), transport: quote!(::ulo_rpc), this: quote!(::ulo_rpc), marker: quote!(::ulo_rpc::Rpc) }
}

/// A pattern is a subject, channel, queue or topic name: non-empty, without whitespace or control
/// characters, which no broker accepts in one. `ulo-rpc`'s `server.rs` holds a copy, which refuses
/// the same patterns with the same words for a controller mounted by hand; a proc-macro crate
/// exports no function for it to call.
fn check_pattern(pattern: &str) -> Result<(), &'static str> {
    if pattern.is_empty() {
        return Err("a pattern is not empty");
    }
    if pattern.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("a pattern holds no whitespace or control character");
    }
    Ok(())
}

/// The `RpcHandler` the mount function hands `HandlerSpec::new`: the kind's constructor over the
/// call closure, `.every_instance()` where the attribute says so, with the payload kind the
/// parameters note.
fn handler_value(kind: Kind, every_instance: bool, sig: &HandlerSig, paths: &Paths) -> TokenStream {
    let this = &paths.this;
    let call = emit::call_ident();
    let constructor = match kind {
        Kind::Message => quote!(#this::RpcHandler::message),
        Kind::Event => quote!(#this::RpcHandler::event),
    };
    let reach = every_instance.then(|| quote!(.every_instance()));
    let notes = emit::notes(sig, paths);
    let noted = quote!(#this::__private::noted(#constructor(#call)#reach, &#notes));
    if kind == Kind::Event {
        return noted;
    }
    let reply = Ident::new("__ulo_reply", Span::mixed_site());
    let probe = reply_probe(sig, &reply, paths);
    quote! {
        {
            #[allow(unused_imports)]
            use #this::__private::{
                BinaryStreamBare as _, BinaryStreamInResult as _, BinaryStreamNot as _, BinaryValueBare as _, BinaryValueInResult as _,
            };
            #probe
            #this::__private::replying(
                #noted,
                (&&#reply).__ulo_binary_value() || (&&&#reply).__ulo_binary_stream(),
            )
        }
    }
}

/// `.shape(..)`'s argument: the request side from the parameters' notes, the reply side from
/// `ReplyShapeProbe` over the handler's output type. For `#[event]` the block first asserts the
/// output is no stream, spanned at the return type: the stream arms of `__ulo_event_reply` answer
/// `StreamedReplyOnEvent`, which `let (): ()` refuses.
fn shape(kind: Kind, sig: &HandlerSig, output_span: Span, paths: &Paths) -> TokenStream {
    let this = &paths.this;
    let notes = emit::notes(sig, paths);
    let reply = Ident::new("__ulo_reply", Span::mixed_site());
    let probe = reply_probe(sig, &reply, paths);
    let event_check = (kind == Kind::Event).then(|| {
        quote_spanned! {output_span=>
            let (): () = (&&&#reply).__ulo_event_reply();
        }
    });
    let streams = quote_spanned! {output_span=> (&&&#reply).__ulo_streams() };
    quote! {
        {
            #[allow(unused_imports)]
            use #this::__private::{StreamsBare as _, StreamsInResult as _, StreamsNot as _};
            #probe
            #event_check
            #this::__private::shape(#this::__private::streams_request(&#notes), #streams)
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
