//! The router every backend shares, built in `prepare`. A duplicate route, or two patterns that
//! differ only in a parameter's name at one position, whatever their methods, is a
//! `StartupError::Configure` naming both handlers. A route whose static segment holds a `\`, raw or
//! as `%5C`, is one naming its handler, since a request path holding one never reaches routing.
//!
//! A path that matches nothing answers 404, whatever the method. On a matching path, a method no
//! route of the table answers is 501 (RFC 9110 §9.1, §15.6.2), and a method some other route
//! answers is 405 with `Allow`, which RFC 9110 requires; `GET` and `HEAD`, which every
//! general-purpose server supports (§9.1), are 405 there too. `HEAD` is answered from the `GET`
//! handler with the body omitted unless a `HEAD` handler exists. `OPTIONS` without a handler
//! answers 204 with `Allow` and no CORS headers. A preflight an unscoped `Cors` entry answers
//! never reaches routing; under a scoped `Cors` entry the preflight is routed first, as this
//! `Options` miss, and the entry answers it in place of the 204.

pub(crate) mod pattern;

use std::any::type_name;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderValue, Method};
use ulo::{MetaTier, Metadata, ModuleName, MountedHandler, TypeName, Unreached};
use ulo_transport::prepare::{Failure, Names};

use crate::handler::{HandlerFn, HttpHandler};
use crate::cx::PathParams;
use crate::limits::{MaxBody, Timeout};
use crate::pre_dispatch::{ScopedStage, Stage};
use crate::router::pattern::{Pattern, unreachable};
use crate::transport::Http;

/// Every route, by pattern, each with its methods.
pub(crate) struct Router {
    pub(crate) routes: Vec<RouteEntry>,
    /// Every method some route answers, `GET`, `HEAD` and `OPTIONS` always among them: a method
    /// outside it is 501 on a matching path.
    served: Vec<Method>,
    /// The largest body limit any route takes, the server's `max_body` when that is larger: the
    /// limit a request body is read under before routing decides its own.
    pub(crate) max_body_ceiling: u64,
}

/// One pattern and the handlers answering it, by method.
pub(crate) struct RouteEntry {
    pub(crate) pattern: Pattern,
    pub(crate) methods: Vec<(Method, Arc<RouteTarget>)>,
    /// The `Allow` of a 405, and of an `OPTIONS` answered without a handler.
    allow: HeaderValue,
    /// The pattern as the host sees it, every target's `route`: `Routing::Options`.
    route: Arc<str>,
}

/// One matched handler, as `prepare` built it.
pub(crate) struct RouteTarget {
    pub(crate) handler: MountedHandler<Http>,
    pub(crate) call: HandlerFn,
    /// The pattern as written, the controller's prefix applied, for `HttpCx::route`.
    pub(crate) pattern: Arc<str>,
    /// `pattern` under the embedding's mount prefix, as the host sees it: the span's `http.route`
    /// and `Routing::Matched`. The same `Arc` when the app is not nested.
    pub(crate) route: Arc<str>,
    pub(crate) max_body: u64,
    /// The route's `#[meta(Timeout(..))]` as a duration, `None` for no timeout.
    pub(crate) timeout: Option<Duration>,
    /// The pre-dispatch entries whose scope can match a path of this route, middleware and tower
    /// layers in declaration order, composed once here; routes with the same set share one stack.
    pub(crate) stage: Arc<ScopedStage>,
}

/// What routing a request decided.
pub(crate) enum Routed<'r> {
    Found {
        target: &'r Arc<RouteTarget>,
        params: PathParams,
        /// A `HEAD` request answered by the `GET` handler: the body is dropped when written.
        head_from_get: bool,
    },
    NotFound,
    /// A path that matches with no handler for the method, which another route answers: 405 with
    /// this `Allow`.
    MethodNotAllowed { allow: HeaderValue },
    /// A path that matches, with a method no route answers: 501.
    NotImplemented,
    /// `OPTIONS` on a matching path with no `OPTIONS` handler: 204 with this `Allow`, `route` the
    /// pattern as the host sees it.
    Options { allow: HeaderValue, route: Arc<str> },
}

impl Router {
    /// The table for `handlers`, each handler's route joined to its controller's prefix,
    /// with each `Path<T>` check run against its route and each route's scoped pre-dispatch stage
    /// taken from `stage`. `mount` is the embedding's normalized prefix, empty when the app is not
    /// nested, which only the recorded route carries. Every failure is returned, not the first.
    ///
    /// The routes are ordered by precedence, so among patterns matching one path the first is the
    /// most specific: compared left to right, a static segment before a parameter, a parameter
    /// before a rest.
    pub(crate) fn build(
        handlers: &[MountedHandler<Http>],
        default_max_body: u64,
        stage: &Stage,
        mount: &str,
    ) -> Result<Router, Vec<Failure>> {
        let mut errors = Vec::new();
        let mut groups: Vec<Group> = Vec::new();
        let mut zeros: Vec<ZeroTimeout> = Vec::new();
        for handler in handlers {
            let who = Who::of(handler);
            let Some(http) = handler.handler::<HttpHandler>() else {
                errors.push(Failure::naming(vec![who.controller], move |names| {
                    format!("{} is mounted for HTTP with a handler value that is not a `ulo_http::HttpHandler`", who.text(names))
                }));
                continue;
            };
            let info = handler.info();
            let Some(route) = info.route() else {
                errors.push(Failure::naming(vec![who.controller], move |names| {
                    format!("{} is mounted for HTTP with no route; `HandlerSpec::route` sets it", who.text(names))
                }));
                continue;
            };
            let text = match info.prefix() {
                Some(prefix) => Pattern::join(prefix, route),
                None => route.to_owned(),
            };
            let pattern = match Pattern::parse(&text) {
                Ok(pattern) => pattern,
                Err(error) => {
                    errors.push(Failure::naming(vec![who.controller], move |names| format!("{}: {error}", who.text(names))));
                    continue;
                }
            };
            if let Some(segment) = pattern.unreachable_segment() {
                let (pattern, segment) = (pattern.to_string(), segment.to_owned());
                errors.push(
                    Failure::naming(vec![who.controller], move |names| {
                        format!("{}: {}", who.text(names), unreachable(&format!("the route `{pattern}`"), &segment))
                    })
                    .because(Unreached::BackslashSegment),
                );
                continue;
            }
            let names: Vec<&str> = pattern.param_names().collect();
            for check in &http.path_checks {
                let who = who.clone();
                if let Err(reason) = (check.check)(&names) {
                    let (ty, pattern) = (check.ty, pattern.to_string());
                    errors.push(Failure::naming(vec![who.controller, ty], move |names| {
                        format!("{}: `Path<{}>` does not fit the route `{pattern}`: {reason}", who.text(names), names.of(ty))
                    }));
                }
            }
            let timeout = info.meta::<Timeout>().copied();
            if timeout == Some(Timeout::after(Duration::ZERO)) {
                let handler = declared_on_method(info.metadata()).then_some(who.name);
                let route = format!("`{} {pattern}`", http.method());
                match zeros.iter_mut().find(|zero| zero.controller == who.controller && zero.module == who.module && zero.handler == handler) {
                    Some(zero) => zero.routes.push(route),
                    None => zeros.push(ZeroTimeout { controller: who.controller, module: who.module.clone(), handler, routes: vec![route] }),
                }
            }
            let route = if mount.is_empty() { Arc::clone(&pattern.raw) } else { Arc::from(Pattern::join(mount, &pattern.raw)) };
            let target = Arc::new(RouteTarget {
                handler: handler.clone(),
                call: Arc::clone(&http.call),
                pattern: Arc::clone(&pattern.raw),
                route,
                max_body: info.meta::<MaxBody>().map_or(default_max_body, |limit| limit.0),
                timeout: timeout.and_then(Timeout::duration),
                stage: stage.scoped_for(&pattern),
            });
            let method = http.method().clone();
            match groups.iter_mut().find(|group| group.pattern.conflicts(&pattern)) {
                Some(group) if group.pattern.raw != pattern.raw => {
                    let other = group.targets[0].2.clone();
                    let (taken, pattern) = (group.pattern.to_string(), pattern.to_string());
                    errors.push(Failure::naming(vec![other.controller, who.controller], move |names| {
                        format!(
                            "the routes `{taken}` of {} and `{pattern}` of {} differ only in parameter names; one position takes one name",
                            other.text(names),
                            who.text(names)
                        )
                    }));
                }
                Some(group) => match group.targets.iter().find(|(existing, _, _)| *existing == method) {
                    Some((_, _, other)) => {
                        let (other, pattern) = (other.clone(), pattern.to_string());
                        errors.push(Failure::naming(vec![other.controller, who.controller], move |names| {
                            format!("{} and {} both answer `{method} {pattern}`", other.text(names), who.text(names))
                        }));
                    }
                    None => group.targets.push((method, target, who)),
                },
                None => groups.push(Group { pattern, targets: vec![(method, target, who)] }),
            }
        }
        errors.extend(zeros.into_iter().map(ZeroTimeout::failure));
        if !errors.is_empty() {
            return Err(errors);
        }
        let mut routes: Vec<RouteEntry> = groups
            .into_iter()
            .map(|group| {
                let methods: Vec<(Method, Arc<RouteTarget>)> = group.targets.into_iter().map(|(method, target, _)| (method, target)).collect();
                let allow = allow_of(&methods);
                // A group holds one target at least, and its targets share one pattern.
                let route = Arc::clone(&methods[0].1.route);
                RouteEntry { pattern: group.pattern, methods, allow, route }
            })
            .collect();
        routes.sort_by_cached_key(|entry| entry.pattern.precedence());
        let mut served = vec![Method::GET, Method::HEAD, Method::OPTIONS];
        for (method, _) in routes.iter().flat_map(|entry| &entry.methods) {
            if !served.contains(method) {
                served.push(method.clone());
            }
        }
        let max_body_ceiling = routes.iter().flat_map(|entry| &entry.methods).map(|(_, target)| target.max_body).fold(default_max_body, u64::max);
        Ok(Router { routes, served, max_body_ceiling })
    }

    /// The most specific pattern matching `path` decides: its handler for `method`, then a `GET`
    /// handler for a `HEAD`, then 204 with `Allow` for an `OPTIONS`, then 501 for a method no
    /// route answers, then 405 with `Allow`. A less specific pattern holding a handler for the
    /// method is not consulted, since the path names the resource and the method is checked
    /// against that resource. A path no pattern matches is `NotFound` before the method is read,
    /// so an embedding forwarding its misses hands the host every request off the app's paths.
    pub(crate) fn route(&self, method: &Method, path: &str) -> Routed<'_> {
        let path = pattern::normalize(path);
        let pieces = pattern::split(path);
        for entry in &self.routes {
            let Some(params) = entry.pattern.match_split(path, &pieces) else {
                continue;
            };
            if let Some(target) = entry.target(method) {
                return Routed::Found { target, params, head_from_get: false };
            }
            if *method == Method::HEAD
                && let Some(target) = entry.target(&Method::GET)
            {
                return Routed::Found { target, params, head_from_get: true };
            }
            if *method == Method::OPTIONS {
                return Routed::Options { allow: entry.allow.clone(), route: Arc::clone(&entry.route) };
            }
            if !self.served.contains(method) {
                return Routed::NotImplemented;
            }
            return Routed::MethodNotAllowed { allow: entry.allow.clone() };
        }
        Routed::NotFound
    }

    /// The methods the route matching `path` declares, in declaration order, as `route` would
    /// choose it; `None` when no route matches. `HEAD` and `OPTIONS` appear only when declared.
    pub(crate) fn declared_methods(&self, path: &str) -> Option<impl Iterator<Item = &Method>> {
        let path = pattern::normalize(path);
        let pieces = pattern::split(path);
        let entry = self.routes.iter().find(|entry| entry.pattern.match_split(path, &pieces).is_some())?;
        Some(entry.methods.iter().map(|(method, _)| method))
    }
}

impl RouteEntry {
    fn target(&self, method: &Method) -> Option<&Arc<RouteTarget>> {
        self.methods.iter().find(|(candidate, _)| candidate == method).map(|(_, target)| target)
    }
}

/// The routes sharing one pattern while the table is built, each with the handler it names in
/// errors.
struct Group {
    pattern: Pattern,
    targets: Vec<(Method, Arc<RouteTarget>, Who)>,
}

/// A handler as a route-table failure names it, `` `Users::list` in UsersModule ``: two
/// registrations of one controller type, in two modules, can mount different handlers.
#[derive(Clone)]
struct Who {
    controller: TypeName,
    module: ModuleName,
    name: &'static str,
}

impl Who {
    fn of(handler: &MountedHandler<Http>) -> Who {
        Who {
            controller: handler.controller().key().type_name(),
            module: handler.info().module_name().clone(),
            name: handler.name(),
        }
    }

    fn text(&self, names: &Names) -> String {
        format!("`{}::{}` in {}", names.of(self.controller), self.name, self.module)
    }
}

/// One zero `#[meta(Timeout(..))]` declaration and the routes that run with it, in declaration
/// order: one failure per declaration, however many routes it reaches.
struct ZeroTimeout {
    controller: TypeName,
    module: ModuleName,
    /// The handler declaring it, `None` for the `#[handlers]` impl.
    handler: Option<&'static str>,
    routes: Vec<String>,
}

impl ZeroTimeout {
    fn failure(self) -> Failure {
        let ZeroTimeout { controller, module, handler, routes } = self;
        let routes = routes.join(", ");
        Failure::naming(vec![controller], move |names| {
            let declared = match handler {
                Some(name) => format!("on the handler {}", Who { controller, module: module.clone(), name }.text(names)),
                None => format!("on the `#[handlers]` impl of `{}` in {module}", names.of(controller)),
            };
            format!(
                "`#[meta(Timeout(..))]` {declared} would cancel every request on {routes}; write `Timeout::OFF` to turn the \
                 timeout off"
            )
        })
    }
}

/// Whether the `Timeout` a handler takes is the method's own. The method's declaration wins over
/// the controller's, so it is the method's whenever the method has one.
fn declared_on_method(metadata: &Metadata) -> bool {
    metadata.entries().any(|(name, tier)| tier == MetaTier::Method && name == type_name::<Timeout>())
}

/// The methods a pattern answers, in declaration order: `HEAD` beside `GET` when only `GET` is
/// declared, since `GET` answers it, and `OPTIONS`, which the router answers itself.
fn allow_of(methods: &[(Method, Arc<RouteTarget>)]) -> HeaderValue {
    let mut names: Vec<&str> = methods.iter().map(|(method, _)| method.as_str()).collect();
    if !names.contains(&"HEAD")
        && let Some(get) = names.iter().position(|name| *name == "GET")
    {
        names.insert(get + 1, "HEAD");
    }
    if !names.contains(&"OPTIONS") {
        names.push("OPTIONS");
    }
    // Method names are tokens, which a header value always admits.
    HeaderValue::from_str(&names.join(", ")).unwrap_or_else(|_| HeaderValue::from_static("OPTIONS"))
}
