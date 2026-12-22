//! The items a transport attribute owes `#[handlers]` for one handler (see [`crate::protocol`]).
//!
//! For `#[ulo_http::get("/users/{id}")] async fn get(&self, id: Path<u64>, user: Ext<CurrentUser>)
//! -> Result<Json<User>, UserError>` inside a `#[handlers]` impl with one impl-level
//! `#[interceptors(value = Timing::new())]`, the expansion is, in shape:
//!
//! ```text
//! async fn get(&self, id: Path<u64>, user: Ext<CurrentUser>) -> Result<Json<User>, UserError> { .. }
//!
//! #[doc(hidden)] #[allow(non_upper_case_globals, dead_code)]
//! const __ULO_KEY_get: &'static str = <::ulo_http::Http as ::ulo::Transport>::KEY;
//!
//! #[doc(hidden)] #[allow(non_upper_case_globals)]
//! const __ULO_CHECKS_get: () = { assert!(!(<Path<u64> as P<Http, _>>::CONSUMES_BODY && ..), "..") };
//!
//! #[doc(hidden)]
//! fn __ulo_mount_get<__UloV0: ::ulo::Interceptor<::ulo_http::Http>>(
//!     m: &mut ::ulo::Mount<'_>,
//!     __ulo_shared: &::ulo::__private::Shared<(::ulo::__private::Arc<__UloV0>,)>,
//! ) {
//!     let (controller, method) = ::ulo::__private::__enhancer_specs!(::ulo_http::Http, "http", __ulo_shared, <tokens>);
//!     let mut meta = ::ulo::Metadata::new(); /* meta.controller(..); meta.method(..); */
//!     let mut dependencies = ::ulo::Dependencies::default();
//!     ::ulo::Dependencies::handler_param(&mut dependencies, "id", |d| <Path<u64> as P<Http, _>>::dependencies(d)); /* one per parameter */
//!     let handler = <transport's handler value, its call closure built from `call_body`>;
//!     m.handler(::ulo::HandlerSpec::new("get", handler)
//!         .controller(controller).method(method).meta(meta).route(..).shape(..).dependencies(dependencies));
//! }
//! ```
//!
//! `P` is `<transport>::__private::Param`. The call closure's body, from [`call_body`]:
//!
//! ```text
//! let __ulo_arg0: Path<u64> = <Path<u64> as P<Http, _>>::extract(&cx).await?;
//! let __ulo_arg1: Ext<CurrentUser> = <Ext<CurrentUser> as P<Http, _>>::extract(&cx).await?;
//! let __ulo_this = <transport>::__private::controller::<Self, Http>(&cx).await?;
//! let __ulo_out = Self::get(&*__ulo_this, __ulo_arg0, __ulo_arg1).await;
//! (&&&<transport>::__private::IntoReplyProbe::<Http, _>::new(__ulo_out)).__ulo_into_reply(&cx)
//! ```
//!
//! Parameters extract in order, inside `dispatch`'s call, so after every guard admits. A
//! `self: Arc<Self>` receiver is passed `::ulo::Dep::into_arc(__ulo_this)`.

use proc_macro2::{Span, TokenStream};
use quote::{quote, quote_spanned};
use syn::spanned::Spanned;
use syn::{Ident, LitStr};

use crate::params::{HandlerSig, Receiver};
use crate::paths::Paths;
use crate::protocol::{HandlerTokens, MetaExpr, MetaTokens};
use crate::{body, keys, reply, shared};

/// One handler's three owed items.
pub struct MountFn<'a> {
    /// What [`protocol::take_handler_attr`](crate::protocol::take_handler_attr) parsed.
    pub tokens: &'a HandlerTokens,
    /// What [`params::analyze`](crate::params::analyze) read off the method.
    pub sig: &'a HandlerSig,
    /// The transport's key as a literal, which `__enhancer_specs!` filters scoped entries by. It
    /// equals `<Marker as Transport>::KEY`; the transport crate keeps the two in step.
    pub key: &'a str,
    /// The crate paths the generated code names.
    pub paths: &'a Paths,
    /// An expression evaluating to the transport's handler value, the `H` of `HandlerSpec<T, H>`.
    /// It may name [`call_ident`], bound by the mount function to the call closure, and
    /// [`mount_param_ident`], the mount function's `&mut Mount<'_>`: a WebSocket message handler's
    /// value is a block that first calls `<m>.once::<Self>(..)` to mount its gateway's connect
    /// handler.
    pub handler_value: TokenStream,
    /// `.route(..)`'s argument, when the transport has one.
    pub route: Option<TokenStream>,
    /// `.shape(..)`'s argument, when the handler's shape is not `Unary`.
    pub shape: Option<TokenStream>,
}

impl MountFn<'_> {
    /// `__ULO_KEY_<name>`, `__ULO_CHECKS_<name>` and `__ulo_mount_<name>`, as impl items.
    ///
    /// A handler with a type or const parameter gets a `compile_error!` spanned at its name in
    /// place of a working mount function: the call names each parameter's type inside the mount
    /// function, where the method's own parameters are not in scope. The three items are still
    /// written, empty, so `#[handlers]`'s reads of them resolve and the refusal is the one error.
    pub fn emit(&self) -> TokenStream {
        let name = self.tokens.name();
        let handler = &self.tokens.handler;
        let span = handler.span();
        let core = &self.paths.core;
        let marker = &self.paths.marker;
        let key_const = keys::key_const(&name, span, self.paths);
        let checks_const = keys::checks_const_ident(&name, span);
        let mount_fn = mount_fn_ident(&name, span);
        let values = shared::shared_values(&self.tokens.controller);
        let (generics, shared_ty) = shared::mount_generics(&values, self.key, handler, self.paths);
        let shared = shared::shared_ident();
        let m = mount_param_ident();

        if self.sig.is_generic {
            let message = format!(
                "`{name}` declares a type or const parameter; a handler is not generic, since the generated call \
                 names each parameter's type outside the method"
            );
            return quote_spanned! {span=>
                #key_const

                #[doc(hidden)]
                #[allow(non_upper_case_globals)]
                const #checks_const: () = ();

                #[doc(hidden)]
                fn #mount_fn #generics(#m: &mut #core::Mount<'_>, #shared: #shared_ty) {
                    let _ = (#m, #shared);
                }

                ::core::compile_error!(#message);
            };
        }

        let checks = body::consumer_checks(&self.sig.params, self.paths);
        let key = LitStr::new(self.key, Span::call_site());
        let tokens = self.tokens;
        let call = call_ident();
        let call_closure = call_closure(self.sig, self.paths);
        let handler_value = &self.handler_value;
        let meta = metadata(&self.tokens.meta, self.paths);
        let dependencies = dependencies(self.sig, self.paths);
        let route = self.route.as_ref().map(|route| quote!(.route(#route)));
        let shape = self.shape.as_ref().map(|shape| quote!(.shape(#shape)));
        let name_literal = LitStr::new(&name, span);
        let [controller, method, value] =
            ["__ulo_controller", "__ulo_method", "__ulo_handler"].map(|local| Ident::new(local, Span::mixed_site()));

        quote! {
            #key_const

            #[doc(hidden)]
            #[allow(non_upper_case_globals)]
            const #checks_const: () = #checks;

            #[doc(hidden)]
            fn #mount_fn #generics(#m: &mut #core::Mount<'_>, #shared: #shared_ty) {
                let _ = #shared;
                let (#controller, #method) = #core::__private::__enhancer_specs!(#marker, #key, #shared, #tokens);
                let #call = #call_closure;
                let #value = #handler_value;
                #m.handler(
                    #core::HandlerSpec::<#marker, _>::new(#name_literal, #value)
                        .controller(#controller)
                        .method(#method)
                        .meta(#meta)
                        #route
                        #shape
                        .dependencies(#dependencies),
                );
            }
        }
    }
}

/// `__ulo_call`, the binding of the call closure inside the mount function.
pub fn call_ident() -> Ident {
    Ident::new("__ulo_call", Span::mixed_site())
}

/// `__ulo_m`, the mount function's `&mut ::ulo::Mount<'_>` parameter.
pub fn mount_param_ident() -> Ident {
    Ident::new("__ulo_m", Span::mixed_site())
}

/// `__ulo_mount_<name>`.
pub fn mount_fn_ident(name: &str, span: Span) -> Ident {
    Ident::new(&format!("__ulo_mount_{name}"), span)
}

/// `move |cx: <Marker as Transport>::Cx| -> ::ulo::BoxFuture<'static, Result<Reply, ::ulo::BoxError>>
/// { Box::pin(async move { <call_body> }) }`, cloneable into the transport's handler value.
pub fn call_closure(sig: &HandlerSig, paths: &Paths) -> TokenStream {
    let core = &paths.core;
    let marker = &paths.marker;
    let cx = Ident::new("__ulo_cx", Span::mixed_site());
    let body = call_body(sig, &cx, paths);
    quote! {
        move |#cx: <#marker as #core::Transport>::Cx| -> #core::BoxFuture<
            'static,
            ::core::result::Result<<#marker as #core::Transport>::Reply, #core::BoxError>,
        > {
            ::std::boxed::Box::pin(async move { #body })
        }
    }
}

/// The statements of the call: extract each parameter, resolve the controller, call the method,
/// probe the reply. `cx` names the context binding.
pub fn call_body(sig: &HandlerSig, cx: &Ident, paths: &Paths) -> TokenStream {
    let core = &paths.core;
    let transport = &paths.transport;
    let marker = &paths.marker;
    let args: Vec<Ident> =
        sig.params.iter().map(|param| Ident::new(&format!("__ulo_arg{}", param.index), Span::mixed_site())).collect();
    let extractions = sig.params.iter().zip(&args).map(|(param, arg)| {
        let ty = &param.ty;
        let gates = &param.gates;
        quote_spanned! {param.span=>
            #(#gates)*
            let #arg: #ty = <#ty as #transport::__private::Param<#marker, _>>::extract(&#cx).await?;
        }
    });
    let args = gated_args(sig, &args);
    let this = Ident::new("__ulo_this", Span::mixed_site());
    let out = Ident::new("__ulo_out", Span::mixed_site());
    let receiver = match sig.receiver {
        Receiver::Ref => quote!(&*#this),
        Receiver::Arc => quote!(#core::Dep::into_arc(#this)),
    };
    let method = &sig.ident;
    let awaited = sig.is_async.then(|| quote!(.await));
    let call = quote_spanned! {method.span()=>
        Self::#method(#receiver, #(#args),*) #awaited
    };
    let reply = reply::reply_call(&out, cx, paths);
    quote! {
        #(#extractions)*
        let #this = #transport::__private::controller::<Self, #marker>(&#cx).await?;
        let #out = #call;
        #reply
    }
}

/// Each of `args`, one per parameter of `sig`, under its parameter's gates: a call argument takes a
/// `#[cfg]` as a statement does, so a call written with these passes what the compiled signature
/// takes.
pub fn gated_args(sig: &HandlerSig, args: &[Ident]) -> Vec<TokenStream> {
    sig.params
        .iter()
        .zip(args)
        .map(|(param, arg)| {
            let gates = &param.gates;
            quote!(#(#gates)* #arg)
        })
        .collect()
}

/// A block evaluating to every parameter's notes for its transport, in the signature's order,
/// each under its parameter's gates and spanned at it:
///
/// ```text
/// {
///     let mut __ulo_notes = <transport>::__private::ParamNotes::default();
///     <Path<u64> as <transport>::__private::Param<Http, _>>::notes(&mut __ulo_notes); /* one per parameter */
///     __ulo_notes
/// }
/// ```
///
/// A transport's handler value reads it: HTTP's `Path<T>` checks and `Host<T>` reads, RPC's
/// payload kind and, in its shape, the streamed request. A transport whose handler value reads no
/// notes does not call it. The type is named through [`Paths::transport`], whose `__private`
/// re-exports `ParamNotes` beside `Param`.
pub fn notes(sig: &HandlerSig, paths: &Paths) -> TokenStream {
    let transport = &paths.transport;
    let marker = &paths.marker;
    let notes = Ident::new("__ulo_notes", Span::mixed_site());
    let calls = sig.params.iter().map(|param| {
        let ty = &param.ty;
        let gates = &param.gates;
        quote_spanned! {param.span=>
            #(#gates)*
            <#ty as #transport::__private::Param<#marker, _>>::notes(&mut #notes);
        }
    });
    quote! {
        {
            #[allow(unused_mut)]
            let mut #notes = <#transport::__private::ParamNotes as ::core::default::Default>::default();
            #(#calls)*
            #notes
        }
    }
}

/// `let mut dependencies = ::ulo::Dependencies::default();` followed by each parameter's
/// `::ulo::Dependencies::handler_param(&mut dependencies, "svc", |d| <Ty as Param<Marker, _>>::dependencies(d));`,
/// evaluating to `dependencies`. The name is [`Param::ident`](crate::params::Param::ident), so a
/// wiring report names a parameter reading the container as ``param `svc` `` whether the call or
/// the container builds it, through the method a handler written by hand calls. A destructuring
/// pattern has no name and goes through `::ulo::__private::handler_param_at` with
/// [`Param::index`](crate::params::Param::index), printed as `param #n` from the parameter's
/// position in the signature.
pub fn dependencies(sig: &HandlerSig, paths: &Paths) -> TokenStream {
    let core = &paths.core;
    let transport = &paths.transport;
    let marker = &paths.marker;
    let dependencies = Ident::new("__ulo_dependencies", Span::mixed_site());
    let reads = sig.params.iter().map(|param| {
        let ty = &param.ty;
        // A closure around a call, rather than the path as a function value: a type that is no
        // `Param` then fails once, at the call spanned on the parameter, and not a second time
        // as the closure argument's bound.
        let d = Ident::new("__ulo_d", Span::mixed_site());
        let declare = quote_spanned!(param.span=> |#d: &mut #core::Dependencies| <#ty as #transport::__private::Param<#marker, _>>::dependencies(#d));
        let read = match &param.ident {
            Some(ident) => quote_spanned! {param.span=>
                #core::Dependencies::handler_param(&mut #dependencies, #ident, #declare);
            },
            None => {
                let index = param.index;
                quote_spanned! {param.span=>
                    #core::__private::handler_param_at(&mut #dependencies, #index, #declare);
                }
            }
        };
        let gates = &param.gates;
        quote_spanned! {param.span=>
            #(#gates)*
            #read
        }
    });
    quote! {
        {
            #[allow(unused_mut)]
            let mut #dependencies = <#core::Dependencies as ::core::default::Default>::default();
            #(#reads)*
            #dependencies
        }
    }
}

/// A block evaluating to the handler's `::ulo::Metadata`: `controller(expr)` per impl-level
/// declaration and `method(expr)` per method-level one, each spanned at its expression and
/// compiled under its gates, built once when the handler mounts. Both are called by path: method
/// syntax on the owned `Metadata` would reach a user trait's `controller(&self)` implemented for
/// every type one autoref step before the inherent `&mut self` method.
///
/// Each value first passes the transport probe, spanned at the value and under the same
/// gates, so a metadata type naming another transport fails E0308 where it is written:
///
/// ```text
/// let __ulo_value = <expr>;
/// let (): () = (&&&::ulo::__private::MetaProbe::<Marker, _>::new(&__ulo_value)).__ulo_check();
/// ::ulo::Metadata::method(&mut __ulo_meta, __ulo_value);
/// ```
pub fn metadata(meta: &MetaTokens, paths: &Paths) -> TokenStream {
    let core = &paths.core;
    let marker = &paths.marker;
    let metadata = Ident::new("__ulo_meta", Span::mixed_site());
    let value = Ident::new("__ulo_value", Span::mixed_site());
    let declare = |tier: &str, declared: &MetaExpr| {
        let MetaExpr { gates, expr } = declared;
        let tier = Ident::new(tier, expr.span());
        let probe = quote_spanned! {expr.span()=>
            let (): () = (&&&#core::__private::MetaProbe::<#marker, _>::new(&#value)).__ulo_check();
        };
        quote_spanned! {expr.span()=>
            #(#gates)*
            {
                let #value = #expr;
                #probe
                #core::Metadata::#tier(&mut #metadata, #value);
            }
        }
    };
    let controller = meta.controller.iter().map(|declared| declare("controller", declared));
    let method = meta.method.iter().map(|declared| declare("method", declared));
    quote! {
        {
            #[allow(unused_imports)]
            use #core::__private::{MetaAny as _, MetaOther as _, MetaSame as _};
            #[allow(unused_mut)]
            let mut #metadata = #core::Metadata::new();
            #(#controller)*
            #(#method)*
            #metadata
        }
    }
}
