//! Routing as every backend sees it: a trailing slash is insignificant, `{name}` and `{*rest}`
//! parameters are decoded but for `%2F` and typed, a path with a `.` or `..` segment or a `\`,
//! raw or as `%5C`, is refused before routing, a static segment outranks a parameter, one path carries one
//! handler per verb, a miss is 404, 405 or 501 by the precedence RFC 9110 gives, and a route table
//! that cannot be built is refused by `listen()` naming the controllers involved, a segment written
//! `:id` or `*rest` among them.

mod o1_support;

use http::{Method, StatusCode};
use o1_support::{Call, Running, refusal_entries, refusal_names, refusals, refused, start};
use ulo::{ModuleDef, TypeName, controller, handlers};
use ulo_http::{HttpCx, Path, Routing};

#[controller]
struct Pages;

#[handlers]
impl Pages {
    #[ulo_http::get("/a")]
    fn a(&self) -> &'static str {
        "a"
    }

    #[ulo_http::get("/")]
    fn index(&self) -> &'static str {
        "index"
    }

    /// The value as `Path` parsed it, as `HttpCx::param` read it, and the pattern that matched.
    #[ulo_http::get("/users/{id}")]
    fn user(&self, cx: HttpCx, Path(id): Path<u64>) -> String {
        format!("{id}|{}|{}", cx.param("id").unwrap_or("-"), cx.route().unwrap_or("-"))
    }

    /// The value as `Path` read it, then as `HttpCx::param` read it.
    #[ulo_http::get("/names/{name}")]
    fn named(&self, cx: HttpCx, Path(name): Path<String>) -> String {
        format!("{name}|{}", cx.param("name").unwrap_or("-"))
    }

    #[ulo_http::get("/files/{name}")]
    fn files_by_name(&self, Path(name): Path<String>) -> String {
        format!("param:{name}")
    }

    #[ulo_http::get("/files/new")]
    fn files_new(&self) -> &'static str {
        "static"
    }

    #[ulo_http::get("/assets/{*rest}")]
    fn assets(&self, Path(rest): Path<String>) -> String {
        rest
    }

    #[ulo_http::get("/shared")]
    fn shared_get(&self) -> &'static str {
        "get"
    }

    #[ulo_http::post("/shared")]
    fn shared_post(&self) -> &'static str {
        "post"
    }

    /// The table's one `PUT`, which makes `PUT` a method the server answers on another path.
    #[ulo_http::put("/writable")]
    fn writable(&self) -> &'static str {
        "put"
    }
}

#[controller]
struct Versioned;

#[handlers]
impl Versioned {
    #[ulo_http::get("/items/{id}")]
    fn item(&self, cx: HttpCx) -> String {
        cx.route().unwrap_or("-").to_owned()
    }
}

fn pages(m: &mut ModuleDef<'_>) {
    m.controller::<Pages>();
    m.controller::<Versioned>().at("/v1/");
}

async fn running() -> Running {
    start(pages).await
}

#[tokio::test]
async fn a_trailing_slash_reaches_the_same_handler_as_none() {
    let app = running().await;

    for path in ["/a", "/a/"] {
        let reply = app.send(Call::get(path)).await;
        assert_eq!((reply.status, reply.text()), (StatusCode::OK, "a".to_owned()), "{path}");
        assert_eq!(reply.matched(), Some(("/a".to_owned(), "a")), "{path}");
    }
    app.stop().await;
}

#[tokio::test]
async fn the_root_path_is_not_emptied_by_the_slash_rule() {
    let app = running().await;

    let reply = app.send(Call::get("/")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "index".to_owned()));
    assert_eq!(reply.matched(), Some(("/".to_owned(), "index")));
    app.stop().await;
}

#[tokio::test]
async fn a_parameter_is_parsed_named_and_matched_to_its_pattern_with_or_without_a_trailing_slash() {
    let app = running().await;

    for path in ["/users/42", "/users/42/"] {
        let reply = app.send(Call::get(path)).await;
        assert_eq!((reply.status, reply.text()), (StatusCode::OK, "42|42|/users/{id}".to_owned()), "{path}");
    }
    app.stop().await;
}

#[tokio::test]
async fn a_parameter_that_does_not_parse_is_a_bad_request_and_an_empty_one_matches_no_route() {
    let app = running().await;

    let reply = app.send(Call::get("/users/abc")).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.matched(), Some(("/users/{id}".to_owned(), "user")), "the route matched and its extractor refused");

    // `/users/` is `/users` once the slash is dropped: no segment for `{id}`.
    let reply = app.send(Call::get("/users/")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.matched(), None);
    app.stop().await;
}

#[tokio::test]
async fn a_parameter_is_percent_decoded_except_for_an_encoded_slash_which_stays_as_sent() {
    let app = running().await;

    // The handler receives the three characters `%2F`, in the case the client wrote them, and
    // never a `/`, so a value from one segment holds no separator.
    for (sent, value) in [
        ("a%20b%2Fc", "a b%2Fc"),
        ("a%2fb", "a%2fb"),
        ("..%2F..%2Fetc%2Fpasswd", "..%2F..%2Fetc%2Fpasswd"),
        // `%25` decodes once, so `%252F` reaches the handler as the same text as `%2F`.
        ("a%252Fb", "a%2Fb"),
    ] {
        let reply = app.send(Call::get(&format!("/names/{sent}"))).await;
        assert_eq!((reply.status, reply.text()), (StatusCode::OK, format!("{value}|{value}")), "/names/{sent}");
        assert_eq!(reply.matched(), Some(("/names/{name}".to_owned(), "named")), "/names/{sent}");
    }
    app.stop().await;
}

#[tokio::test]
async fn a_rest_parameter_keeps_an_encoded_slash_so_each_slash_in_it_is_one_the_client_sent() {
    let app = running().await;

    let reply = app.send(Call::get("/assets/a%2Fb/c%20d")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "a%2Fb/c d".to_owned()));
    app.stop().await;
}

#[tokio::test]
async fn a_dot_segment_raw_or_encoded_is_refused_400_before_routing() {
    let app = running().await;

    for path in [
        "/assets/..",
        "/assets/a/../b",
        "/assets/./b",
        "/assets/%2e%2e/b",
        "/assets/%2E%2E/b",
        "/assets/.%2e/b",
        "/assets/%2e./b",
        "/assets/%2e/b",
        "/names/..",
        "/../a",
        "/nowhere/../a",
        "/assets/a/../",
    ] {
        let reply = app.send(Call::get(path)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{path}");
        assert!(reply.header("content-type").is_some_and(|value| value.starts_with("application/problem+json")), "{path}");
        assert_eq!(reply.json()["detail"], "the path holds a `.` or `..` segment", "{path}");
        assert!(matches!(reply.routing, Some(Routing::Unrouted)), "{path}: answered before routing, {:?}", reply.routing);
    }
    app.stop().await;
}

#[tokio::test]
async fn a_backslash_raw_or_encoded_is_refused_400_before_routing_in_any_parameter_and_any_path() {
    let app = running().await;

    for path in [
        "/names/a\\b",
        "/names/a%5Cb",
        "/names/a%5cb",
        "/files/..%5C..%5Cwindows",
        // Past the dot-segment check, which splits on `/`, a Windows join would climb out here.
        "/assets/a%5C..%5C..",
        "/assets/css/a\\..\\..",
        "/nowhere\\x",
        "/nowhere/%5C",
    ] {
        let reply = app.send(Call::get(path)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{path}");
        assert!(reply.header("content-type").is_some_and(|value| value.starts_with("application/problem+json")), "{path}");
        assert_eq!(reply.json()["detail"], "the path holds a `\\`, raw or as `%5C`", "{path}");
        assert!(matches!(reply.routing, Some(Routing::Unrouted)), "{path}: answered before routing, {:?}", reply.routing);
    }
    // Decoded once, `%255C` is the text `%5C`, which holds no `\`.
    let reply = app.send(Call::get("/assets/a%255Cb")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "a%5Cb".to_owned()));
    app.stop().await;
}

#[tokio::test]
async fn a_segment_that_only_contains_dots_or_a_twice_encoded_dot_is_routed() {
    let app = running().await;

    for (path, value) in [
        ("/assets/.../b", ".../b"),
        ("/assets/a./b", "a./b"),
        ("/assets/.hidden", ".hidden"),
        // Decoded once, `%252e` is the text `%2e`, which names no dot segment at this layer.
        ("/assets/%252e%252e/b", "%2e%2e/b"),
    ] {
        let reply = app.send(Call::get(path)).await;
        assert_eq!((reply.status, reply.text()), (StatusCode::OK, value.to_owned()), "{path}");
    }
    app.stop().await;
}

#[tokio::test]
async fn a_static_segment_outranks_a_parameter_whatever_order_they_were_declared_in() {
    let app = running().await;

    let reply = app.send(Call::get("/files/new")).await;
    assert_eq!(reply.matched(), Some(("/files/new".to_owned(), "files_new")));
    let reply = app.send(Call::get("/files/old")).await;
    assert_eq!(reply.matched(), Some(("/files/{name}".to_owned(), "files_by_name")));
    assert_eq!(reply.text(), "param:old");
    app.stop().await;
}

#[tokio::test]
async fn a_rest_parameter_takes_the_remaining_segments_decoded_and_needs_at_least_one() {
    let app = running().await;

    let reply = app.send(Call::get("/assets/css/site%20v2.css")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "css/site v2.css".to_owned()));
    assert_eq!(reply.matched(), Some(("/assets/{*rest}".to_owned(), "assets")));

    for path in ["/assets", "/assets/"] {
        let reply = app.send(Call::get(path)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}: no segment for `{{*rest}}`");
    }
    app.stop().await;
}

#[tokio::test]
async fn one_path_answers_each_verb_with_its_own_handler_and_lists_them_in_allow_for_the_rest() {
    let app = running().await;

    let get = app.send(Call::get("/shared")).await;
    assert_eq!((get.text(), get.matched()), ("get".to_owned(), Some(("/shared".to_owned(), "shared_get"))));
    let post = app.send(Call::new(Method::POST, "/shared")).await;
    assert_eq!((post.text(), post.matched()), ("post".to_owned(), Some(("/shared".to_owned(), "shared_post"))));

    // One value in declaration order, `HEAD` beside the `GET` that answers it, `OPTIONS` last.
    let expected = ["GET, HEAD, POST, OPTIONS"];
    let put = app.send(Call::new(Method::PUT, "/shared")).await;
    assert_eq!(put.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(put.values("allow"), expected);
    let options = app.send(Call::new(Method::OPTIONS, "/shared")).await;
    assert_eq!(options.status, StatusCode::NO_CONTENT);
    assert_eq!(options.values("allow"), expected);
    app.stop().await;
}

/// The precedence of a miss, RFC 9110 §9.1 and §15.6.2 with the path read first:
///
/// | Path | Method | Answer |
/// |---|---|---|
/// | no route matches | any, an unknown one included | 404 |
/// | a route matches | one it declares | its handler |
/// | a route matches | `HEAD`, the route declaring `GET` | the `GET` handler, no body |
/// | a route matches | `OPTIONS`, undeclared | 204 with the path's `Allow` |
/// | a route matches | one another route declares, or `GET` or `HEAD` | 405 with the path's `Allow` |
/// | a route matches | one no route declares | 501 |
#[tokio::test]
async fn a_miss_is_404_off_every_path_and_on_a_path_501_for_a_method_no_route_answers_and_405_for_one_another_does() {
    let app = running().await;
    let send = |method: &str, path: &str| app.send(Call::new(Method::from_bytes(method.as_bytes()).expect("a method"), path));

    for (method, path) in [("PROPFIND", "/nowhere"), ("PUT", "/nowhere"), ("GET", "/nowhere"), ("DELETE", "/nowhere")] {
        let reply = send(method, path).await;
        assert_eq!((reply.status, reply.routing.clone().map(|r| format!("{r:?}"))), (StatusCode::NOT_FOUND, Some("NotFound".to_owned())), "{method} {path}");
    }
    for method in ["PROPFIND", "PURGE", "DELETE", "PATCH", "TRACE", "CONNECT"] {
        let reply = send(method, "/shared").await;
        assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED, "{method} /shared: no route answers it");
        assert!(reply.header("content-type").is_some_and(|value| value.starts_with("application/problem+json")), "{method}");
        assert_eq!(reply.header("allow"), None, "{method}: a 501 carries no `Allow`");
        assert!(matches!(reply.routing, Some(Routing::MethodNotImplemented)), "{method}: {:?}", reply.routing);
        assert_eq!(reply.json()["detail"], format!("no route of this server answers `{method}`"));
    }
    for (method, path, allow) in [("PUT", "/shared", "GET, HEAD, POST, OPTIONS"), ("GET", "/writable", "PUT, OPTIONS"), ("HEAD", "/writable", "PUT, OPTIONS"), ("POST", "/a", "GET, HEAD, OPTIONS")] {
        let reply = send(method, path).await;
        assert_eq!((reply.status, reply.header("allow")), (StatusCode::METHOD_NOT_ALLOWED, Some(allow)), "{method} {path}");
        assert!(matches!(reply.routing, Some(Routing::MethodNotAllowed)), "{method} {path}: {:?}", reply.routing);
    }
    let options = send("OPTIONS", "/writable").await;
    assert_eq!((options.status, options.header("allow")), (StatusCode::NO_CONTENT, Some("PUT, OPTIONS")));
    app.stop().await;
}

#[tokio::test]
async fn a_controller_prefix_joins_the_route_whatever_slashes_either_side_carries() {
    let app = running().await;

    let reply = app.send(Call::get("/v1/items/9")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "/v1/items/{id}".to_owned()));
    let unprefixed = app.send(Call::get("/items/9")).await;
    assert_eq!(unprefixed.status, StatusCode::NOT_FOUND);
    app.stop().await;
}

#[controller]
struct SlashFirst;

#[handlers]
impl SlashFirst {
    #[ulo_http::get("/dup")]
    fn dup(&self) -> &'static str {
        "first"
    }
}

#[controller]
struct SlashLast;

#[handlers]
impl SlashLast {
    #[ulo_http::get("/dup/")]
    fn dup(&self) -> &'static str {
        "second"
    }
}

fn same_route_up_to_a_slash(m: &mut ModuleDef<'_>) {
    m.controller::<SlashFirst>();
    m.controller::<SlashLast>();
}

#[tokio::test]
async fn two_routes_equal_up_to_a_trailing_slash_are_refused_naming_both_controllers() {
    let error = refused(same_route_up_to_a_slash).await;

    assert_eq!(refusals(&error), 1, "one transport refused: {error}");
    let names = refusal_names(&error);
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.contains(&TypeName::of::<SlashFirst>()), "{names:?}");
    assert!(names.contains(&TypeName::of::<SlashLast>()), "{names:?}");
}

#[controller]
struct ParamA;

#[handlers]
impl ParamA {
    #[ulo_http::get("/k/{a}")]
    fn by_a(&self) -> &'static str {
        "a"
    }
}

#[controller]
struct ParamB;

#[handlers]
impl ParamB {
    #[ulo_http::get("/k/{b}")]
    fn by_b(&self) -> &'static str {
        "b"
    }
}

fn same_route_other_names(m: &mut ModuleDef<'_>) {
    m.controller::<ParamA>();
    m.controller::<ParamB>();
}

#[tokio::test]
async fn two_routes_differing_only_in_a_parameter_name_are_refused_naming_both_controllers() {
    let error = refused(same_route_other_names).await;

    assert_eq!(refusals(&error), 1, "{error}");
    let names = refusal_names(&error);
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.contains(&TypeName::of::<ParamA>()), "{names:?}");
    assert!(names.contains(&TypeName::of::<ParamB>()), "{names:?}");
}

#[controller]
struct Mismatched;

#[handlers]
impl Mismatched {
    #[ulo_http::get("/one/{id}")]
    fn pair(&self, Path((_first, _second)): Path<(u64, u64)>) -> &'static str {
        "never"
    }
}

fn path_type_does_not_fit_the_route(m: &mut ModuleDef<'_>) {
    m.controller::<Mismatched>();
}

#[tokio::test]
async fn a_path_extractor_that_does_not_fit_its_route_is_refused_naming_the_controller_and_the_type() {
    let error = refused(path_type_does_not_fit_the_route).await;

    assert_eq!(refusals(&error), 1, "{error}");
    let names = refusal_names(&error);
    assert!(names.contains(&TypeName::of::<Mismatched>()), "{names:?}");
    assert!(names.contains(&TypeName::of::<(u64, u64)>()), "{names:?}");
}

#[controller]
struct Unreachable;

#[handlers]
impl Unreachable {
    #[ulo_http::get("/files/a%5Cb")]
    fn encoded(&self) -> &'static str {
        "never"
    }

    #[ulo_http::get("/raw\\dir/{name}")]
    fn raw(&self) -> &'static str {
        "never"
    }

    #[ulo_http::get("/files/a%255Cb")]
    fn twice_encoded(&self) -> &'static str {
        "reached"
    }
}

fn routes_with_a_backslash(m: &mut ModuleDef<'_>) {
    m.controller::<Unreachable>();
}

#[tokio::test]
async fn a_route_whose_static_segment_holds_a_backslash_is_refused_naming_the_route_and_the_segment() {
    let error = refused(routes_with_a_backslash).await;

    assert_eq!(refusals(&error), 1, "one transport refused: {error}");
    assert_eq!(refusal_names(&error), [TypeName::of::<Unreachable>(); 2], "{error}");
    let reasons: Vec<_> = refusal_entries(&error).iter().map(|entry| entry.reason()).collect();
    assert_eq!(reasons, [Some(ulo::Unreached::BackslashSegment); 2], "{error}");
    let text = error.to_string();
    for (handler, route, segment) in [("encoded", "/files/a%5Cb", "a%5Cb"), ("raw", "/raw\\dir/{name}", "raw\\dir")] {
        let expected = format!(
            "`Unreachable::{handler}` in Root: the route `{route}` can never match: its static segment `{segment}` holds a `\\`, raw or as \
             `%5C`, and a request path holding one is refused with 400 before routing"
        );
        assert!(text.contains(&expected), "{expected}\n{error}");
    }
    assert!(!text.contains("twice_encoded"), "`%255C` decodes to the text `%5C`, which a request reaches: {error}");
}

#[controller]
struct Tenants;

#[handlers]
impl Tenants {
    #[ulo_http::get("/items")]
    fn items(&self) -> &'static str {
        "items"
    }
}

fn colon_parameter(m: &mut ModuleDef<'_>) {
    m.controller::<Tenants>().at("/t/:tenant");
}

fn star_catch_all(m: &mut ModuleDef<'_>) {
    m.controller::<Tenants>().at("/files/*path");
}

fn colon_inside_a_segment(m: &mut ModuleDef<'_>) {
    m.controller::<Tenants>().at("/v1:beta");
}

/// A literal route is refused by the attribute at compile time; a prefix read at runtime reaches
/// the same grammar at `listen()`, which names the handler.
#[tokio::test]
async fn a_segment_beginning_with_a_colon_is_refused_naming_the_handler_and_the_parameter_spelling() {
    let error = refused(colon_parameter).await;

    assert_eq!(refusals(&error), 1, "{error}");
    assert_eq!(refusal_names(&error), [TypeName::of::<Tenants>()], "{error}");
    let expected = "`Tenants::items` in Root: `/t/:tenant/items` is not a route pattern: `:tenant` is matched as literal text, not as a \
                    parameter; write `{tenant}`";
    assert!(error.to_string().contains(expected), "{expected}\n{error}");
}

#[tokio::test]
async fn a_segment_beginning_with_a_star_is_refused_naming_the_handler_and_the_catch_all_spelling() {
    let error = refused(star_catch_all).await;

    assert_eq!(refusals(&error), 1, "{error}");
    let expected = "`Tenants::items` in Root: `/files/*path/items` is not a route pattern: `*path` is matched as literal text, not as a \
                    catch-all; write `{*path}`";
    assert!(error.to_string().contains(expected), "{expected}\n{error}");
}

#[tokio::test]
async fn a_colon_inside_a_segment_is_literal_text() {
    let app = start(colon_inside_a_segment).await;

    let reply = app.send(Call::get("/v1:beta/items")).await;
    assert_eq!((reply.status, reply.text()), (StatusCode::OK, "items".to_owned()));
    app.stop().await;
}
