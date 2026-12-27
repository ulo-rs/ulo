use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{Outcome, answered, offered, plan, present, run};
use crate::commands::compose::{self, Catalog, Layout};
use crate::commands::new::Plan;
use crate::editor::Staged;

type Files = BTreeMap<String, String>;

fn catalog() -> Catalog {
    Catalog::read().expect("the catalog")
}

fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

/// The files of `ulo new demo <ids>`, `ids` being capability ids.
fn new(catalog: &Catalog, ids: &[&str]) -> Files {
    let mut ids = words(ids);
    if !ids.iter().any(|id| catalog.named(id).is_some_and(|capability| capability.sample.is_some())) {
        ids.push(compose::DEFAULT.to_owned());
    }
    let ids = catalog.resolve(&ids).expect("ids");
    Plan::compose(catalog, "demo", &ids).expect("a plan").files.into_iter().collect()
}

/// `project` after `ulo add <ids>`, in memory.
fn add(catalog: &Catalog, project: &Files, ids: &[&str]) -> Files {
    let mut staged = Staged::over(project.clone());
    let ids = catalog.resolve(&words(ids)).expect("ids");
    plan(catalog, &mut staged, &Layout::generated(), &ids).unwrap_or_else(|error| panic!("{ids:?}: {error}"));
    let mut files = project.clone();
    files.extend(staged.into_files());
    files
}

#[track_caller]
fn same(left: &Files, right: &Files, what: &str) {
    let names = |files: &Files| files.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(left), names(right), "{what}");
    for (name, text) in left {
        assert_eq!(text, &right[name], "{what}: {name}");
    }
}

/// Every composable pair: `new a` then `add b` is `new a b`, and adding either again changes
/// nothing. A first capability that answers nothing brought `http` and its sample, which stay, so
/// it is compared with `new a http b`.
#[test]
fn adding_to_a_new_project_is_composing_it_with_both() {
    let catalog = catalog();
    let ids: Vec<&str> = catalog.capabilities.iter().map(|capability| capability.id.as_str()).collect();
    let mut pairs = 0;
    for &a in &ids {
        let one = new(&catalog, &[a]);
        let answers = catalog.named(a).is_some_and(|capability| capability.sample.is_some());
        for &b in &ids {
            let mut both = vec![a, b];
            if !answers {
                both.push(compose::DEFAULT);
            }
            if compose::exclusions(&catalog.closure(&words(&both)).expect("a closure")).is_err() {
                continue;
            }
            pairs += 1;
            let what = format!("{a}+{b}");
            let added = add(&catalog, &one, &[b]);
            same(&added, &new(&catalog, &both), &what);
            same(&add(&catalog, &added, &[b]), &added, &format!("{what}, `{b}` again"));
            same(&add(&catalog, &added, &[a]), &added, &format!("{what}, `{a}` again"));
        }
    }
    assert!(pairs > 500, "{pairs} pairs");
}

#[test]
fn several_added_at_once_are_composed_with_the_project() {
    let catalog = catalog();
    let what = ["ws", "grpc", "graphql", "rpc-tcp", "rpc-tcp-client", "sqlx-sqlite", "mongodb", "redis-store"];
    let added = add(&catalog, &new(&catalog, &["http"]), &what);
    let all: Vec<&str> = ["http"].into_iter().chain(what).collect();
    same(&added, &new(&catalog, &all), "all at once");
}

/// A project on disk, removed when dropped.
struct Project(PathBuf);

impl Project {
    fn new(what: &[&str]) -> Project {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("ulo-cli-add-{}-{number}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let project = Project(root);
        for (path, text) in new(&catalog(), what) {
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

    fn add(&self, what: &[&str]) -> String {
        run(&self.0, &catalog(), &words(what), false, None).unwrap_or_else(|error| panic!("{what:?}: {error}"))
    }

    /// Why `what` is refused, having shown the project is as it was.
    #[track_caller]
    fn refused(&self, what: &[&str]) -> String {
        let before = self.files();
        let error = run(&self.0, &catalog(), &words(what), false, None).expect_err("a refusal").to_string();
        assert_eq!(self.files(), before, "a refused run wrote something:\n{error}");
        error
    }

    /// Removes the starter feature, as a project that has grown past it would.
    fn delete_sample(&self) {
        fs::remove_dir_all(self.0.join("src/greetings")).expect("removed");
        fs::remove_file(self.0.join("src/greetings.rs")).expect("removed");
        self.replace("src/main.rs", "mod greetings;\n", "");
        self.replace("src/app.rs", "        m.import(crate::greetings::GreetingsModule);\n", "");
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_deleted_sample_is_not_written_back_and_the_command_that_writes_a_handler_is_named() {
    let project = Project::new(&["http"]);
    project.delete_sample();
    let said = project.add(&["nats", "ws", "grpc", "graphql"]);
    for part in [
        "No handler was written for `rpc-nats`: there is no src/greetings/service.rs.",
        "ulo generate feature <name> --rpc",
        "ulo generate feature <name> --ws",
        "ulo generate feature <name> --grpc",
        "add a feature's query object to `Query`",
    ] {
        assert!(said.contains(part), "no `{part}`:\n{said}");
    }
    assert!(!project.0.join("src/greetings").exists() && !project.0.join("src/greetings.rs").exists());
    assert!(project.read("src/main.rs").contains("ulo_rpc_nats::Nats::url("));
    let api = project.read("src/graphql.rs");
    assert!(api.contains("pub struct StatusQuery;") && !api.contains("greetings"), "{api}");
}

/// Each way the starter stops being one, and the file the message names.
#[test]
fn a_changed_starter_takes_the_server_and_no_handler() {
    type Change = fn(&Project);
    let cases: [(&str, Change); 10] = [
        ("src/greetings/service.rs is not the starter's", |p| p.replace("src/greetings/service.rs", "pub fn greet", "pub async fn greet")),
        ("no longer declares `mod service`", |p| p.replace("src/greetings.rs", "pub use service::GreetingsService;\n", "")),
        ("and re-exports `GreetingsService`", |p| p.replace("src/greetings.rs", "pub use service", "use service")),
        ("no longer exports `GreetingsService`", |p| p.replace("src/greetings.rs", "    exports = [GreetingsService],\n", "")),
        ("does not import `GreetingsModule`", |p| p.replace("src/app.rs", "m.import(crate::greetings", "// m.import(crate::greetings")),
        ("declares no `mod greetings`", |p| p.replace("src/main.rs", "mod greetings;\n", "")),
        ("does not import `GreetingsModule`", |p| {
            p.replace("src/app.rs", "        m.import(crate::greetings::GreetingsModule);\n", "");
        }),
        ("src/greetings.rs: no module `GreetingsModule` found", |p| {
            let text = p.read("src/greetings.rs");
            p.write("src/greetings.rs", &text.replace("#[module(", "#[other(").replace("use ulo::module;\n", ""));
        }),
        ("src/greetings/rpc.rs already exists", |p| p.write("src/greetings/rpc.rs", "// mine\n")),
        ("`mod rpc` is under `#[cfg]`", |p| p.replace("src/greetings.rs", "mod service;", "#[cfg(unix)]\nmod rpc;\nmod service;")),
    ];
    for (why, change) in cases {
        let project = Project::new(&["http"]);
        change(&project);
        let greetings = project.read("src/greetings.rs");
        let said = project.add(&["tcp"]);
        assert!(said.contains("No handler was written for `rpc-tcp`") && said.contains(why), "{why}:\n{said}");
        assert_eq!(project.read("src/greetings.rs"), greetings, "{why}");
        assert!(project.read("src/main.rs").contains("Tcp::new("), "{why}");
    }
}

#[test]
fn line_endings_do_not_change_the_starter() {
    let project = Project::new(&["http"]);
    let service = project.read("src/greetings/service.rs").replace('\n', "\r\n");
    project.write("src/greetings/service.rs", &service);
    project.add(&["tcp"]);
    assert!(project.0.join("src/greetings/rpc.rs").is_file());
}

#[test]
fn a_second_run_changes_nothing() {
    let project = Project::new(&["http"]);
    let said = project.add(&["nats", "postgres"]);
    for part in ["+ ulo-rpc-nats = ", "+ [rpc.nats] url = ", "+ mod rpc;", "src/greetings/rpc.rs", "Start these first:", "nats:2", "pool: Dep<"] {
        assert!(said.contains(part), "no `{part}`:\n{said}");
    }
    let files = project.files();
    let again = project.add(&["nats", "postgres"]);
    assert_eq!(again, "`rpc-nats` is already added.\n`sqlx-postgres` is already added.\nNothing to change.");
    assert_eq!(project.files(), files);
}

/// The manifest decides: a server `main` spells otherwise is not written a second time.
#[test]
fn a_server_spelled_otherwise_is_not_added_again() {
    let project = Project::new(&["http"]);
    project.replace("src/main.rs", "ulo_http_hyper::Server::new(settings.http.address)", "server(settings.http.address)");
    let main = project.read("src/main.rs");
    let server = "\nfn server(address: String) -> ulo_http_hyper::Server {\n    ulo_http_hyper::Server::new(address)\n}\n";
    project.write("src/main.rs", &(main + server));
    assert!(project.add(&["http"]).contains("`http` is already added."));
}

/// A link's server and its client take the same crates.
#[test]
fn a_client_and_a_server_of_one_link_are_told_apart() {
    for (first, second, line) in [
        ("tcp-client", "tcp", "ulo_rpc::Server::new("),
        ("tcp", "tcp-client", "RpcClientModule::for_root("),
    ] {
        let project = Project::new(&["http"]);
        project.add(&[first]);
        let said = project.add(&[second]);
        assert!(!said.contains("already added") && said.contains(line), "{first} then {second}:\n{said}");
        assert!(project.add(&[second]).contains("already added"), "{first} then {second}");
    }
    // The client of one link beside the server of another is not the first link's client.
    let project = Project::new(&["http"]);
    project.add(&["nats", "tcp-client"]);
    let refused = project.refused(&["nats-client"]);
    assert!(refused.contains("both RPC clients"), "{refused}");
}

#[test]
fn a_second_store_or_link_is_refused_against_what_the_project_holds() {
    let project = Project::new(&["postgres", "nats"]);
    for (what, both) in [("diesel-sqlite", "both SQL stores"), ("mysql", "both SQL stores"), ("tcp", "both RPC servers")] {
        let refused = project.refused(&[what]);
        assert!(refused.contains(both) && refused.contains("Nothing was written"), "{refused}");
    }
}

#[test]
fn a_host_or_another_graphql_engine_serves_already() {
    let project = Project::new(&["nats"]);
    project.replace("Cargo.toml", "[dependencies]\n", "[dependencies]\nulo-http = \"=0\"\nulo-http-axum = \"=0\"\n");
    assert!(project.add(&["http"]).contains("`http` is already added."));
    project.replace("Cargo.toml", "[dependencies]\n", "[dependencies]\nulo-graphql-http = \"=0\"\n");
    project.write("src/schema.rs", "use ulo_graphql_http::GraphqlModule;\n");
    assert!(project.add(&["graphql"]).contains("`graphql` is already added."));
}

#[test]
fn a_plumbing_line_with_nowhere_to_go_writes_nothing_and_lists_every_line() {
    type Change = fn(&Project);
    let cases: [(&str, &str, Change); 7] = [
        ("nats", "src/main.rs: no `ulo_runtime_tokio::run(..)` or `.listen()` found", |p| {
            p.replace("src/main.rs", "ulo_runtime_tokio::run(", "serve(");
        }),
        ("nats", "binds no `settings`", |p| {
            p.replace("src/main.rs", "let settings = ", "let read = ");
        }),
        ("nats", "binds no `settings`", |p| {
            p.replace("src/main.rs", "let settings = ", "let read = ");
            p.write("src/main.rs", &(p.read("src/main.rs") + "\nfn address(settings: &AppConfig) {}\n"));
        }),
        ("nats", "src/greetings/http.rs: writes `AppConfig` out field by field", |p| {
            let text = p.read("src/greetings/http.rs");
            p.write("src/greetings/http.rs", &(text + "\nfn made(http: HttpConfig) -> AppConfig {\n    AppConfig { http }\n}\n"));
        }),
        ("grpc", "`package.build` keeps cargo from running", |p| {
            p.replace("Cargo.toml", "edition = \"2024\"", "edition = \"2024\"\nbuild = false");
        }),
        ("sqlite", "`Infra` has no `config` field", |p| {
            p.replace("src/infra.rs", "pub struct Infra {\n    config: Config,\n}", "pub struct Infra;");
        }),
        ("grpc", "build.rs: already exists", |p| p.write("build.rs", "fn main() {}\n")),
    ];
    for (what, why, change) in cases {
        let project = Project::new(&["http"]);
        change(&project);
        let refused = project.refused(&[what]);
        for part in [why, "Nothing was written. Add these by hand:", "  Cargo.toml\n", "ulo-"] {
            assert!(refused.contains(part), "{why}: no `{part}`:\n{refused}");
        }
    }
}

/// `http` and `grpc` share the health module, which wires once.
#[test]
fn a_health_module_with_settings_is_not_imported_again() {
    for (from, to) in [
        ("ulo_health::HealthModule::new()", "ulo_health::HealthModule::new().lag(LAG)"),
        ("ulo_health::HealthModule::new()", "HealthModule::new()"),
    ] {
        let project = Project::new(&["http"]);
        project.replace("src/app.rs", from, to);
        project.replace("src/app.rs", "use ulo_config::Config;", "use ulo_config::Config;\nuse ulo_health::HealthModule;");
        project.add(&["grpc"]);
        let app = project.read("src/app.rs");
        assert_eq!(app.matches("HealthModule::new()").count(), 1, "{app}");
        assert!(app.contains("ulo_health_grpc::HealthGrpc::new()"), "{app}");
    }
}

/// The manifest names a crate before the code does after `cargo add`, and a client bound outside
/// `src/infra.rs` takes the crates a server does.
#[test]
fn crates_the_code_does_not_use_are_not_called_added() {
    let project = Project::new(&["http"]);
    project.replace("Cargo.toml", "[dependencies]\n", "[dependencies]\nulo-ws = \"=0\"\n");
    let refused = project.refused(&["ws"]);
    assert!(refused.contains("nothing under src/ names `ulo_ws::WsModule`") && refused.contains("WsModule::for_root()"), "{refused}");

    let project = Project::new(&["http"]);
    project.replace("Cargo.toml", "[dependencies]\n", "[dependencies]\nulo-rpc = \"=0\"\nulo-rpc-tcp = \"=0\"\n");
    project.write("src/orders.rs", "use ulo_rpc::RpcClientModule;\nuse ulo_rpc_tcp::Tcp;\n");
    let refused = project.refused(&["tcp"]);
    assert!(refused.contains("nothing under src/ names `ulo_rpc::Server`") && refused.contains("the server ulo_rpc::Server::new("), "{refused}");
}

#[test]
fn another_version_a_path_or_smol_is_refused() {
    let project = Project::new(&["http"]);
    let pin = format!("ulo = \"={}\"", compose::VERSION);
    project.replace("Cargo.toml", &pin, "ulo = \"=0.0.1\"");
    let refused = project.refused(&["nats"]);
    assert!(refused.contains("cargo install ulo-cli --version 0.0.1"), "{refused}");
    project.replace("Cargo.toml", "ulo = \"=0.0.1\"", "ulo = { path = \"../ulo\" }");
    let refused = project.refused(&["nats"]);
    assert!(refused.contains("takes `ulo` by `path`") && refused.contains("ulo_rpc_nats::Nats::url("), "{refused}");
    project.replace("Cargo.toml", "[dependencies]\n", "[dependencies]\nulo-runtime-smol = \"=0\"\n");
    assert!(project.refused(&["nats"]).contains("runs on smol"));
}

#[test]
fn a_dry_run_shows_the_changes_and_writes_nothing() {
    let project = Project::new(&["http"]);
    let before = project.files();
    let said = run(&project.0, &catalog(), &words(&["grpc"]), true, None).expect("a plan");
    for part in ["+ ulo-grpc = ", "--- proto/greetings.proto", "--- src/greetings/grpc.rs", "Nothing was written (--dry-run)."] {
        assert!(said.contains(part), "no `{part}`:\n{said}");
    }
    assert_eq!(project.files(), before);
}

#[test]
fn a_read_only_file_is_not_replaced() {
    let project = Project::new(&["http"]);
    let main = project.0.join("src/main.rs");
    let mut permissions = fs::metadata(&main).expect("metadata").permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&main, permissions).expect("set");
    let refused = project.refused(&["tcp"]);
    assert!(refused.contains("src/main.rs is read-only"), "{refused}");
}

#[test]
fn a_library_takes_the_mod_lines_and_main_takes_the_server() {
    let project = Project::new(&["http"]);
    project.write("src/lib.rs", "pub mod app;\npub mod greetings;\npub mod infra;\n");
    project.replace("src/main.rs", "mod app;\nmod greetings;\nmod infra;\n", "");
    project.replace("src/main.rs", "use app::AppModule;", "use demo::app::AppModule;");
    project.replace("src/main.rs", "use infra::AppConfig;", "use demo::infra::AppConfig;");
    project.add(&["grpc", "graphql"]);
    let library = project.read("src/lib.rs");
    assert!(library.contains("mod graphql;"), "{library}");
    assert!(project.read("src/main.rs").contains("ulo_grpc::Server::new(") && !project.read("src/main.rs").contains("mod "));
    assert!(project.read("src/app.rs").contains("crate::graphql::ApiModule"));
    assert!(project.0.join("src/greetings/graphql.rs").is_file());
}

/// `main` only calls the library, which builds the application and serves it.
#[test]
fn a_library_that_serves_takes_the_server_too() {
    let project = Project::new(&["http"]);
    let served = project.read("src/main.rs").replace("mod app;\nmod greetings;\nmod infra;\n", "");
    project.write("src/lib.rs", &format!("pub mod app;\npub mod greetings;\npub mod infra;\n{served}"));
    let main = "fn main() {\n    let _ = demo::main();\n}\n";
    project.write("src/main.rs", main);
    project.add(&["tcp"]);
    assert!(project.read("src/lib.rs").contains("Tcp::new("));
    assert_eq!(project.read("src/main.rs"), main);
    assert!(project.0.join("src/greetings/rpc.rs").is_file());
}

/// What a build may leave out is not taken as added, and nothing is written beside it.
#[test]
fn a_line_under_a_cfg_or_an_optional_dependency_is_refused() {
    let project = Project::new(&["http"]);
    let pin = format!("[dependencies]\nulo-db-mongodb = {{ version = \"={}\", optional = true }}\n", compose::VERSION);
    project.replace("Cargo.toml", "[dependencies]\n", &pin);
    assert!(project.refused(&["mongo"]).contains("is an optional dependency here"));
    project.replace(
        "src/infra.rs",
        "        m.global();\n",
        "        m.global();\n        #[cfg(unix)]\n        m.import(ulo_ws::WsModule::for_root());\n",
    );
    assert!(project.refused(&["ws"]).contains("is registered under `#[cfg]`"));
}

#[cfg(unix)]
#[test]
fn two_names_of_one_file_are_not_both_written() {
    let project = Project::new(&["http"]);
    fs::remove_file(project.0.join("src/app.rs")).expect("removed");
    std::os::unix::fs::symlink("infra.rs", project.0.join("src/app.rs")).expect("a link");
    let infra = project.read("src/infra.rs");
    let error = run(&project.0, &catalog(), &words(&["grpc", "mongo"]), false, None).expect_err("refused");
    assert_eq!(project.read("src/infra.rs"), infra, "{error}");
}

/// The starter deleted, then added to: every file parses, and the command writes no handler.
/// `a_project_with_its_starter_deleted_compiles` builds one.
#[test]
fn a_project_with_no_starter_parses_after_every_capability() {
    let catalog = catalog();
    let project = Project::new(&["http"]);
    project.delete_sample();
    let bare = project.files().into_iter().filter(|(name, _)| !name.ends_with('/')).collect::<Files>();
    for capability in &catalog.capabilities {
        for (file, text) in add(&catalog, &bare, &[&capability.id]) {
            assert!(!file.starts_with("src/greetings"), "{}: {file}", capability.id);
            if file.ends_with(".rs") {
                syn::parse_file(&text).unwrap_or_else(|error| panic!("{} {file}: {error}", capability.id));
            }
        }
    }
}

/// `new a`, the starter deleted, `add b`: built, tested, linted and formatted against the crates
/// of this repository, as `a_composed_project_compiles` is:
/// `cargo test -p ulo-cli --bin ulo -- --ignored starter_deleted_compiles`.
#[test]
#[ignore = "compiles a generated project, which takes minutes"]
fn a_project_with_its_starter_deleted_compiles() {
    let project = Project::new(&["http"]);
    project.delete_sample();
    project.add(&["ws", "grpc", "graphql", "tcp", "sqlite"]);

    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("the repository");
    let mut manifest = project.read("Cargo.toml");
    manifest.push_str("\n[workspace]\n\n[patch.crates-io]\n");
    for entry in fs::read_dir(repository.join("crates")).expect("the crates") {
        let path = entry.expect("an entry").path();
        if path.join("Cargo.toml").is_file() {
            let name = path.file_name().expect("a name").to_string_lossy().into_owned();
            manifest.push_str(&format!("{name} = {{ path = {:?} }}\n", path.display().to_string()));
        }
    }
    project.write("Cargo.toml", &manifest);
    fs::copy(repository.join("Cargo.lock"), project.0.join("Cargo.lock")).expect("a lockfile");
    for arguments in
        [&["fmt", "--check"][..], &["test", "--offline"], &["clippy", "--offline", "--all-targets", "--", "-D", "warnings"]]
    {
        let status = std::process::Command::new(env!("CARGO"))
            .args(arguments)
            .current_dir(&project.0)
            .status()
            .expect("cargo runs");
        assert!(status.success(), "cargo {}", arguments.join(" "));
    }
}

/// A member that takes `rust-version` from its workspace is added to while the workspace's is
/// high enough, and the workspace's manifest is left alone.
#[test]
fn an_inherited_rust_version_is_read_from_the_workspace() {
    let member = Project::new(&["http"]);
    let line = member.read("Cargo.toml").lines().find(|line| line.starts_with("rust-version = ")).map(str::to_owned);
    member.replace("Cargo.toml", &line.expect("declared"), "rust-version.workspace = true");
    // The project, moved below a workspace of its own.
    let workspace = Project(member.0.with_extension("workspace"));
    let _ = fs::remove_dir_all(&workspace.0);
    fs::create_dir_all(&workspace.0).expect("a directory");
    let project = Project(workspace.0.join("shop"));
    fs::rename(&member.0, &project.0).expect("moved");

    for (declared, why) in [
        ("rust-version = \"1.88\"", "`[workspace.package] rust-version` is 1.88, and what is added needs 1.94"),
        ("edition = \"2024\"", "`[workspace.package] rust-version` cannot be read"),
    ] {
        let manifest = format!("[workspace]\nmembers = [\"shop\"]\n\n[workspace.package]\n{declared}\n");
        workspace.write("Cargo.toml", &manifest);
        let refused = project.refused(&["sqlite"]);
        let file = workspace.0.join("Cargo.toml").display().to_string();
        assert!(refused.contains(why) && refused.contains(&file), "{refused}");
        assert!(refused.contains("ulo-db-sqlx") && !refused.contains("rust-version = \"1.94\""), "{refused}");
        assert_eq!(workspace.read("Cargo.toml"), manifest);
    }

    // 1.88 does for what needs no more.
    workspace.write("Cargo.toml", "[workspace]\nmembers = [\"shop\"]\n\n[workspace.package]\nrust-version = \"1.88\"\n");
    project.add(&["tcp"]);
    workspace.write("Cargo.toml", "[workspace]\nmembers = [\"shop\"]\n\n[workspace.package]\nrust-version = \"1.94\"\n");
    project.add(&["sqlite"]);
    assert!(project.read("Cargo.toml").contains("rust-version.workspace = true"));
    assert!(workspace.read("Cargo.toml").ends_with("rust-version = \"1.94\"\n"));
}

#[test]
fn a_write_ends_by_asking_for_cargo_check() {
    let project = Project::new(&["http"]);
    let dry = run(&project.0, &catalog(), &words(&["tcp"]), true, None).expect("a plan");
    assert!(!dry.contains("cargo check"), "{dry}");
    let said = project.add(&["tcp"]);
    assert!(said.contains("Run `cargo check`"), "{said}");
    assert!(!project.add(&["tcp"]).contains("cargo check"));
}

/// `Outcome` is what `run` reports from; a plan over a project held in memory answers the same.
#[test]
fn a_plan_names_what_it_added_and_what_it_left_out() {
    let catalog = catalog();
    let mut project = new(&catalog, &["http"]);
    project.insert("src/greetings/service.rs".to_owned(), "// mine\n".to_owned());
    let mut staged = Staged::over(project);
    let outcome: Outcome<'_> = plan(&catalog, &mut staged, &Layout::generated(), &words(&["ws"])).expect("planned");
    assert_eq!(outcome.added.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["ws"]);
    assert_eq!(outcome.skipped.len(), 1);
}

#[test]
fn a_declined_plan_is_shown_and_nothing_is_written() {
    let project = Project::new(&["http"]);
    let before = project.files();
    let mut shown = String::new();
    let mut approve = |plan: &str| -> anyhow::Result<()> {
        shown = plan.to_owned();
        anyhow::bail!("declined")
    };
    let error = run(&project.0, &catalog(), &words(&["nats"]), false, Some(&mut approve)).expect_err("declined");
    assert_eq!(error.to_string(), "declined");
    assert!(shown.contains("ulo-rpc-nats") && shown.contains("src/greetings/rpc.rs"), "{shown}");
    assert_eq!(project.files(), before);
}

#[test]
fn an_approved_plan_is_written_and_not_told_twice() {
    let project = Project::new(&["http"]);
    let mut asked = 0;
    let mut approve = |_: &str| -> anyhow::Result<()> {
        asked += 1;
        Ok(())
    };
    let told = run(&project.0, &catalog(), &words(&["nats"]), false, Some(&mut approve)).expect("added");
    assert!(told.starts_with("Done.\nRun `cargo check`") && !told.contains("ulo-rpc-nats"), "{told}");
    // Held now, so there is nothing to approve.
    run(&project.0, &catalog(), &words(&["nats"]), false, Some(&mut approve)).expect("nothing to add");
    assert_eq!(asked, 1);
    assert!(project.files().keys().any(|file| file.ends_with("greetings/rpc.rs")));
}

#[test]
fn what_is_offered_leaves_out_what_is_held_and_what_it_excludes() {
    let project = Project::new(&["http", "postgres", "nats"]);
    let catalog = catalog();
    let held = present(&catalog, &Staged::new(&project.0)).expect("held");
    let offered: Vec<&str> = offered(&catalog, &held).iter().map(|capability| capability.id.as_str()).collect();
    for gone in ["http", "rpc-nats", "rpc-tcp", "sqlx-postgres", "diesel-sqlite"] {
        assert!(!offered.contains(&gone), "{gone}: {offered:?}");
    }
    for kept in ["ws", "grpc", "rpc-nats-client", "rpc-tcp-client", "mongodb", "redis-store"] {
        assert!(offered.contains(&kept), "{kept}: {offered:?}");
    }
}

#[test]
fn the_words_chosen_for_a_project_are_the_command_line_s() {
    use crate::commands::ask::tests::{Script, one, take};
    let project = Project::new(&["http"]);
    let mut script = Script::new([take(&["WebSocket connections"]), one("MongoDB")]);
    let words = answered(&project.0, &catalog(), &mut script).expect("answers");
    assert_eq!(words, Some(vec!["ws".to_owned(), "mongo".to_owned()]));
    assert!(!script.asked[0].1.iter().any(|choice| choice == "HTTP requests"), "{:?}", script.asked);
}
