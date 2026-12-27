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
    ["http", "ws", "rpc"].into_iter().filter(|file| project.0.join(format!("src/users/{file}.rs")).is_file()).collect()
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
fn a_project_serving_grpc_alone_is_refused() {
    let why = Project::new(Transport::Grpc).refused(&feature("users"));
    assert!(why.contains("serves gRPC"), "{why}");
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
