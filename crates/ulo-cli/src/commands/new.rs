//! `ulo new`: a project laid out in feature folders, for one transport and optionally one database
//! layer, and placed in the Cargo workspace it is created under.
//!
//! What a transport or a database adds to the project is its capability in `catalog.toml`, compiled
//! into the binary; the files are the templates under `src/templates/new/`.
//!
//! `Plan::build` renders every file in memory first, so a template slot left unfilled fails
//! before anything is written. `execute` then creates the directory, writes the files, and edits
//! the ancestor workspace's manifest last.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use colored::Colorize;
use serde::Deserialize;
use tokio::fs;

use super::workspace::{self, Placement};
use super::{is_keyword, render};

/// The version every `ulo-*` dependency of a generated project is pinned to, exactly. The
/// framework's crates are released together, and a caret requirement on a pre-release or a `0.x`
/// would let a later release meet templates written for an earlier one.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The third-party crates every project's own code names.
const THIRD_PARTY: [&str; 2] = [
    r#"serde = { version = "1", features = ["derive"] }"#,
    r#"tracing-subscriber = { version = "0.3", features = ["env-filter"] }"#,
];

/// The project's one dev-dependency: its tests are `#[tokio::test]`, and `main` reaches tokio
/// through `ulo-runtime-tokio`.
const DEV_DEPENDENCY: &str = r#"tokio = { version = "1", features = ["macros", "rt-multi-thread"] }"#;

/// The arguments of `ulo new`.
#[derive(clap::Args)]
pub struct NewArgs {
    /// The project's name, which is also its directory
    project_name: String,

    /// The transport the project serves
    #[arg(long, value_enum, default_value_t = Transport::Http)]
    transport: Transport,

    /// A database layer, named `<module>-<backend>` or by its client alone: `sqlx-postgres`,
    /// `diesel-sqlite`, `mongodb`
    #[arg(long, value_enum)]
    db: Option<Db>,
}

/// The transport `--transport` names, which decides the handler file, the server and the crates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Transport {
    /// HTTP/1.1 on hyper, with the health probes
    Http,
    /// WebSocket gateways on the HTTP server's port, with the health probes
    Ws,
    /// gRPC from a `.proto` file, with `grpc.health.v1`
    Grpc,
    /// RPC over TCP
    RpcTcp,
    /// RPC over UDP
    RpcUdp,
    /// RPC over NATS
    RpcNats,
    /// RPC over Redis Pub/Sub
    RpcRedis,
    /// RPC over RabbitMQ
    RpcRabbitmq,
    /// RPC over MQTT 5
    RpcMqtt,
    /// RPC over Kafka
    RpcKafka,
}

/// The database layer `--db` names, `<module>-<backend>`, or the client alone for `mongodb` and
/// `redis`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Db {
    /// `ulo-db-sqlx` over PostgreSQL, injecting `sqlx::PgPool`
    SqlxPostgres,
    /// `ulo-db-sqlx` over MySQL, injecting `sqlx::MySqlPool`
    SqlxMysql,
    /// `ulo-db-sqlx` over SQLite, injecting `sqlx::SqlitePool`
    SqlxSqlite,
    /// `ulo-db-seaorm` over PostgreSQL, injecting `sea_orm::DatabaseConnection`
    SeaormPostgres,
    /// `ulo-db-seaorm` over MySQL, injecting `sea_orm::DatabaseConnection`
    SeaormMysql,
    /// `ulo-db-seaorm` over SQLite, injecting `sea_orm::DatabaseConnection`
    SeaormSqlite,
    /// `ulo-db-diesel` over PostgreSQL, injecting a deadpool `Pool` of diesel-async connections
    DieselPostgres,
    /// `ulo-db-diesel` over MySQL, injecting a deadpool `Pool` of diesel-async connections
    DieselMysql,
    /// `ulo-db-diesel` over SQLite, injecting a deadpool `Pool` of diesel-async connections
    DieselSqlite,
    /// `ulo-db-mongodb`, injecting `mongodb::Client`
    Mongodb,
    /// `ulo-db-redis`, injecting `redis::aio::ConnectionManager`
    Redis,
}

impl Db {
    /// The capability `--db` asks for. `redis` names the store here; the catalog keeps the bare word
    /// apart from RPC over Redis.
    fn capability(self) -> String {
        match self {
            Db::Redis => "redis-store".to_owned(),
            _ => value_name(self),
        }
    }
}

/// `catalog.toml`, as far as a project is written from it. `tests/catalog.rs` holds the file.
#[derive(Deserialize)]
pub(super) struct Catalog {
    every_project: Vec<String>,
    #[serde(rename = "crate")]
    crates: Vec<Published>,
    #[serde(rename = "capability")]
    capabilities: Vec<Capability>,
}

#[derive(Deserialize)]
struct Published {
    name: String,
    rust: String,
}

/// One thing a project can ask for. The fields are described at the head of `catalog.toml`.
#[derive(Deserialize)]
pub(super) struct Capability {
    pub(super) id: String,
    pub(super) crates: Vec<String>,
    #[serde(default)]
    build: Vec<String>,
    #[serde(default)]
    also: Vec<String>,
    #[serde(default)]
    needs: Vec<String>,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    third_party: Vec<String>,
    pub(super) server: Option<String>,
    pub(super) config: Option<Setting>,
    #[serde(default)]
    root: Vec<String>,
    #[serde(default)]
    pub(super) infra: Vec<String>,
    client: Option<Client>,
    sample: Option<Sample>,
    #[serde(default)]
    files: Vec<Extra>,
}

/// One key of `config/app.toml`, under the section `path`, and the value the project starts with.
#[derive(Deserialize)]
pub(super) struct Setting {
    pub(super) path: String,
    pub(super) key: String,
    pub(super) value: String,
}

/// The type a service injects to reach a database, and what to call the field.
#[derive(Deserialize)]
struct Client {
    field: String,
    #[serde(rename = "type")]
    ty: String,
}

/// The handler file of the sample feature, and the controller it declares.
#[derive(Deserialize)]
struct Sample {
    file: String,
    #[serde(rename = "type")]
    ty: String,
}

/// A file of the project and the template it is written from.
#[derive(Deserialize)]
struct Extra {
    path: String,
    template: String,
}

impl Catalog {
    pub(super) fn read() -> Result<Catalog> {
        toml::from_str(include_str!("../../catalog.toml")).context("catalog.toml does not parse")
    }

    /// The capabilities `ids` name and every one they need, in the catalog's order, which is the
    /// order their lines take in the files that hold several.
    pub(super) fn closure(&self, ids: &[String]) -> Result<Vec<&Capability>> {
        let mut wanted: BTreeSet<&str> = BTreeSet::new();
        let mut pending: Vec<&str> = ids.iter().map(String::as_str).collect();
        while let Some(id) = pending.pop() {
            let Some(capability) = self.capabilities.iter().find(|capability| capability.id == id) else {
                bail!("catalog.toml has no capability `{id}`");
            };
            if wanted.insert(&capability.id) {
                pending.extend(capability.needs.iter().map(String::as_str));
            }
        }
        Ok(self.capabilities.iter().filter(|capability| wanted.contains(capability.id.as_str())).collect())
    }

    /// The highest `rust-version` among `crates`.
    fn rust_version<'a>(&self, crates: impl Iterator<Item = &'a str>) -> String {
        let number = |version: &str| -> (u32, u32) {
            let mut parts = version.split('.').map(|part| part.parse().unwrap_or(0));
            (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
        };
        crates
            .filter_map(|name| self.crates.iter().find(|published| published.name == name))
            .map(|published| published.rust.as_str())
            .max_by_key(|version| number(version))
            .unwrap_or_default()
            .to_owned()
    }
}

/// The template a path under `src/templates/new/` names.
fn template(path: &str) -> Result<&'static str> {
    Ok(match path {
        "greetings/grpc.rs" => include_str!("../templates/new/greetings/grpc.rs"),
        "greetings/http.rs" => include_str!("../templates/new/greetings/http.rs"),
        "greetings/rpc.rs" => include_str!("../templates/new/greetings/rpc.rs"),
        "greetings/ws.rs" => include_str!("../templates/new/greetings/ws.rs"),
        "grpc/build.rs" => include_str!("../templates/new/grpc/build.rs"),
        "grpc/greetings.proto" => include_str!("../templates/new/grpc/greetings.proto"),
        _ => bail!("catalog.toml names the template `{path}`, which the CLI does not hold"),
    })
}

/// The lines of `register`, indented to its body.
fn register_body<'a>(statements: impl Iterator<Item = &'a str>) -> String {
    let mut seen = BTreeSet::new();
    statements
        .filter(|statement| seen.insert(*statement))
        .flat_map(str::lines)
        .map(|line| format!("        {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `AppConfig` and the structs under it, one per section of `setting`'s path, down to the key.
fn settings_structs(setting: &Setting) -> String {
    let pascal = |segment: &str| {
        let mut chars = segment.chars();
        chars.next().map(|first| first.to_ascii_uppercase().to_string() + chars.as_str()).unwrap_or_default()
    };
    let mut name = "AppConfig".to_owned();
    let mut structs = Vec::new();
    for segment in setting.path.split('.') {
        let next = format!("{}Config", pascal(segment));
        structs.push((name, format!("pub {segment}: {next},")));
        name = next;
    }
    structs.push((name, format!("pub {}: String,", setting.key)));
    structs
        .into_iter()
        .map(|(name, field)| format!("#[derive(Clone, Debug, Default, Deserialize)]\npub struct {name} {{\n    {field}\n}}"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// A project, as the files it is written as.
pub(super) struct Plan {
    /// Paths relative to the project's root, with their contents.
    pub(super) files: Vec<(String, String)>,
    /// The names of the crates the project depends on, which its own name may not equal.
    dependencies: Vec<String>,
    /// The `field: Dep<..>` a service declares to reach the database, with `--db`.
    client: Option<String>,
}

impl Plan {
    fn manifest(&self) -> &str {
        self.files.iter().find(|(path, _)| path == "Cargo.toml").map_or("", |(_, text)| text.as_str())
    }

    /// Makes the project its own workspace root, which is how cargo accepts a package below a
    /// workspace that does not list it.
    fn make_standalone(&mut self) {
        if let Some((_, text)) = self.files.iter_mut().find(|(path, _)| path == "Cargo.toml")
            && !text.contains("\n[workspace]")
        {
            text.push_str("\n[workspace]\n");
        }
    }

    pub(super) fn build(name: &str, transport: Transport, db: Option<Db>) -> Result<Plan> {
        let catalog = Catalog::read()?;
        let mut asked = vec![value_name(transport)];
        asked.extend(db.map(Db::capability));
        let chosen = catalog.closure(&asked)?;
        let version = [("version", VERSION)];
        let pin = |name: &str| format!(r#"{name} = "={VERSION}""#);

        let mut crates: BTreeMap<&str, Vec<&str>> =
            catalog.every_project.iter().map(|name| (name.as_str(), Vec::new())).collect();
        for capability in &chosen {
            for name in capability.crates.iter().chain(&capability.also) {
                crates.entry(name).or_default();
            }
            for (name, features) in &capability.features {
                crates.entry(name).or_default().extend(features.iter().map(String::as_str));
            }
        }
        let build: BTreeSet<&str> =
            chosen.iter().flat_map(|capability| &capability.build).map(String::as_str).collect();

        let mut dependencies: Vec<String> = THIRD_PARTY.iter().map(|line| (*line).to_owned()).collect();
        dependencies.extend(chosen.iter().flat_map(|capability| capability.third_party.iter().cloned()));
        dependencies.extend(crates.iter().map(|(name, features)| match features.as_slice() {
            [] => pin(name),
            features => format!(r#"{name} = {{ version = "={VERSION}", features = ["{}"] }}"#, features.join(r#"", ""#)),
        }));
        dependencies.sort();
        let dependency_names: Vec<String> = dependencies
            .iter()
            .map(String::as_str)
            .chain([DEV_DEPENDENCY])
            .filter_map(|line| line.split_whitespace().next())
            .map(str::to_owned)
            .collect();

        let sections = match build.is_empty() {
            true => String::new(),
            false => {
                let lines: Vec<String> = build.iter().map(|name| pin(name)).collect();
                format!("\n[build-dependencies]\n{}\n", lines.join("\n"))
            }
        };
        let rust_version = catalog.rust_version(crates.keys().chain(&build).copied());
        let manifest = render(
            include_str!("../templates/new/Cargo.txt"),
            &[
                ("name", name),
                ("rust_version", rust_version.as_str()),
                ("dependencies", dependencies.join("\n").as_str()),
                ("sections", sections.as_str()),
                ("dev_dependencies", DEV_DEPENDENCY),
            ],
        )?;

        let mut served = chosen.iter().filter_map(|capability| Some((capability.server.as_ref()?, capability.config.as_ref()?)));
        let (Some((server, listens)), None) = (served.next(), served.next()) else {
            bail!("catalog.toml gives `{}` no single server with a setting", asked.join("`, `"));
        };
        let mut config = render(
            include_str!("../templates/new/config.toml"),
            &[("path", listens.path.as_str()), ("key", &listens.key), ("value", &listens.value)],
        )?;
        for setting in chosen.iter().filter(|capability| capability.server.is_none()).filter_map(|c| c.config.as_ref()) {
            config.push_str(&format!("\n[{}]\n{} = \"{}\"\n", setting.path, setting.key, setting.value));
        }

        let main = render(include_str!("../templates/new/common/main.rs"), &[("server", server.as_str())])?;

        let clients: Vec<&Client> = chosen.iter().filter_map(|capability| capability.client.as_ref()).collect();
        let mut infra = vec![
            "m.import(ConfigModule::<AppConfig>::new(&self.config));".to_owned(),
            "m.reexport::<AppConfig>();".to_owned(),
        ];
        for capability in &chosen {
            infra.extend(capability.infra.iter().cloned());
            infra.extend(capability.client.iter().map(|client| format!("m.reexport::<{}>();", client.ty)));
        }
        let infra = render(
            include_str!("../templates/new/common/infra.rs"),
            &[("settings", &settings_structs(listens)), ("register", &register_body(infra.iter().map(String::as_str)))],
        )?;

        let root = ["m.import(Infra::new(&self.config));"]
            .into_iter()
            .chain(chosen.iter().flat_map(|capability| &capability.root).map(String::as_str))
            .chain(["m.import(crate::greetings::GreetingsModule);"]);
        let app = render(include_str!("../templates/new/common/app.rs"), &[("register", &register_body(root))])?;

        // A capability another one needs brings its server and its crates, and not its sample.
        let requested: Vec<&&Capability> = chosen.iter().filter(|capability| asked.contains(&capability.id)).collect();
        let samples: Vec<&Sample> = requested.iter().filter_map(|capability| capability.sample.as_ref()).collect();
        let module = |sample: &Sample| sample.file.trim_end_matches(".rs").to_owned();
        let mut modules: Vec<String> = samples.iter().map(|sample| format!("mod {};", module(sample))).collect();
        modules.push("mod service;".to_owned());
        // The order `rustfmt` gives `mod` lines.
        modules.sort();
        let controllers: Vec<String> =
            samples.iter().map(|sample| format!("{}::{}", module(sample), sample.ty)).collect();
        let greetings = render(
            include_str!("../templates/new/common/greetings.rs"),
            &[("modules", &modules.join("\n")), ("controller", &controllers.join(",\n        "))],
        )?;

        let mut files = vec![
            ("Cargo.toml".to_owned(), manifest),
            (".gitignore".to_owned(), include_str!("../templates/new/gitignore.txt").to_owned()),
            ("config/app.toml".to_owned(), config),
            ("src/main.rs".to_owned(), main),
            ("src/app.rs".to_owned(), app),
            ("src/infra.rs".to_owned(), infra),
            ("src/greetings.rs".to_owned(), greetings),
            ("src/greetings/service.rs".to_owned(), include_str!("../templates/new/greetings/service.rs").to_owned()),
        ];
        for sample in samples {
            let content = template(&format!("greetings/{}", sample.file))?;
            files.push((format!("src/greetings/{}", sample.file), content.to_owned()));
        }
        for extra in requested.iter().flat_map(|capability| &capability.files) {
            files.push((extra.path.clone(), render(template(&extra.template)?, &version)?));
        }
        let client = clients.first().map(|client| format!("{}: Dep<{}>", client.field, client.ty));
        Ok(Plan { files, dependencies: dependency_names, client })
    }
}

/// Writes the project into a new directory named after it, under the current directory. Fails
/// before writing anything when the name holds anything but ASCII letters, digits, `-` and `_`,
/// does not start with a letter, is a Rust keyword, or names a crate the project depends on or a
/// standard-library crate, or when the directory exists; a failure while writing removes the
/// directory.
pub async fn execute(args: NewArgs) -> Result<()> {
    let mut plan = Plan::build(&args.project_name, args.transport, args.db)?;
    validate_project_name(&args.project_name, &plan.dependencies)?;

    let root = PathBuf::from(&args.project_name);
    let absolute = std::env::current_dir().context("Failed to read the working directory")?.join(&root);
    let mut placement = workspace::place(&absolute);
    if matches!(placement, Placement::Standalone { .. }) {
        plan.make_standalone();
    }
    // `create_dir` refuses an existing directory atomically, so a project is never written into
    // one that appeared after the check, and the cleanup below only ever removes what this made.
    fs::create_dir(&root)
        .await
        .with_context(|| format!("Failed to create directory '{}'", args.project_name))?;
    if let Err(error) = write_files(&root, &plan.files).await {
        let _ = fs::remove_dir_all(&root).await;
        return Err(error);
    }
    // The ancestor manifest is edited last, so a failure before this leaves nothing of it behind.
    if let Placement::Member { manifest, text, .. } = &placement
        && let Err(error) = workspace::write(manifest, text)
    {
        plan.make_standalone();
        let manifest_path = root.join("Cargo.toml");
        if let Err(error) = fs::write(&manifest_path, plan.manifest()).await {
            let _ = fs::remove_dir_all(&root).await;
            return Err(error).with_context(|| format!("Failed to write {}", manifest_path.display()));
        }
        placement = Placement::Standalone { manifest: manifest.clone(), reason: error.to_string() };
    }

    let inject = match &plan.client {
        Some(client) => format!("\n\nInject the database client in a service as `{client}`."),
        None => String::new(),
    };
    let transport = value_name(args.transport);
    let layers = match args.db {
        Some(db) => format!("transport {transport}, database {}", value_name(db)),
        None => format!("transport {transport}"),
    };
    match &placement {
        Placement::Member { manifest, member, .. } => {
            println!("Added `{member}` to the members of the workspace at {}.", manifest.display());
        }
        Placement::Standalone { manifest, reason } => println!(
            "{} cannot take the project as a member ({reason}); the project's manifest carries an empty `[workspace]` table, so it builds with a Cargo.lock and target directory of its own.",
            manifest.display()
        ),
        Placement::Outside | Placement::Covered => {}
    }
    println!(
        "\n{}",
        format!(
            "Created project '{name}' ({layers}).\n\nNext steps:\n  cd {name}\n  cargo test\n  cargo run\n\nThe addresses it serves on and connects to are in config/app.toml.{inject}",
            name = args.project_name,
        )
        .green()
    );
    Ok(())
}

/// The name a `ValueEnum` variant has on the command line.
fn value_name<T: ValueEnum>(value: T) -> String {
    value.to_possible_value().map(|value| value.get_name().to_owned()).unwrap_or_default()
}

fn validate_project_name(name: &str, dependencies: &[String]) -> Result<()> {
    if name.is_empty() {
        bail!("Project name cannot be empty");
    }
    if name.chars().any(|c| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
        bail!("Project name contains invalid characters. Use only alphanumerics, '-' or '_'");
    }
    if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        bail!("Project name must start with a letter");
    }
    if is_keyword(name) || is_keyword(&name.replace('-', "_")) {
        bail!("'{name}' is a Rust keyword and cannot name a package");
    }
    // Cargo refuses a package named for a crate it depends on, and a name that shadows the
    // standard library's.
    let crate_name = name.replace('-', "_");
    let taken = dependencies.iter().any(|dependency| dependency.replace('-', "_") == crate_name);
    if taken || ["std", "core", "alloc", "proc_macro", "test"].contains(&crate_name.as_str()) {
        bail!("'{name}' is the name of a crate the project depends on; choose another");
    }
    if Path::new(name).exists() {
        bail!("Directory '{name}' already exists");
    }
    Ok(())
}

async fn write_files(root: &Path, files: &[(String, String)]) -> Result<()> {
    for (path, content) in files {
        let full = root.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)
                .await
                .with_context(|| format!("Failed to create directory {}", parent.display()))?;
        }
        fs::write(&full, content)
            .await
            .with_context(|| format!("Failed to write {}", full.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::ValueEnum;

    use super::{Db, Plan, Transport, validate_project_name};

    fn file<'a>(plan: &'a Plan, path: &str) -> &'a str {
        plan.files.iter().find(|(name, _)| name == path).map(|(_, text)| text.as_str()).expect("the file is written")
    }

    #[test]
    fn every_transport_is_written_with_its_server_and_sample_and_no_slot_left() {
        for &transport in Transport::value_variants() {
            let dbs = std::iter::once(None).chain(Db::value_variants().iter().copied().map(Some));
            for db in dbs {
                let plan = Plan::build("demo", transport, db).unwrap_or_else(|error| panic!("{transport:?} {db:?}: {error}"));
                for (path, text) in &plan.files {
                    assert!(!text.contains("@@"), "{transport:?} {db:?}: {path} holds an unfilled slot");
                }
                assert!(file(&plan, "src/main.rs").contains("Server::new("), "{transport:?}: no server");
                let sample = plan.files.iter().filter(|(path, _)| path.starts_with("src/greetings/")).count();
                assert_eq!(sample, 2, "{transport:?}: the service and one handler file");
            }
        }
    }

    #[test]
    fn every_database_is_imported_and_re_exported_by_infra() {
        for &db in Db::value_variants() {
            let plan = Plan::build("demo", Transport::Http, Some(db)).expect("a plan");
            let infra = file(&plan, "src/infra.rs");
            assert!(infra.contains("Module::") && infra.contains("::from_config("), "{db:?}: no store\n{infra}");
            let client = plan.client.as_deref().unwrap_or_else(|| panic!("{db:?}: no client"));
            let ty = client.split_once("Dep<").and_then(|(_, rest)| rest.strip_suffix('>')).expect(client);
            assert!(infra.contains(&format!("m.reexport::<{ty}>();")), "{db:?}: `{ty}` is not re-exported\n{infra}");
        }
    }

    #[test]
    fn a_feature_holds_the_service_and_one_handler_per_transport() {
        let plan = Plan::build("demo", Transport::Ws, None).expect("a plan");
        let module = file(&plan, "src/greetings.rs");
        assert!(module.contains("mod service;\nmod ws;"), "{module}");
        assert!(module.contains("ws::GreetingsWs,"), "{module}");
        // `ws` needs `http`: its server and settings, and not its handler.
        assert!(!module.contains("http::"), "{module}");
        assert!(plan.files.iter().all(|(path, _)| path != "src/greetings/http.rs"));
        assert!(file(&plan, "config/app.toml").contains("[http]\naddress = "));
        assert!(file(&plan, "src/infra.rs").contains("m.import(ulo_ws::WsModule::for_root());"));
    }

    #[test]
    fn a_link_has_a_config_section_and_settings_of_its_own() {
        let plan = Plan::build("demo", Transport::RpcNats, None).expect("a plan");
        let config = file(&plan, "config/app.toml");
        assert!(config.contains("[rpc.nats]\nurl = "), "{config}");
        let infra = file(&plan, "src/infra.rs");
        for line in ["pub rpc: RpcConfig,", "pub nats: NatsConfig,", "pub url: String,"] {
            assert!(infra.contains(line), "no `{line}`\n{infra}");
        }
        assert!(file(&plan, "src/main.rs").contains("Nats::url(settings.rpc.nats.url)"));
    }

    #[test]
    fn the_rust_version_is_the_highest_a_dependency_needs() {
        for (db, rust) in [(None, "1.88"), (Some(Db::DieselSqlite), "1.89"), (Some(Db::SqlxSqlite), "1.94")] {
            let plan = Plan::build("demo", Transport::Http, db).expect("a plan");
            let manifest = file(&plan, "Cargo.toml");
            assert!(manifest.contains(&format!("rust-version = \"{rust}\"")), "{db:?}:\n{manifest}");
        }
    }

    #[test]
    fn the_manifest_pins_the_framework_exactly_and_names_the_package() {
        let plan = Plan::build("demo", Transport::Http, None).expect("a plan");
        let manifest = file(&plan, "Cargo.toml");
        assert!(manifest.contains("name = \"demo\""), "{manifest}");
        let pin = format!("ulo = \"={}\"", env!("CARGO_PKG_VERSION"));
        assert!(manifest.contains(&pin), "{manifest}");
    }

    /// `main` reaches tokio through `ulo-runtime-tokio`; only the `#[tokio::test]` tests name it.
    #[test]
    fn tokio_is_a_dev_dependency_alone() {
        for &transport in Transport::value_variants() {
            let plan = Plan::build("demo", transport, None).expect("a plan");
            let manifest = file(&plan, "Cargo.toml");
            let (built, dev) = manifest.split_once("[dev-dependencies]").expect("a dev-dependencies table");
            assert!(!built.lines().any(|line| line.starts_with("tokio ")), "{transport:?}: tokio outside [dev-dependencies]:\n{manifest}");
            assert!(dev.lines().any(|line| line.starts_with("tokio ")), "{transport:?}: no tokio in [dev-dependencies]:\n{manifest}");
            assert!(plan.dependencies.iter().any(|name| name == "tokio"), "{transport:?}: a project named `tokio` is not refused");
        }
    }

    #[test]
    fn the_logger_shows_info_when_rust_log_is_unset() {
        let plan = Plan::build("demo", Transport::Http, None).expect("a plan");
        let main = file(&plan, "src/main.rs");
        assert!(main.contains("EnvFilter::new(\"info\")"), "the default filter is not info:\n{main}");
        assert!(!main.contains("fmt::init();"), "`fmt::init()` hides the \"listening\" line:\n{main}");
    }

    #[test]
    fn a_grpc_project_writes_the_proto_and_build_script() {
        let plan = Plan::build("demo", Transport::Grpc, None).expect("a plan");
        file(&plan, "proto/greetings.proto");
        file(&plan, "build.rs");
    }

    #[test]
    fn a_name_cargo_or_rust_would_refuse_is_refused() {
        let taken = vec!["ulo-http".to_owned()];
        for name in ["", "9app", "my app", "fn", "ulo-http", "ulo_http", "std", "a/b"] {
            assert!(validate_project_name(name, &taken).is_err(), "{name:?} was accepted");
        }
        assert!(validate_project_name("my-app_2", &taken).is_ok());
    }

    mod composed {
        use std::collections::BTreeMap;
        use std::fs;
        use std::path::{Path, PathBuf};

        use clap::ValueEnum;

        use super::super::{Capability, Catalog, Db, Plan, THIRD_PARTY, Transport, VERSION, render, template, value_name};
        use crate::editor::{Edit, ModuleAt, Staged, Table};

        type Files = BTreeMap<String, String>;

        /// A generated project on disk, removed when dropped.
        struct Project(PathBuf);

        impl Project {
            fn new(label: &str, transport: Transport, db: Option<Db>) -> Project {
                let root = std::env::temp_dir().join(format!("ulo-cli-composed-{}-{label}", std::process::id()));
                let _ = fs::remove_dir_all(&root);
                for (path, text) in Plan::build("demo", transport, db).expect("a plan").files {
                    let path = root.join(path);
                    fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
                    fs::write(path, text).expect("a file");
                }
                Project(root)
            }

            fn apply(&self, edits: &[Edit]) {
                let mut staged = Staged::new(&self.0);
                staged.stage(edits).unwrap_or_else(|refusal| panic!("{}: {refusal}", self.0.display()));
                staged.commit().expect("written");
            }

            fn files(&self) -> Files {
                fn walk(dir: &Path, root: &Path, files: &mut Files) {
                    for entry in fs::read_dir(dir).expect("a directory") {
                        let path = entry.expect("an entry").path();
                        if path.is_dir() {
                            walk(&path, root, files);
                        } else {
                            let name = path.strip_prefix(root).expect("below the root").display().to_string().replace('\\', "/");
                            files.insert(name, fs::read_to_string(&path).expect("a file"));
                        }
                    }
                }
                let mut files = Files::new();
                walk(&self.0, &self.0, &mut files);
                files
            }
        }

        impl Drop for Project {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        /// The argument of `m.import(..);`.
        fn imported(statement: &str) -> Option<String> {
            let squashed: String = statement.chars().filter(|c| !c.is_whitespace()).collect();
            squashed.strip_prefix("m.import(").and_then(|rest| rest.strip_suffix(");")).map(str::to_owned)
        }

        /// What adding the capability `asked` to a project is, as far as the catalog's fields say.
        fn additions(catalog: &Catalog, asked: &str) -> Vec<Edit> {
            let main = || "src/main.rs".to_owned();
            let infra = || "src/infra.rs".to_owned();
            let named = |file: &str, name: &str| ModuleAt::Named { file: file.into(), name: name.into() };
            let mut edits = Vec::new();
            let chosen = catalog.closure(&[asked.to_owned()]).expect("a capability");
            for capability in &chosen {
                let position = catalog.capabilities.iter().position(|other| other.id == capability.id).expect("listed");
                let later: &[Capability] = &catalog.capabilities[position + 1..];
                let mut crates: BTreeMap<&str, Vec<&str>> =
                    capability.crates.iter().chain(&capability.also).map(|name| (name.as_str(), Vec::new())).collect();
                for (name, features) in &capability.features {
                    crates.entry(name).or_default().extend(features.iter().map(String::as_str));
                }
                let dependency = |table, line: String| Edit::Dependency { table, line };
                for (name, features) in &crates {
                    let line = match features.as_slice() {
                        [] => format!("{name} = \"={VERSION}\""),
                        features => format!("{name} = {{ version = \"={VERSION}\", features = [\"{}\"] }}", features.join("\", \"")),
                    };
                    edits.push(dependency(Table::Dependencies, line));
                }
                for line in &capability.third_party {
                    assert!(!THIRD_PARTY.contains(&line.as_str()));
                    edits.push(dependency(Table::Dependencies, line.clone()));
                }
                for name in &capability.build {
                    edits.push(dependency(Table::BuildDependencies, format!("{name} = \"={VERSION}\"")));
                }
                let names = crates.keys().copied().chain(capability.build.iter().map(String::as_str));
                edits.push(Edit::RustVersion { version: catalog.rust_version(names) });
                if let Some(setting) = &capability.config {
                    edits.push(Edit::Config {
                        file: "config/app.toml".into(),
                        section: setting.path.clone(),
                        key: setting.key.clone(),
                        value: setting.value.clone(),
                        before: later.iter().filter_map(|c| Some(c.config.as_ref()?.path.clone())).collect(),
                    });
                }
                if let (Some(server), Some(setting)) = (&capability.server, &capability.config) {
                    let top = |path: &str| path.split('.').next().unwrap_or(path).to_owned();
                    edits.push(Edit::Settings {
                        file: infra(),
                        root: "AppConfig".into(),
                        path: setting.path.split('.').map(str::to_owned).collect(),
                        key: setting.key.clone(),
                        before: later
                            .iter()
                            .filter(|c| c.server.is_some())
                            .filter_map(|c| Some(top(&c.config.as_ref()?.path)))
                            .filter(|field| *field != top(&setting.path))
                            .collect(),
                    });
                    edits.push(Edit::Server {
                        file: main(),
                        expr: server.clone(),
                        before: later
                            .iter()
                            .filter_map(|c| c.server.as_ref()?.split_once("new(").map(|(path, _)| format!("{path}new(")))
                            .collect(),
                    });
                }
                let client = capability.client.iter().map(|client| format!("m.reexport::<{}>();", client.ty));
                for statement in capability.infra.iter().cloned().chain(client) {
                    edits.push(Edit::Register {
                        module: named("src/infra.rs", "Infra"),
                        statement,
                        before: later.iter().flat_map(|c| &c.infra).filter_map(|s| imported(s)).collect(),
                    });
                }
                for statement in &capability.root {
                    // A line this capability shares with a later one, as `http` and `grpc` share the
                    // health module, marks no place for its other lines.
                    let mut before: Vec<String> =
                        later.iter().flat_map(|c| &c.root).filter(|s| !capability.root.contains(s)).filter_map(|s| imported(s)).collect();
                    // The features come after whatever the application serves as a whole.
                    before.push("crate::".into());
                    edits.push(Edit::Register { module: ModuleAt::Root { main: main() }, statement: statement.clone(), before });
                }
                for file in &capability.files {
                    let content = render(template(&file.template).expect("a template"), &[("version", VERSION)]).expect("rendered");
                    edits.push(Edit::Create { file: file.path.clone(), content });
                }
                if let Some(sample) = capability.sample.as_ref().filter(|_| capability.id == asked) {
                    let module = sample.file.trim_end_matches(".rs");
                    let file = "src/greetings.rs".to_owned();
                    edits.push(Edit::Mod { file, name: module.to_owned() });
                    edits.push(Edit::Register {
                        module: named("src/greetings.rs", "GreetingsModule"),
                        statement: format!("m.controller::<{module}::{}>();", sample.ty),
                        before: later
                            .iter()
                            .filter_map(|c| c.sample.as_ref())
                            .map(|s| format!("{}::{}", s.file.trim_end_matches(".rs"), s.ty))
                            .collect(),
                    });
                    edits.push(Edit::Create {
                        file: format!("src/greetings/{}", sample.file),
                        content: template(&format!("greetings/{}", sample.file)).expect("a template").to_owned(),
                    });
                }
            }
            edits
        }

        fn same(left: &Files, right: &Files, what: &str) {
            let names = |files: &Files| files.keys().cloned().collect::<Vec<_>>();
            assert_eq!(names(left), names(right), "{what}");
            for (name, text) in left {
                assert_eq!(text, &right[name], "{what}: {name}");
            }
        }

        #[test]
        fn a_database_added_later_writes_what_new_writes_with_it() {
            let catalog = Catalog::read().expect("the catalog");
            for &transport in Transport::value_variants() {
                for &db in Db::value_variants() {
                    let what = format!("{}-{}", value_name(transport), value_name(db));
                    let added = Project::new(&format!("added-{what}"), transport, None);
                    added.apply(&additions(&catalog, &db.capability()));
                    let new = Project::new(&format!("new-{what}"), transport, Some(db));
                    same(&added.files(), &new.files(), &what);
                }
            }
        }

        /// Every pair of transports a project can carry both of, each added to a project made for
        /// the other, then a database and the first transport again.
        #[test]
        fn the_order_two_pieces_are_added_in_does_not_show() {
            let catalog = Catalog::read().expect("the catalog");
            let link = |transport: Transport| value_name(transport).starts_with("rpc-");
            let all = Transport::value_variants();
            for (index, &a) in all.iter().enumerate() {
                for &b in &all[index + 1..] {
                    if link(a) && link(b) {
                        continue;
                    }
                    let (a_id, b_id) = (value_name(a), value_name(b));
                    let what = format!("{a_id}+{b_id}");
                    let first = Project::new(&format!("first-{what}"), a, None);
                    first.apply(&additions(&catalog, &b_id));
                    first.apply(&additions(&catalog, "sqlx-postgres"));
                    let second = Project::new(&format!("second-{what}"), b, None);
                    second.apply(&additions(&catalog, "sqlx-postgres"));
                    second.apply(&additions(&catalog, &a_id));
                    let files = first.files();
                    same(&files, &second.files(), &what);
                    first.apply(&additions(&catalog, &a_id));
                    first.apply(&additions(&catalog, &b_id));
                    same(&first.files(), &files, &format!("{what}, added twice"));
                }
            }
        }

        /// What `generate feature` asks of the editor: a new module, its handler file, and the
        /// lines that reach them.
        fn feature() -> Vec<Edit> {
            let module = "use ulo::module;\n\nmod http;\n\n#[module(controllers = [http::UsersHttp])]\npub struct UsersModule;\n";
            let handler = "use ulo::{controller, handlers};\n\n#[controller]\npub struct UsersHttp;\n\n#[handlers]\nimpl UsersHttp {\n    #[ulo_http::get(\"/users\")]\n    fn list(&self) -> &'static str {\n        \"[]\"\n    }\n}\n";
            vec![
                Edit::Create { file: "src/users.rs".into(), content: module.into() },
                Edit::Create { file: "src/users/http.rs".into(), content: handler.into() },
                Edit::Mod { file: "src/main.rs".into(), name: "users".into() },
                Edit::Register {
                    module: ModuleAt::Root { main: "src/main.rs".into() },
                    statement: "m.import(crate::users::UsersModule);".into(),
                    before: Vec::new(),
                },
            ]
        }

        #[test]
        fn a_feature_is_added_to_a_project_of_every_template() {
            for &transport in Transport::value_variants() {
                for db in std::iter::once(None).chain(Db::value_variants().iter().copied().map(Some)) {
                    let project = Project::new(&format!("feature-{}-{db:?}", value_name(transport)), transport, db);
                    project.apply(&feature());
                    let files = project.files();
                    for (name, text) in &files {
                        if name.ends_with(".rs") {
                            syn::parse_file(text).unwrap_or_else(|error| panic!("{transport:?} {db:?} {name}: {error}"));
                        } else if name.ends_with(".toml") {
                            toml::from_str::<toml::Table>(text).unwrap_or_else(|error| panic!("{transport:?} {db:?} {name}: {error}"));
                        }
                    }
                    let main = &files["src/main.rs"];
                    assert!(main.contains("mod infra;\nmod users;\n"), "{main}");
                    let app = &files["src/app.rs"];
                    assert!(app.contains("GreetingsModule);\n        m.import(crate::users::UsersModule);\n    }"), "{app}");
                }
            }
        }

        /// Formats, tests and lints a project holding everything the editor can add to one, against the
        /// crates of this repository. It needs their third-party dependencies in cargo's cache,
        /// and builds into `CARGO_TARGET_DIR` when that is set:
        /// `cargo test -p ulo-cli --bin ulo -- --ignored composed_project_compiles`.
        #[test]
        #[ignore = "compiles a generated project, which takes minutes"]
        fn a_composed_project_compiles() {
            let catalog = Catalog::read().expect("the catalog");
            let project = Project::new("compiles", Transport::Http, None);
            project.apply(&additions(&catalog, "ws"));
            project.apply(&additions(&catalog, "grpc"));
            project.apply(&additions(&catalog, "rpc-tcp"));
            project.apply(&additions(&catalog, "sqlx-sqlite"));
            project.apply(&feature());

            let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("the repository");
            let mut manifest = project.files()["Cargo.toml"].clone();
            manifest.push_str("\n[workspace]\n\n[patch.crates-io]\n");
            for entry in fs::read_dir(repository.join("crates")).expect("the crates") {
                let path = entry.expect("an entry").path();
                if path.join("Cargo.toml").is_file() {
                    let name = path.file_name().expect("a name").to_string_lossy().into_owned();
                    manifest.push_str(&format!("{name} = {{ path = {:?} }}\n", path.display().to_string()));
                }
            }
            fs::write(project.0.join("Cargo.toml"), manifest).expect("patched");
            // The repository's lockfile holds versions already downloaded.
            fs::copy(repository.join("Cargo.lock"), project.0.join("Cargo.lock")).expect("a lockfile");
            for arguments in [
                &["fmt", "--check"][..],
                &["test", "--offline"],
                &["clippy", "--offline", "--all-targets", "--", "-D", "warnings"],
            ] {
                let status = std::process::Command::new(env!("CARGO"))
                    .args(arguments)
                    .current_dir(&project.0)
                    .status()
                    .expect("cargo runs");
                assert!(status.success(), "cargo {}", arguments.join(" "));
            }
        }
    }
}
