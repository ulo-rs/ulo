use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;

use super::{Options, VERSION, run, singular};
use crate::commands::compose::Catalog;
use crate::commands::new::{Plan, Transport};

type Files = BTreeMap<String, String>;

/// A project on disk as `ulo new` writes it, removed when dropped.
struct Project(PathBuf);

impl Project {
    fn new(transport: Transport) -> Project {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("ulo-cli-feature-{}-{number}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project = Project(root);
        let catalog = Catalog::read().expect("the catalog");
        let id = clap::ValueEnum::to_possible_value(&transport).expect("a value").get_name().to_owned();
        for (path, text) in Plan::compose(&catalog, "demo", &[id]).expect("a plan").files {
            project.write(&path, &text);
        }
        project
    }

    /// A project holding everything `words` name.
    fn holding(words: &[&str]) -> Project {
        let project = Project::new(Transport::Http);
        fs::remove_dir_all(&project.0).expect("removed");
        let catalog = Catalog::read().expect("the catalog");
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        let ids = catalog.resolve(&words).expect("words");
        for (path, text) in Plan::compose(&catalog, "demo", &ids).expect("a plan").files {
            project.write(&path, &text);
        }
        project
    }

    fn write(&self, file: &str, text: &str) {
        let path = self.0.join(file);
        fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        fs::write(path, text).expect("a file");
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.0.join(file)).expect(file)
    }

    fn replace(&self, file: &str, old: &str, new: &str) {
        let text = self.read(file);
        assert_eq!(text.matches(old).count(), 1, "{file} holds no single `{old}`:\n{text}");
        self.write(file, &text.replace(old, new));
    }

    fn files(&self) -> Files {
        fn walk(dir: &Path, root: &Path, files: &mut Files) {
            for entry in fs::read_dir(dir).expect("a directory") {
                let path = entry.expect("an entry").path();
                let name = path.strip_prefix(root).expect("below").display().to_string().replace('\\', "/");
                if path.is_dir() {
                    files.insert(format!("{name}/"), String::new());
                    walk(&path, root, files);
                } else {
                    files.insert(name, fs::read_to_string(&path).expect("a file"));
                }
            }
        }
        let mut files = Files::new();
        walk(&self.0, &self.0, &mut files);
        files
    }

    fn generate(&self, options: &Options) -> Result<String> {
        run(&self.0, options, |_| Ok(None))
    }

    /// Why `options` is refused, having shown the project is as it was.
    #[track_caller]
    fn refused(&self, options: &Options) -> String {
        let before = self.files();
        let error = self.generate(options).expect_err("a refusal").to_string();
        assert_eq!(self.files(), before, "a refused run wrote something:\n{error}");
        error
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn feature(name: &str) -> Options {
    Options { name: name.to_owned(), ..Options::default() }
}

/// The handler files of the feature `users`.
fn handlers(project: &Project) -> Vec<&'static str> {
    ["http", "ws", "grpc", "rpc"].into_iter().filter(|file| project.0.join(format!("src/users/{file}.rs")).is_file()).collect()
}

#[test]
fn a_feature_takes_the_transports_the_project_serves() {
    for (transport, expected) in [
        (Transport::Http, vec!["http"]),
        (Transport::Ws, vec!["http", "ws"]),
        (Transport::RpcTcp, vec!["rpc"]),
        (Transport::RpcKafka, vec!["rpc"]),
    ] {
        let project = Project::new(transport);
        project.generate(&feature("users")).unwrap_or_else(|error| panic!("{transport:?}: {error}"));
        assert_eq!(handlers(&project), expected, "{transport:?}");
        let module = project.read("src/users.rs");
        for file in expected {
            assert!(module.contains(&format!("mod {file};")), "{module}");
            assert!(module.contains(&format!("{file}::Users")), "{module}");
        }
        assert!(project.read("src/main.rs").contains("mod infra;\nmod users;\n"));
        let app = project.read("src/app.rs");
        assert!(app.contains("GreetingsModule);\n        m.import(crate::users::UsersModule);\n    }"), "{app}");
    }
}

#[test]
fn a_named_transport_is_the_only_one_written() {
    let project = Project::new(Transport::Ws);
    project.generate(&Options { ws: true, ..feature("users") }).expect("written");
    assert_eq!(handlers(&project), ["ws"]);
    assert!(!project.read("src/users.rs").contains("http"));
}

#[test]
fn crud_adds_the_error_type_its_crate_and_five_operations() {
    let project = Project::new(Transport::Http);
    project.generate(&Options { crud: true, ..feature("users") }).expect("written");
    assert!(project.read("src/users/error.rs").contains("use ulo_http::Classify;"));
    assert!(project.read("Cargo.toml").contains("thiserror = \"2\"\n"));
    let http = project.read("src/users/http.rs");
    for verb in ["get", "post", "patch", "delete"] {
        assert!(http.contains(&format!("#[ulo_http::{verb}(")), "no {verb}:\n{http}");
    }

    let plain = Project::new(Transport::Http);
    plain.generate(&feature("users")).expect("written");
    assert!(!plain.0.join("src/users/error.rs").exists());
    assert!(!plain.read("Cargo.toml").contains("thiserror"));
}

#[test]
fn classify_comes_from_the_first_transport_the_feature_uses() {
    let project = Project::new(Transport::RpcTcp);
    project.generate(&Options { crud: true, ..feature("users") }).expect("written");
    assert!(project.read("src/users/error.rs").contains("use ulo_rpc::Classify;"));
}

#[test]
fn a_transport_no_server_answers_is_refused_with_the_command_that_adds_one() {
    let command = |project: &Project, options: Options| {
        let why = project.refused(&options);
        let line = why.lines().find_map(|line| line.trim().strip_prefix("ulo add ")).map(str::to_owned);
        line.unwrap_or_else(|| panic!("no command:\n{why}"))
    };
    let http = Project::new(Transport::Http);
    assert_eq!(command(&http, Options { rpc: true, ..feature("users") }), "tcp");
    assert_eq!(command(&http, Options { ws: true, ..feature("users") }), "ws");
    let nats = Project::new(Transport::RpcNats);
    assert_eq!(command(&nats, Options { http: true, ..feature("users") }), "http");
    // `ws` brings `http`.
    assert_eq!(command(&nats, Options { ws: true, ..feature("users") }), "ws");
}

#[test]
fn the_link_a_client_already_uses_is_the_one_named() {
    let project = Project::new(Transport::Http);
    project.replace("Cargo.toml", "[dependencies]\n", "[dependencies]\nulo-rpc-nats = \"=0\"\n");
    let why = project.refused(&Options { rpc: true, ..feature("users") });
    assert!(why.contains("ulo add nats"), "{why}");
}

/// `ulo add` has nothing to add to a manifest that lists the link, so the lines are what is left.
#[test]
fn a_link_the_manifest_holds_with_no_server_is_refused_with_the_lines() {
    let project = Project::new(Transport::Http);
    project.replace("Cargo.toml", "[dependencies]\n", "[dependencies]\nulo-rpc = \"=0\"\nulo-rpc-tcp = \"=0\"\n");
    let why = project.refused(&Options { rpc: true, ..feature("users") });
    for line in ["serves no RPC", "[rpc.tcp]", "ulo_rpc::Server::new(", "src/main.rs"] {
        assert!(why.contains(line), "no `{line}`:\n{why}");
    }
    assert!(!why.contains("ulo add"), "{why}");
}

#[test]
fn a_server_named_only_in_a_test_or_a_comment_serves_nothing() {
    let project = Project::new(Transport::Http);
    project.write(
        "src/other.rs",
        "// ulo_rpc::Server\n#[cfg(test)]\nmod tests {\n    use ulo_rpc::Server;\n}\n",
    );
    let why = project.refused(&Options { rpc: true, ..feature("users") });
    assert!(why.contains("serves no RPC"), "{why}");
}

#[test]
fn a_server_imported_and_built_elsewhere_counts() {
    let project = Project::new(Transport::Http);
    project.write(
        "src/serving.rs",
        "use ulo_rpc::{Payload, Server};\n\npub fn rpc() -> Server {\n    todo!()\n}\n",
    );
    project.generate(&Options { rpc: true, ..feature("users") }).expect("written");
}

#[test]
fn a_main_that_writes_out_the_phases_and_an_attribute_root_are_edited() {
    let project = Project::new(Transport::Http);
    project.write(
        "src/main.rs",
        "use app::AppModule;\nuse ulo_http_hyper::Server;\n\nmod app;\nmod greetings;\nmod infra;\n\n\
         async fn serve() {\n    let server = Server::new(\"127.0.0.1:3000\");\n    \
         ulo::App::builder(AppModule)\n        .wire()\n        .bind(server)\n        .listen();\n}\n\nfn main() {}\n",
    );
    project.write("src/app.rs", "use ulo::module;\n\n#[module(imports = [crate::infra::Infra])]\npub struct AppModule;\n");
    project.generate(&feature("users")).expect("written");
    assert!(project.read("src/app.rs").contains("imports = [crate::infra::Infra, crate::users::UsersModule]"));
    assert!(project.read("src/main.rs").contains("mod infra;\nmod users;\n"));
}

#[test]
fn a_project_the_editor_cannot_place_a_line_in_is_refused_whole() {
    let project = Project::new(Transport::Http);
    project.replace("src/main.rs", "AppModule::new(config),", "modules(config),");
    let why = project.refused(&feature("users"));
    assert!(why.contains("its type is not written there"), "{why}");
    assert!(why.contains("m.import(crate::users::UsersModule);") && why.contains("--no-edit"), "{why}");
    assert!(!why.contains("pub struct UsersModule"), "the new files are not printed:\n{why}");
    assert!(!why.contains("ulo-http = "), "a line the project holds is not asked for:\n{why}");
}

#[test]
fn a_second_run_is_refused() {
    let project = Project::new(Transport::Http);
    project.generate(&feature("users")).expect("written");
    let why = project.refused(&feature("users"));
    assert!(why.contains("src/users.rs already exists"), "{why}");
    fs::remove_file(project.0.join("src/users.rs")).expect("removed");
    let why = project.refused(&feature("users"));
    assert!(why.contains("src/users already exists"), "{why}");
}

#[test]
fn a_feature_named_for_a_dependency_is_refused() {
    let why = Project::new(Transport::Http).refused(&Options { entity: Some("Thing".into()), ..feature("ulo_http") });
    assert!(why.contains("would hide the crate"), "{why}");
}

#[test]
fn a_project_on_another_version_is_left_alone() {
    let project = Project::new(Transport::Http);
    let pinned = format!("ulo = \"={VERSION}\"\n");
    project.replace("Cargo.toml", &pinned, "ulo = \"=0.0.1\"\n");
    for no_edit in [false, true] {
        let why = project.refused(&Options { no_edit, ..feature("users") });
        assert!(why.contains("uses ulo 0.0.1") && why.contains("--version 0.0.1"), "{why}");
    }
}

#[test]
fn a_framework_taken_from_the_workspace_needs_no_edit() {
    let project = Project::new(Transport::Http);
    let pinned = format!("ulo = \"={VERSION}\"\n");
    project.replace("Cargo.toml", &pinned, "ulo = { workspace = true }\n");
    let why = project.refused(&feature("users"));
    assert!(why.contains("--no-edit"), "{why}");
    project.generate(&Options { no_edit: true, ..feature("users") }).expect("written");
}

#[test]
fn no_edit_writes_the_new_files_and_prints_the_rest() {
    let project = Project::new(Transport::Http);
    let before = project.files();
    let printed = project.generate(&Options { no_edit: true, crud: true, ..feature("users") }).expect("written");
    for line in ["thiserror = \"2\"", "mod users;", "m.import(crate::users::UsersModule);"] {
        assert!(printed.contains(line), "no `{line}`:\n{printed}");
    }
    let after = project.files();
    for (name, text) in &before {
        assert_eq!(&after[name], text, "{name} was edited");
    }
    assert!(after.contains_key("src/users/service.rs"));
}

#[test]
fn a_dry_run_prints_the_plan_and_writes_nothing() {
    let project = Project::new(Transport::Http);
    let before = project.files();
    let printed = project.generate(&Options { dry_run: true, ..feature("users") }).expect("a plan");
    for line in ["Entity: User", "src/users/http.rs", "+ mod users;", "+ m.import(crate::users::UsersModule);"] {
        assert!(printed.contains(line), "no `{line}`:\n{printed}");
    }
    assert_eq!(project.files(), before);
}

#[test]
fn one_of_a_plural_is_named_only_where_dropping_the_s_is_safe() {
    for (name, one) in [("users", Some("user")), ("order_lines", Some("order_line")), ("houses", None)] {
        assert_eq!(singular(name), one, "{name}");
    }
    for name in ["class", "status", "analysis", "news", "queries", "bases", "billing", "s", "a_s"] {
        assert_eq!(singular(name), None, "{name}");
    }
}

#[test]
fn the_entity_is_asked_for_or_required() {
    let project = Project::new(Transport::Http);
    let why = project.refused(&feature("billing"));
    assert!(why.contains("--entity"), "{why}");

    run(&project.0, &feature("billing"), |question| {
        assert!(question.contains("`billing`"), "{question}");
        Ok(Some("invoice".to_owned()))
    })
    .expect("written");
    assert!(project.read("src/billing/dto.rs").contains("pub struct Invoice {"));
}

#[test]
fn an_entity_the_generated_code_already_names_is_refused() {
    let project = Project::new(Transport::Http);
    // `paths` derives `Path`, which `http.rs` imports.
    let why = project.refused(&feature("paths"));
    assert!(why.contains("`Path`"), "{why}");
    project.generate(&Options { entity: Some("Trail".into()), ..feature("paths") }).expect("written");
}

#[test]
fn a_server_in_a_test_file_or_another_program_serves_nothing() {
    let project = Project::new(Transport::Http);
    project.replace("src/main.rs", "mod infra;\n", "mod infra;\n#[cfg(test)]\nmod testing;\n");
    project.write("src/testing.rs", "use ulo_rpc::Server;\n");
    project.write("src/testing/more.rs", "use ulo_rpc::Server;\n");
    project.write("src/bin/worker.rs", "use ulo_rpc::Server;\nfn main() {}\n");
    project.generate(&feature("users")).expect("written");
    assert_eq!(handlers(&project), ["http"]);
}

#[test]
fn a_named_transport_the_project_does_not_name_a_server_for_needs_no_edit() {
    let project = Project::new(Transport::Http);
    project.generate(&Options { rpc: true, no_edit: true, ..feature("users") }).expect("written");
    assert_eq!(handlers(&project), ["rpc"]);
}

#[test]
fn a_name_the_feature_s_own_files_hold_is_refused() {
    let project = Project::new(Transport::Http);
    for part in super::PARTS {
        let why = project.refused(&Options { entity: Some("Thing".into()), ..feature(part) });
        assert!(why.contains("inside a feature"), "{why}");
    }
    for entity in ["UsersService", "UsersError", "UsersHttp", "MutexGuard", "PoisonError"] {
        let why = project.refused(&Options { entity: Some(entity.into()), crud: true, ..feature("users") });
        assert!(why.contains("already use"), "{why}");
    }
}

/// `project` with its modules in a library, as `main` then reaches them.
fn split(project: &Project) {
    project.write("src/lib.rs", "pub mod app;\npub mod greetings;\npub mod infra;\n");
    project.replace("src/main.rs", "mod app;\nmod greetings;\nmod infra;\n", "");
    project.replace("src/main.rs", "use app::AppModule;", "use demo::app::AppModule;");
}

#[test]
fn a_library_takes_the_mod_line_and_its_root_module_the_import() {
    let project = Project::new(Transport::Http);
    split(&project);
    let main = project.read("src/main.rs");
    project.generate(&feature("users")).expect("written");
    assert!(project.read("src/lib.rs").contains("mod users;"));
    assert!(project.read("src/app.rs").contains("m.import(crate::users::UsersModule);"));
    assert_eq!(project.read("src/main.rs"), main);
}

#[test]
fn a_library_with_no_root_module_in_sight_is_named_in_the_refusal() {
    let project = Project::new(Transport::Http);
    split(&project);
    fs::remove_file(project.0.join("src/main.rs")).expect("removed");
    project.write("src/serving.rs", "use ulo_http_hyper::Server;\n");
    let why = project.refused(&feature("users"));
    assert!(why.contains("src/lib.rs\n    mod users;"), "{why}");
    assert!(!why.contains("src/main.rs"), "{why}");
}

#[test]
fn the_lines_that_serve_a_transport_are_listed_once_under_each_file_and_only_where_missing() {
    let project = Project::new(Transport::Http);
    let held = "[dependencies]\nulo-rpc = \"=0\"\nulo-rpc-tcp = \"=0\"\nulo-ws = \"=0\"\n";
    project.replace("Cargo.toml", "[dependencies]\n", held);
    let why = project.refused(&Options { rpc: true, ws: true, ..feature("users") });
    for file in ["config/app.toml", "src/infra.rs"] {
        assert_eq!(why.matches(&format!("  {file}\n")).count(), 1, "{file}:\n{why}");
    }
    assert!(!why.contains("ulo-rpc = "), "the project holds it:\n{why}");
}

#[test]
fn a_main_that_only_calls_the_library_leaves_the_edits_to_the_library() {
    let project = Project::new(Transport::Http);
    let served = project.read("src/main.rs").replace("mod app;\nmod greetings;\nmod infra;\n", "");
    project.write("src/lib.rs", &format!("pub mod app;\npub mod greetings;\npub mod infra;\n{served}"));
    let main = "fn main() {\n    let _ = demo::main();\n}\n";
    project.write("src/main.rs", main);
    project.generate(&feature("users")).expect("written");
    assert!(project.read("src/lib.rs").contains("mod users;"));
    assert!(project.read("src/app.rs").contains("m.import(crate::users::UsersModule);"));
    assert_eq!(project.read("src/main.rs"), main);
}

#[test]
fn a_grpc_feature_takes_a_proto_the_build_script_already_compiles() {
    let project = Project::new(Transport::Grpc);
    let script = project.read("build.rs");
    let printed = project.generate(&feature("users")).expect("written");
    assert!(printed.contains("proto/users.proto") && printed.contains("src/users/grpc.rs"), "{printed}");
    assert_eq!(handlers(&project), ["grpc"]);
    assert_eq!(project.read("build.rs"), script);
    let proto = project.read("proto/users.proto");
    for part in ["package users.v1;", "service Users {", "rpc List(ListRequest) returns (ListReply);", "message User {"] {
        assert!(proto.contains(part), "no `{part}`:\n{proto}");
    }
    let handler = project.read("src/users/grpc.rs");
    for part in ["include_proto!(\"users.v1\")", "pb::users::List", "pub struct UsersGrpc"] {
        assert!(handler.contains(part), "no `{part}`:\n{handler}");
    }
    assert!(project.read("src/users.rs").contains("grpc::UsersGrpc"));
    assert_eq!(project.read("Cargo.toml").matches("ulo-build").count(), 1);
}

#[test]
fn a_second_grpc_feature_has_a_package_of_its_own() {
    let project = Project::new(Transport::Grpc);
    project.generate(&feature("users")).expect("written");
    let users = project.read("proto/users.proto");
    project.generate(&Options { crud: true, ..feature("order_lines") }).expect("written");
    assert_eq!(project.read("proto/users.proto"), users);
    let proto = project.read("proto/order_lines.proto");
    assert!(proto.contains("package order_lines.v1;") && proto.contains("service OrderLines {"), "{proto}");
    let handler = project.read("src/order_lines/grpc.rs");
    for method in ["List", "Find", "Create", "Update", "Delete"] {
        assert!(proto.contains(&format!("rpc {method}(")), "no {method}:\n{proto}");
        assert!(handler.contains(&format!("pb::order_lines::{method})")), "no {method}:\n{handler}");
    }
    assert!(project.read("src/order_lines/error.rs").contains("use ulo_grpc::Classify;"));
    let app = project.read("src/app.rs");
    assert!(app.contains("UsersModule") && app.contains("OrderLinesModule"), "{app}");
}

#[test]
fn grpc_sits_beside_the_other_transports() {
    let project = Project::holding(&["http", "ws", "grpc", "tcp"]);
    project.generate(&Options { crud: true, ..feature("users") }).expect("written");
    assert_eq!(handlers(&project), ["http", "ws", "grpc", "rpc"]);
    let module = project.read("src/users.rs");
    let at = |part: &str| module.find(part).unwrap_or_else(|| panic!("no `{part}`:\n{module}"));
    assert!(at("http::UsersHttp") < at("ws::UsersWs") && at("grpc::UsersGrpc") < at("rpc::UsersRpc"), "{module}");

    let named = Project::holding(&["http", "grpc"]);
    named.generate(&Options { grpc: true, ..feature("users") }).expect("written");
    assert_eq!(handlers(&named), ["grpc"]);
}

#[test]
fn a_message_and_a_marker_module_are_cased_as_the_generated_code_cases_them() {
    let project = Project::new(Transport::Grpc);
    project.generate(&Options { entity: Some("HTTPLog".into()), ..feature("HTTPLogs") }).expect("written");
    let handler = project.read("src/http_logs/grpc.rs");
    assert!(handler.contains("pb::HttpLog") && handler.contains("pb::http_logs::List"), "{handler}");
    assert!(project.read("proto/http_logs.proto").contains("message HttpLog {"));
}

#[test]
fn grpc_no_server_answers_is_refused_with_the_command_that_adds_it() {
    let why = Project::new(Transport::Http).refused(&Options { grpc: true, ..feature("users") });
    assert!(why.contains("serves no gRPC") && why.contains("ulo add grpc"), "{why}");

    let project = Project::new(Transport::Http);
    project.replace("Cargo.toml", "[dependencies]\n", "[dependencies]\nulo-grpc = \"=0\"\n");
    let why = project.refused(&Options { grpc: true, ..feature("users") });
    for line in ["ulo-build", "[grpc]", "ulo_grpc::Server::new(", "src/main.rs"] {
        assert!(why.contains(line), "no `{line}`:\n{why}");
    }
}

#[test]
fn no_edit_writes_grpc_for_a_project_that_names_no_server() {
    let project = Project::new(Transport::Http);
    let manifest = project.read("Cargo.toml");
    let printed = project.generate(&Options { grpc: true, no_edit: true, ..feature("users") }).expect("written");
    assert_eq!(project.read("Cargo.toml"), manifest);
    assert!(project.read("build.rs").contains("fn protos("));
    assert!(project.0.join("proto/users.proto").is_file());
    assert!(printed.contains("ulo-build = "), "{printed}");
}

#[test]
fn a_project_with_no_build_script_is_given_one() {
    let project = Project::new(Transport::Grpc);
    fs::remove_file(project.0.join("build.rs")).expect("removed");
    let printed = project.generate(&feature("users")).expect("written");
    assert!(printed.contains("build.rs"), "{printed}");
    assert_eq!(project.read("build.rs"), include_str!("../../templates/new/grpc/build.rs"));
}

/// A build script that would leave the new file out, and what is said of it.
#[test]
fn a_build_script_that_would_not_compile_the_proto_refuses_the_whole_feature() {
    type Change = fn(&Project);
    let cases: [(&str, Change); 8] = [
        ("build.rs: is not known to compile", |p| {
            p.replace("build.rs", "fn main()", "const LATER: &str = \"proto/users.proto\";\n\nfn main()");
            p.replace("build.rs", "&protos(Path::new(\"proto\"))?", "&[\"proto/greetings.proto\"]");
        }),
        // `include_proto!` reads `OUT_DIR`.
        ("build.rs: writes the generated code to an `out_dir`", |p| {
            p.replace("build.rs", ".build_client(false)", ".out_dir(\"src/generated\")");
        }),
        ("build.rs: writes the generated code to an `out_dir`", |p| {
            p.write("build.rs", "fn main() {\n    ulo_build::configure().out_dir(\"src\").compile(&[\"proto/users.proto\"], &[\"proto\"]).unwrap();\n}\n");
        }),
        ("build.rs: is not known to compile proto/users.proto", |p| {
            p.write("build.rs", "fn main() {\n    ulo_build::configure().compile(&[\"proto/greetings.proto\"], &[\"proto\"]).unwrap();\n}\n");
        }),
        // A `protos` that leaves files out.
        ("build.rs: is not known to compile", |p| p.replace("build.rs", "found.sort();", "found.truncate(1);")),
        // The function is whole and nothing compiles what it finds.
        ("build.rs: is not known to compile", |p| {
            p.replace("build.rs", ".compile(&protos(Path::new(\"proto\"))?, &[\"proto\"])", ".compile(&[\"proto/greetings.proto\"], &[\"proto\"])");
        }),
        ("build.rs: does not call `ulo_build`", |p| {
            p.write("build.rs", "fn main() {\n    tonic_prost_build::compile_protos(\"proto/users.proto\").unwrap();\n}\n");
        }),
        ("Cargo.toml: `package.build` keeps cargo", |p| p.replace("Cargo.toml", "[package]\n", "[package]\nbuild = false\n")),
    ];
    for (said, change) in cases {
        let project = Project::new(Transport::Grpc);
        change(&project);
        for dry_run in [false, true] {
            let why = project.refused(&Options { dry_run, ..feature("users") });
            assert!(why.contains(said), "no `{said}`:\n{why}");
            assert!(why.contains("proto/users.proto") && why.contains("mod users;"), "{why}");
        }
    }
}

#[test]
fn a_listed_build_script_given_the_line_it_was_told_to_is_accepted() {
    let project = Project::new(Transport::Grpc);
    let listed = "fn main() {\n    ulo_build::configure().compile(&[\"proto/greetings.proto\"], &[\"proto\"]).unwrap();\n}\n";
    project.write("build.rs", listed);
    let why = project.refused(&feature("users"));
    let line = why.lines().map(str::trim).find(|line| line.starts_with("ulo_build::")).expect("a line").to_owned();
    project.replace("build.rs", ".unwrap();\n", &format!(".unwrap();\n    {line}\n"));
    project.replace("build.rs", "?;", ".unwrap();");
    let script = project.read("build.rs");
    project.generate(&feature("users")).expect("written");
    assert_eq!(project.read("build.rs"), script);
}

#[test]
fn a_list_compile_is_given_by_name_is_accepted() {
    for list in [
        "const FILES: &[&str] = &[\"proto/users.proto\"];\nfn main() {\n    ulo_build::configure().compile(FILES, &[\"proto\"]).unwrap();\n}\n",
        "fn main() {\n    let files: [&str; 1] = [\"./proto/users.proto\"];\n    ulo_build::configure().compile(&files, &[\"proto\"]).unwrap();\n}\n",
    ] {
        let project = Project::new(Transport::Grpc);
        project.write("build.rs", list);
        project.generate(&feature("users")).expect("written");
    }
}

#[test]
fn a_feature_named_as_a_message_of_its_proto_is_refused() {
    let project = Project::new(Transport::Grpc);
    let named = |crud| Options { entity: Some("Thing".into()), crud, ..feature("update_request") };
    assert!(project.refused(&named(true)).contains("`UpdateRequest` is a message"));
    project.generate(&named(false)).expect("written");
}

#[test]
fn a_hand_edit_that_still_compiles_every_proto_is_accepted() {
    let project = Project::new(Transport::Grpc);
    project.replace("build.rs", "        .build_client(false)\n", "");
    project.replace("build.rs", "fn protos(", "/// Mine.\nfn protos(");
    project.replace("build.rs", "found.sort();", "// In order.\n    found.sort();");
    project.generate(&feature("users")).expect("written");
}

#[test]
fn no_edit_beside_a_listed_build_script_says_what_to_write_there() {
    let project = Project::new(Transport::Grpc);
    project.write("build.rs", "fn main() {\n    ulo_build::configure();\n}\n");
    let printed = project.generate(&Options { no_edit: true, ..feature("users") }).expect("written");
    assert!(printed.contains("\"proto/users.proto\"") && printed.contains("build.rs is not known"), "{printed}");
    assert_eq!(project.read("build.rs"), "fn main() {\n    ulo_build::configure();\n}\n");
}

#[test]
fn a_refusal_for_the_build_script_names_the_transports_it_does_not_stop() {
    let project = Project::holding(&["http", "grpc"]);
    project.write("build.rs", "fn main() {}\n");
    let why = project.refused(&feature("users"));
    assert!(why.contains("`--http` writes the feature without gRPC."), "{why}");
    project.generate(&Options { http: true, ..feature("users") }).expect("written");
}

#[test]
fn a_name_a_proto_already_holds_is_refused() {
    for (name, text, said) in [
        ("users", "syntax = \"proto3\";\npackage users.v1;\n", "package users.v1;"),
        ("users", "package users;\n", "package users;"),
        // A service of the feature's name in its own package is refused for the package.
        ("users", "package users.v1;\nservice Users {}\n", "package users.v1;"),
    ] {
        let project = Project::new(Transport::Grpc);
        project.write("proto/accounts/a.proto", text);
        let why = project.refused(&feature(name));
        assert!(why.contains(said) && why.contains("proto/accounts/a.proto"), "{why}");
    }

    let project = Project::new(Transport::Grpc);
    project.write("proto/users.proto", "");
    assert!(project.refused(&feature("users")).contains("proto/users.proto already exists"));

    let project = Project::new(Transport::Grpc);
    project.write(
        "proto/a.proto",
        "// package users.v1;\n/* service Users {} */\noption go_package = \"package users.v1;\";\npackage a.v1;\n",
    );
    project.write("target/x.proto", "package users.v1;\n");
    project.generate(&feature("users")).expect("written");
}

#[test]
fn a_service_of_the_feature_s_name_in_another_package_is_accepted() {
    let project = Project::new(Transport::Grpc);
    let theirs = "syntax = \"proto3\";\npackage accounts.v1;\nservice Users {}\n";
    project.write("proto/accounts.proto", theirs);
    project.generate(&feature("users")).expect("written");
    assert!(project.read("proto/users.proto").contains("package users.v1;"));
    assert_eq!(project.read("proto/accounts.proto"), theirs);
}

#[test]
fn an_entity_the_proto_already_names_is_refused() {
    let project = Project::new(Transport::Grpc);
    for entity in ["Users", "ListReply", "ListRequest", "Message", "From", "UsersGrpc"] {
        let why = project.refused(&Options { entity: Some(entity.into()), ..feature("users") });
        assert!(why.contains("already use"), "{entity}: {why}");
    }
    let why = project.refused(&Options { entity: Some("FindRequest".into()), crud: true, ..feature("users") });
    assert!(why.contains("already use"), "{why}");
}

#[test]
fn a_name_the_generated_code_would_spell_otherwise_is_refused_for_grpc_alone() {
    for name in ["mod_", "users_", "_users", "order__lines"] {
        let why = Project::new(Transport::Grpc).refused(&Options { entity: Some("Thing".into()), ..feature(name) });
        assert!(why.contains("protobuf package"), "{name}: {why}");
    }
    let http = Project::new(Transport::Http);
    http.generate(&Options { entity: Some("Thing".into()), ..feature("users_") }).expect("written");
    for name in ["oauth2_tokens", "s3_buckets", "user_2fa"] {
        let project = Project::new(Transport::Grpc);
        project.generate(&Options { entity: Some("Thing".into()), ..feature(name) }).expect("written");
    }
}
