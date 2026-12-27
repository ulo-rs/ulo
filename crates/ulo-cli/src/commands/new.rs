//! `ulo new`: a project laid out in feature folders, holding the capabilities it is asked for, and
//! placed in the Cargo workspace it is created under.
//!
//! The project starts as the templates under `src/templates/new/` render it for the first server it
//! asks for, and every other capability is added to that by [`compose::additions`], through the
//! editor. It is composed in memory first, so a template slot left unfilled or a line with nowhere
//! to go fails before anything is written. `execute` then creates the directory, writes the files,
//! and edits the ancestor workspace's manifest last.
//!
//! With nothing named and a terminal, the words are asked for first, and the write is confirmed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::ValueEnum;
use colored::Colorize;
use tokio::fs;

use super::ask;
use super::compose::{self, Capability, Catalog, Setting, pin};
use super::workspace::{self, Placement};
use super::{is_keyword, render};
use crate::editor::Staged;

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

    /// What the project has: `http`, `ws`, `grpc`, `graphql`, a messaging link such as `nats`, a
    /// client of one such as `nats-client`, a database such as `postgres`, `mongodb` or
    /// `redis-store`. With nothing named it is asked for in a terminal, and is `http` without one
    what: Vec<String>,

    /// A transport the project serves, the same as naming it
    #[arg(long, value_enum)]
    transport: Option<Transport>,

    /// A database layer, named `<module>-<backend>` or by its client alone: `sqlx-postgres`,
    /// `diesel-sqlite`, `mongodb`
    #[arg(long, value_enum)]
    db: Option<Db>,

    /// Print what would be written, every line of it, and write nothing
    #[arg(long)]
    dry_run: bool,

    /// Ask nothing: with nothing named the project is `http`
    #[arg(long)]
    yes: bool,
}

/// The transport `--transport` names.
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
}

impl Plan {
    fn file(&self, path: &str) -> &str {
        self.files.iter().find(|(name, _)| name == path).map_or("", |(_, text)| text.as_str())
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

    /// The project holding the capabilities `ids`, which are in the catalog's order.
    pub(super) fn compose(catalog: &Catalog, name: &str, ids: &[String]) -> Result<Plan> {
        let chosen = catalog.closure(ids)?;
        compose::exclusions(&chosen)?;
        let server = chosen
            .iter()
            .find(|capability| capability.server.is_some())
            .with_context(|| format!("catalog.toml gives `{}` no server", ids.join("`, `")))?;
        let base = Plan::base(catalog, name, server, ids.contains(&server.id))?;
        let mut staged = Staged::over(base.files);
        for id in ids.iter().filter(|id| **id != server.id) {
            staged.stage(&compose::additions(catalog, id)?).map_err(|refusal| anyhow!("`{id}` could not be added: {refusal}"))?;
        }
        Ok(Plan { files: staged.into_files().collect() })
    }

    /// The templates rendered for one server, with its sample when `sample`.
    fn base(catalog: &Catalog, name: &str, server: &Capability, sample: bool) -> Result<Plan> {
        let (Some(expr), Some(listens)) = (&server.server, &server.config) else {
            bail!("catalog.toml gives `{}` no server with a setting", server.id);
        };
        let crates: BTreeSet<&str> =
            catalog.every_project.iter().chain(&server.crates).chain(&server.also).map(String::as_str).collect();
        let build: BTreeSet<&str> = server.build.iter().map(String::as_str).collect();

        let mut dependencies: Vec<String> = THIRD_PARTY.iter().map(|line| (*line).to_owned()).collect();
        dependencies.extend(server.third_party.iter().cloned());
        dependencies.extend(crates.iter().map(|name| pin(name, &[])));
        dependencies.sort();
        let sections = match build.is_empty() {
            true => String::new(),
            false => {
                let lines: Vec<String> = build.iter().map(|name| pin(name, &[])).collect();
                format!("\n[build-dependencies]\n{}\n", lines.join("\n"))
            }
        };
        let rust_version = catalog.rust_version(crates.iter().chain(&build).copied());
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
        let config = render(
            include_str!("../templates/new/config.toml"),
            &[("path", listens.path.as_str()), ("key", &listens.key), ("value", &listens.value)],
        )?;
        let main = render(include_str!("../templates/new/common/main.rs"), &[("server", expr.as_str())])?;
        let infra = [
            "m.import(ConfigModule::<AppConfig>::new(&self.config));",
            "m.reexport::<AppConfig>();",
        ];
        let infra = render(
            include_str!("../templates/new/common/infra.rs"),
            &[("settings", &settings_structs(listens)), ("register", &register_body(infra.into_iter()))],
        )?;
        let root = ["m.import(Infra::new(&self.config));"]
            .into_iter()
            .chain(server.root.iter().map(String::as_str))
            .chain(["m.import(crate::greetings::GreetingsModule);"]);
        let app = render(include_str!("../templates/new/common/app.rs"), &[("register", &register_body(root))])?;

        let sample = server.sample.as_ref().filter(|_| sample);
        let module = |file: &str| file.trim_end_matches(".rs").to_owned();
        let mut modules: Vec<String> = sample.iter().map(|sample| format!("mod {};", module(&sample.file))).collect();
        modules.push("mod service;".to_owned());
        // The order `rustfmt` gives `mod` lines.
        modules.sort();
        let controllers: String =
            sample.iter().map(|sample| format!("        {}::{},\n", module(&sample.file), sample.ty)).collect();
        let greetings = render(
            include_str!("../templates/new/common/greetings.rs"),
            &[("modules", &modules.join("\n")), ("controllers", &controllers)],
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
        if let Some(sample) = sample {
            let content = compose::template(&format!("greetings/{}", sample.file))?;
            files.push((format!("src/greetings/{}", sample.file), content.to_owned()));
        }
        for extra in &server.files {
            let content = render(compose::template(&extra.template)?, &[("version", compose::VERSION)])?;
            files.push((extra.path.clone(), content));
        }
        Ok(Plan { files })
    }

    /// The Rust version the manifest declares.
    fn rust_version(&self) -> &str {
        self.file("Cargo.toml")
            .lines()
            .find_map(|line| line.strip_prefix("rust-version = "))
            .map_or("", |version| version.trim_matches('"'))
    }

    /// The names of the crates the manifest lists, which the project's own name may not equal.
    fn dependencies(&self) -> Vec<String> {
        let manifest: toml::Table = toml::from_str(self.file("Cargo.toml")).unwrap_or_default();
        ["dependencies", "build-dependencies", "dev-dependencies"]
            .iter()
            .filter_map(|table| manifest.get(*table)?.as_table())
            .flat_map(|table| table.keys().cloned())
            .collect()
    }
}

/// The capabilities the command line asks for, in the catalog's order, and what was added to them
/// that it did not name.
fn asked(catalog: &Catalog, args: &NewArgs) -> Result<(Vec<String>, Vec<String>)> {
    let mut words = args.what.clone();
    words.extend(args.transport.map(value_name));
    words.extend(args.db.map(Db::capability));
    let ids = catalog.resolve(&words)?;
    let mut added = Vec::new();
    let name = &args.project_name;
    if catalog.named(&name.to_ascii_lowercase()).is_some() {
        added.push(format!("`{name}` is this project's name; what it holds is named after it."));
    }
    let mut words = ids.clone();
    // A feature needs handlers some server answers, and a database or a client has none.
    let answers = ids.iter().any(|id| catalog.named(id).is_some_and(|capability| capability.sample.is_some()));
    if !answers {
        words.push(compose::DEFAULT.to_owned());
        if !args.what.is_empty() {
            let answer = if ids.len() == 1 { "answers nothing by itself" } else { "answer nothing by themselves" };
            added.push(format!("`{}` {answer}, so `{}` was added.", ids.join("`, `"), compose::DEFAULT));
        }
    }
    for id in &ids {
        let needs = catalog.named(id).map(|capability| capability.needs.as_slice()).unwrap_or_default();
        for needed in needs.iter().filter(|needed| !words.contains(needed)) {
            added.push(format!("`{id}` needs `{needed}`, which was added."));
        }
    }
    Ok((catalog.resolve(&words)?, added))
}

/// What is told about a project: what it holds, what has to run before it, and what to type.
fn summary(catalog: &Catalog, name: &str, ids: &[String], added: &[String], plan: &Plan) -> Result<String> {
    Ok(holding(catalog, name, "uses", ids, added, plan)? + &instructions(catalog, name, ids, plan)?)
}

/// The crates each capability takes and the Rust version they need, then what was added that was
/// not named. `uses` is the verb, which a project not yet written words otherwise.
fn holding(catalog: &Catalog, name: &str, uses: &str, ids: &[String], added: &[String], plan: &Plan) -> Result<String> {
    let chosen = catalog.closure(ids)?;
    let dependencies = plan.dependencies();
    let ulo = dependencies.iter().filter(|name| *name == "ulo" || name.starts_with("ulo-")).count();
    let rust = plan.rust_version();
    let mut text = format!("{name} {uses} {ulo} ulo crates and needs Rust {rust}:\n");
    for capability in &chosen {
        let names: Vec<&str> =
            capability.crates.iter().chain(&capability.also).chain(&capability.build).map(String::as_str).collect();
        text += &format!("  {:<20} {}\n", capability.id, names.join(", "));
    }
    text += &format!("  {:<20} {}, serde, tracing-subscriber\n", "every project", catalog.every_project.join(", "));
    for line in added.iter().cloned().chain(compose::notes(&chosen)) {
        text += &format!("{line}\n");
    }
    Ok(text)
}

/// What has to run before the project, and what to type.
fn instructions(catalog: &Catalog, name: &str, ids: &[String], plan: &Plan) -> Result<String> {
    let chosen = catalog.closure(ids)?;
    let mut text = String::new();
    let mut running: Vec<(&str, &str)> = Vec::new();
    for found in chosen.iter().filter_map(|capability| capability.needs_running.as_ref()) {
        if running.iter().all(|(name, _)| *name != found.name) {
            running.push((&found.name, &found.start));
        }
    }
    if !running.is_empty() {
        text += "\nStart these first:\n";
        for (server, start) in running {
            text += &format!("  {server}\n    {start}\n");
        }
    }

    text += &format!("\nNext steps:\n  cd {name}\n  cargo test\n  cargo run\n");
    if plan.files.iter().any(|(path, _)| path == "src/greetings/http.rs") {
        text += "  curl http://127.0.0.1:3000/greetings/Ada\n";
    }
    if chosen.iter().any(|capability| capability.id == "graphql") {
        text += "  curl http://127.0.0.1:3000/graphql -H 'content-type: application/json' -d '{\"query\":\"{ greeting(name: \\\"Ada\\\") }\"}'\n";
    }
    text += "\nThe addresses it serves on and connects to are in config/app.toml.";
    for capability in &chosen {
        if let Some(client) = &capability.client {
            let what = if capability.settings_client() { "RPC" } else { "database" };
            text += &format!("\nInject the {what} client in a service as `{}: Dep<{}>`.", client.field, client.ty);
        }
    }
    Ok(text)
}

/// The version `rustc --version` printed in `output`, when it is older than `needed`.
pub(super) fn older_compiler(output: &str, needed: &str) -> Option<String> {
    let installed = output.split_whitespace().nth(1)?;
    (compose::version_number(installed) < compose::version_number(needed)).then(|| installed.to_owned())
}

/// Whether what the project holds is asked for: nothing on the command line says, and there is a
/// person to ask.
fn asks(args: &NewArgs, terminal: bool) -> bool {
    terminal && !args.yes && args.what.is_empty() && args.transport.is_none() && args.db.is_none()
}

/// The crates every project depends on, whatever it holds.
fn always_named(catalog: &Catalog) -> Vec<String> {
    let third_party = THIRD_PARTY.iter().chain([&DEV_DEPENDENCY]).filter_map(|line| line.split_whitespace().next());
    catalog.every_project.iter().cloned().chain(third_party.map(str::to_owned)).collect()
}

/// The words the answers name. Nothing chosen is the project nothing is named for, and is written
/// as the word for it, which unlike an empty command line asks nothing when typed again.
fn answered(catalog: &Catalog, name: &str, answers: &mut dyn ask::Answers) -> Result<Vec<String>> {
    let offered: Vec<&Capability> = catalog.capabilities.iter().collect();
    let mut words = ask::words(&offered, ask::Subject::New(name), answers)?;
    if words.is_empty() {
        words.push(compose::DEFAULT.to_owned());
    }
    Ok(words)
}

/// Writes the project into a new directory named after it, under the current directory. Fails
/// before writing anything when a word names no capability or several, when two capabilities
/// exclude each other, when the installed `rustc` is older than the project needs, when the name
/// holds anything but ASCII letters, digits, `-` and `_`, does not start with a letter, is a Rust
/// keyword, or names a crate the project depends on or a standard-library crate, or when the
/// directory exists; a failure while writing removes the directory. With `--dry-run` nothing is
/// written.
///
/// With nothing named and a terminal it asks what the project holds, shows that and asks whether
/// to create it. Esc, Ctrl-C or a no writes nothing and fails.
pub async fn execute(mut args: NewArgs) -> Result<()> {
    let catalog = Catalog::read()?;
    let mut terminal = None;
    if asks(&args, ask::terminal()) {
        // Before the questions, so that none is answered about a name that is refused.
        validate_project_name(&args.project_name, &always_named(&catalog))?;
        let answers = terminal.insert(ask::Terminal::open()?);
        args.what = answered(&catalog, &args.project_name, answers)?;
    }
    let again = terminal.as_ref().map(|_| format!("ulo new {} {}", args.project_name, args.what.join(" ")));
    let (ids, added) = asked(&catalog, &args)?;
    let name = args.project_name.as_str();
    let mut plan = Plan::compose(&catalog, name, &ids)?;
    validate_project_name(name, &plan.dependencies())?;
    let summary = summary(&catalog, name, &ids, &added, &plan)?;

    let needed = plan.rust_version().to_owned();
    // A missing `rustc` is left for cargo to report.
    let installed = std::process::Command::new("rustc").arg("--version").output().ok();
    let outdated = installed.and_then(|output| older_compiler(&String::from_utf8_lossy(&output.stdout), &needed));
    let outdated = outdated.map(|installed| {
        format!("The project needs Rust {needed} and `rustc` here is {installed}: run `rustup update`.")
    });

    let root = PathBuf::from(name);
    let absolute = std::env::current_dir().context("Failed to read the working directory")?.join(&root);
    let mut placement = workspace::place(&absolute);
    if matches!(placement, Placement::Standalone { .. }) {
        plan.make_standalone();
    }
    if args.dry_run {
        for (path, content) in &plan.files {
            println!("--- {name}/{path}\n{content}");
        }
        if let Placement::Member { manifest, member, .. } = &placement {
            println!("`{member}` would be added to the members of the workspace at {}.", manifest.display());
        }
        println!("\n{summary}");
        if let Some(outdated) = outdated {
            println!("{outdated}");
        }
        println!("\nNothing was written.");
        if let Some(again) = again {
            println!("Without the questions: {again}");
        }
        return Ok(());
    }
    if let Some(outdated) = outdated {
        let again = again.map(|again| format!("\nWithout the questions: {again}")).unwrap_or_default();
        bail!("{outdated} Nothing was written.{again}");
    }
    if let Some(answers) = &mut terminal {
        println!("\n{}", holding(&catalog, name, "will use", &ids, &added, &plan)?.trim_end());
        if let Placement::Member { manifest, member, .. } = &placement {
            println!("`{member}` will be added to the members of the workspace at {}.", manifest.display());
        }
        ask::confirm(answers, "Create it?")?;
    }

    // `create_dir` refuses an existing directory atomically, so a project is never written into
    // one that appeared after the check, and the cleanup below only ever removes what this made.
    fs::create_dir(&root).await.with_context(|| format!("Failed to create directory '{name}'"))?;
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
        if let Err(error) = fs::write(&manifest_path, plan.file("Cargo.toml")).await {
            let _ = fs::remove_dir_all(&root).await;
            return Err(error).with_context(|| format!("Failed to write {}", manifest_path.display()));
        }
        placement = Placement::Standalone { manifest: manifest.clone(), reason: error.to_string() };
    }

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
    let told = match &again {
        // The crates were shown before the confirmation.
        Some(again) => format!(
            "Created project '{name}'.\n{}\n\nNext time: {again}",
            instructions(&catalog, name, &ids, &plan)?
        ),
        None => format!("Created project '{name}'.\n\n{summary}"),
    };
    println!("\n{}", told.green());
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

    use super::{Db, NewArgs, Plan, Transport, always_named, answered, asked, asks, older_compiler, summary, validate_project_name, value_name};
    use crate::commands::compose::{self, Catalog};

    fn catalog() -> Catalog {
        Catalog::read().expect("the catalog")
    }

    fn words(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    fn arguments(what: &[&str], transport: Option<Transport>, db: Option<Db>) -> NewArgs {
        NewArgs { project_name: "demo".to_owned(), what: words(what), transport, db, dry_run: false, yes: false }
    }

    /// The project `ulo new demo <what>` writes.
    fn new(what: &[&str]) -> Plan {
        let catalog = catalog();
        let (ids, _) = asked(&catalog, &arguments(what, None, None)).unwrap_or_else(|error| panic!("{what:?}: {error}"));
        Plan::compose(&catalog, "demo", &ids).unwrap_or_else(|error| panic!("{what:?}: {error}"))
    }

    fn build(transport: Transport, db: Option<Db>) -> Plan {
        let catalog = catalog();
        let (ids, _) = asked(&catalog, &arguments(&[], Some(transport), db)).expect("the flags name capabilities");
        Plan::compose(&catalog, "demo", &ids).unwrap_or_else(|error| panic!("{transport:?} {db:?}: {error}"))
    }

    fn file<'a>(plan: &'a Plan, path: &str) -> &'a str {
        plan.files.iter().find(|(name, _)| name == path).map(|(_, text)| text.as_str()).unwrap_or_else(|| panic!("no {path}"))
    }

    fn refusal(what: &[&str]) -> String {
        let catalog = catalog();
        let composed = asked(&catalog, &arguments(what, None, None)).and_then(|(ids, _)| Plan::compose(&catalog, "demo", &ids));
        composed.err().unwrap_or_else(|| panic!("{what:?} was accepted")).to_string()
    }

    #[test]
    fn words_are_read_in_any_case_and_by_their_common_spellings() {
        let ids = catalog().resolve(&words(&["HTTP", "PostgreSQL", "Mongo", "WebSocket", "NATS"])).expect("ids");
        assert_eq!(ids, ["http", "ws", "rpc-nats", "sqlx-postgres", "mongodb"]);
    }

    #[test]
    fn a_project_named_for_a_capability_is_told_so() {
        let args = NewArgs {
            project_name: "http".to_owned(),
            what: words(&["postgres"]),
            transport: None,
            db: None,
            dry_run: true,
            yes: false,
        };
        let (_, added) = asked(&catalog(), &args).expect("asked");
        assert!(added.iter().any(|line| line.contains("is this project's name")), "{added:?}");
    }

    #[test]
    fn only_an_empty_command_line_on_a_terminal_is_asked_about() {
        let empty = || arguments(&[], None, None);
        assert!(asks(&empty(), true));
        assert!(asks(&NewArgs { dry_run: true, ..empty() }, true));
        assert!(!asks(&empty(), false));
        assert!(!asks(&NewArgs { yes: true, ..empty() }, true));
        assert!(!asks(&arguments(&["http"], None, None), true));
        assert!(!asks(&arguments(&[], Some(Transport::Ws), None), true));
        assert!(!asks(&arguments(&[], None, Some(Db::Mongodb)), true));
    }

    #[test]
    fn a_crate_every_project_depends_on_is_refused_as_a_name_before_the_questions() {
        let named = always_named(&catalog());
        for name in ["ulo", "ulo-config", "serde", "tracing-subscriber", "tokio"] {
            assert!(validate_project_name(name, &named).is_err(), "{name} is not among {named:?}");
        }
        validate_project_name("shop", &named).expect("a name");
    }

    #[test]
    fn taking_nothing_is_written_as_the_word_for_the_default() {
        use crate::commands::ask::tests::{Script, one, take};
        let mut script = Script::new([take(&[]), one("None")]);
        assert_eq!(answered(&catalog(), "shop", &mut script).expect("words"), ["http"]);
    }

    #[test]
    fn every_transport_is_written_with_its_server_and_sample_and_no_slot_left() {
        for &transport in Transport::value_variants() {
            let dbs = std::iter::once(None).chain(Db::value_variants().iter().copied().map(Some));
            for db in dbs {
                let plan = build(transport, db);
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
        let catalog = catalog();
        for &db in Db::value_variants() {
            let plan = build(Transport::Http, Some(db));
            let infra = file(&plan, "src/infra.rs");
            assert!(infra.contains("Module::") && infra.contains("::from_config("), "{db:?}: no store\n{infra}");
            let capability = catalog.named(&db.capability()).expect("a capability");
            let ty = &capability.client.as_ref().expect("a client").ty;
            assert!(infra.contains(&format!("m.reexport::<{ty}>();")), "{db:?}: `{ty}` is not re-exported\n{infra}");
        }
    }

    #[test]
    fn a_feature_holds_the_service_and_one_handler_per_transport() {
        let plan = build(Transport::Ws, None);
        let module = file(&plan, "src/greetings.rs");
        assert!(module.contains("mod service;\nmod ws;"), "{module}");
        assert!(module.contains("    controllers = [\n        ws::GreetingsWs,\n    ],"), "{module}");
        // `ws` needs `http`: its server and settings, and not its handler.
        assert!(!module.contains("http::"), "{module}");
        assert!(plan.files.iter().all(|(path, _)| path != "src/greetings/http.rs"));
        assert!(file(&plan, "config/app.toml").contains("[http]\naddress = "));
        assert!(file(&plan, "src/infra.rs").contains("m.import(ulo_ws::WsModule::for_root());"));
    }

    #[test]
    fn a_link_has_a_config_section_and_settings_of_its_own() {
        let plan = build(Transport::RpcNats, None);
        let config = file(&plan, "config/app.toml");
        assert!(config.contains("[rpc.nats]\nurl = "), "{config}");
        let infra = file(&plan, "src/infra.rs");
        for line in ["pub rpc: RpcConfig,", "pub nats: NatsConfig,", "pub url: String,"] {
            assert!(infra.contains(line), "no `{line}`\n{infra}");
        }
        assert!(file(&plan, "src/main.rs").contains("Nats::url(settings.rpc.nats.url)"));
    }

    #[test]
    fn a_client_is_bound_in_infra_over_a_section_beside_the_server_s() {
        let plan = new(&["nats", "nats-client"]);
        let config = file(&plan, "config/app.toml");
        assert!(config.contains("[rpc.nats]\nurl = ") && config.contains("[rpc.nats_client]\nurl = "), "{config}");
        let infra = file(&plan, "src/infra.rs");
        for line in [
            "pub nats_client: NatsClientConfig,",
            "pub struct NatsClientConfig {",
            "m.import(ulo_rpc::RpcClientModule::for_root(ulo_rpc_nats::Nats::url(",
            ".nats_client",
            "m.reexport::<ulo_rpc::RpcClient>();",
        ] {
            assert!(infra.contains(line), "no `{line}`\n{infra}");
        }
        assert_eq!(file(&plan, "src/main.rs").matches("ulo_rpc::Server::new(").count(), 1);
    }

    #[test]
    fn graphql_adds_a_schema_over_the_feature_and_serves_it_over_http() {
        let plan = new(&["graphql"]);
        assert!(file(&plan, "src/main.rs").contains("mod graphql;\nmod greetings;"));
        assert!(file(&plan, "src/greetings.rs").contains("pub mod graphql;\nmod service;"));
        assert!(file(&plan, "src/app.rs").contains(".engine_from(crate::graphql::ApiModule)"));
        assert!(file(&plan, "src/graphql.rs").contains("exports = [dyn Engine, reexport GreetingsService],"));
        file(&plan, "src/greetings/graphql.rs");
        assert!(file(&plan, "Cargo.toml").contains("\nasync-graphql = \"7\"\n"));
        assert!(plan.files.iter().all(|(path, _)| path != "src/greetings/http.rs"), "`graphql` needs `http`, not its sample");
    }

    #[test]
    fn a_word_that_could_mean_several_things_is_refused_with_the_choices() {
        let refused = refusal(&["http", "redis"]);
        for choice in ["redis-store", "rpc-redis", "redis-client", "ws-redis"] {
            assert!(refused.contains(choice), "{choice}:\n{refused}");
        }
        assert!(refusal(&["health"]).contains("grpc.health.v1"));
    }

    #[test]
    fn every_word_an_ambiguous_one_offers_is_taken_or_shown() {
        let catalog = catalog();
        for word in ["redis", "health"] {
            let refused = refusal(&[word]);
            for choice in refused.lines().skip(1).map(|line| line.split_whitespace().next().expect("a word")) {
                let resolved = catalog.resolve(&words(&[choice]));
                assert!(
                    resolved.as_ref().map_or_else(|error| error.to_string().contains("by hand"), |ids| ids.len() == 1),
                    "`{choice}`: {resolved:?}"
                );
            }
        }
    }

    #[test]
    fn an_unknown_word_is_refused_with_the_capabilities() {
        let refused = refusal(&["htpp", "nats"]);
        assert!(refused.contains("`htpp` is not in this CLI's catalog"), "{refused}");
        assert!(refused.contains("rpc-nats (nats)") && refused.contains("sqlx-postgres (postgres, postgresql)"), "{refused}");
    }

    #[test]
    fn a_crate_s_name_is_refused_with_the_capabilities_it_comes_with() {
        let refused = refusal(&["ulo-rpc-nats", "ulo-otel"]);
        assert!(refused.contains("`rpc-nats`, `rpc-nats-client`"), "{refused}");
        assert!(refused.contains("`ulo-otel` is a ulo crate with no capability") && !refused.contains("cargo add"), "{refused}");
    }

    #[test]
    fn a_by_hand_capability_is_refused_with_where_it_is_shown() {
        let refused = refusal(&["axum"]);
        assert!(refused.contains("/examples/21-http-in-axum"), "{refused}");
        assert!(!refused.contains("The capabilities are"), "{refused}");
    }

    #[test]
    fn a_second_sql_store_served_link_or_client_is_refused() {
        for (what, both) in [
            (["postgres", "diesel-sqlite"], "both SQL stores"),
            (["nats", "tcp"], "both RPC servers"),
            (["nats-client", "tcp-client"], "both RPC clients"),
        ] {
            let refused = refusal(&what);
            assert!(refused.contains(both), "{what:?}: {refused}");
        }
        new(&["nats", "tcp-client", "postgres", "mongodb", "redis-store"]);
    }

    #[test]
    fn http_is_added_to_what_answers_nothing_and_to_what_needs_it() {
        let catalog = catalog();
        let added = |what: &[&str]| asked(&catalog, &arguments(what, None, None)).expect("capabilities");
        let (ids, told) = added(&["postgres", "nats-client"]);
        assert_eq!(ids, ["http", "rpc-nats-client", "sqlx-postgres"]);
        assert!(told[0].contains("answer nothing by themselves"), "{told:?}");
        let (ids, told) = added(&["ws"]);
        assert_eq!(ids, ["ws"]);
        assert_eq!(told, ["`ws` needs `http`, which was added."]);
        assert!(added(&["nats"]).1.is_empty());
        assert_eq!(added(&["nats"]).0, ["rpc-nats"]);
        assert_eq!(added(&[]), (words(&["http"]), Vec::new()));
        let (ids, told) = asked(&catalog, &arguments(&[], None, Some(Db::Redis))).expect("a store");
        assert_eq!((ids, told), (words(&["http", "redis-store"]), Vec::new()));
    }

    #[test]
    fn the_flags_name_what_the_words_name() {
        let same = |flags: NewArgs, what: &[&str]| {
            let catalog = catalog();
            let (from_flags, _) = asked(&catalog, &flags).expect("capabilities");
            let (from_words, _) = asked(&catalog, &arguments(what, None, None)).expect("capabilities");
            assert_eq!(from_flags, from_words, "{what:?}");
        };
        for &transport in Transport::value_variants() {
            same(arguments(&[], Some(transport), None), &[&value_name(transport)]);
        }
        for &db in Db::value_variants() {
            same(arguments(&[], Some(Transport::Grpc), Some(db)), &["grpc", &db.capability()]);
        }
    }

    #[test]
    fn the_rust_version_is_the_highest_a_dependency_needs() {
        for (what, rust) in
            [(&["http"][..], "1.88"), (&["diesel-sqlite"], "1.89"), (&["graphql"], "1.89"), (&["graphql", "sqlite"], "1.94")]
        {
            let plan = new(what);
            let manifest = file(&plan, "Cargo.toml");
            assert!(manifest.contains(&format!("rust-version = \"{rust}\"")), "{what:?}:\n{manifest}");
        }
    }

    #[test]
    fn a_compiler_older_than_the_project_needs_is_named() {
        let printed = "rustc 1.93.1 (01f6ddf75 2026-02-11)\n";
        assert_eq!(older_compiler(printed, "1.94").as_deref(), Some("1.93.1"));
        assert_eq!(older_compiler(printed, "1.93"), None);
        assert_eq!(older_compiler("rustc 1.100.0-nightly (abc 2026-01-01)", "1.94"), None);
        assert_eq!(older_compiler("", "1.94"), None);
    }

    #[test]
    fn the_summary_says_what_to_start_and_what_to_type() {
        let catalog = catalog();
        let (ids, added) = asked(&catalog, &arguments(&["postgres", "nats", "redis-client", "graphql"], None, None)).expect("ids");
        let plan = Plan::compose(&catalog, "shop", &ids).expect("a plan");
        let text = summary(&catalog, "shop", &ids, &added, &plan).expect("a summary");
        for part in [
            "needs Rust 1.94",
            "rpc-nats             ulo-rpc, ulo-rpc-nats",
            "docker run --rm -p 4222:4222 nats:2",
            "docker run --rm -p 6379:6379 redis:7",
            "POSTGRES_DB=app postgres:17",
            "`rpc: Dep<ulo_rpc::RpcClient>`",
            "`pool: Dep<ulo_db_sqlx::sqlx::PgPool>`",
            "Inject the RPC client",
            "Inject the database client",
            "curl http://127.0.0.1:3000/graphql",
            "  cd shop\n",
        ] {
            assert!(text.contains(part), "no `{part}`\n{text}");
        }
        assert!(!text.contains("/greetings/Ada"), "no HTTP sample was written:\n{text}");
        // One line for a server two capabilities need.
        assert_eq!(text.matches("nats:2").count(), 1);
        let count = plan.dependencies().iter().filter(|name| *name == "ulo" || name.starts_with("ulo-")).count();
        assert!(text.starts_with(&format!("shop uses {count} ulo crates")), "{text}");
    }

    #[test]
    fn a_nats_url_beside_a_second_crypto_provider_is_noted() {
        let catalog = catalog();
        let note = |what: &[&str]| {
            let ids = catalog.resolve(&words(what)).expect("ids");
            compose::notes(&catalog.closure(&ids).expect("closure")).join("\n")
        };
        assert!(note(&["nats", "mongodb"]).contains("install_default"));
        assert!(note(&["nats-client", "mqtt"]).contains("install_default"));
        assert!(!note(&["nats", "postgres"]).contains("install_default"));
        assert!(!note(&["mqtt", "mongodb"]).contains("install_default"));
        assert!(note(&["kafka"]).contains("a C toolchain and `make`"));
    }

    #[test]
    fn the_manifest_pins_the_framework_exactly_and_names_the_package() {
        let plan = new(&[]);
        let manifest = file(&plan, "Cargo.toml");
        assert!(manifest.contains("name = \"demo\""), "{manifest}");
        let pin = format!("ulo = \"={}\"", env!("CARGO_PKG_VERSION"));
        assert!(manifest.contains(&pin), "{manifest}");
    }

    /// `main` reaches tokio through `ulo-runtime-tokio`; only the `#[tokio::test]` tests name it.
    #[test]
    fn tokio_is_a_dev_dependency_alone() {
        for &transport in Transport::value_variants() {
            let plan = build(transport, None);
            let manifest = file(&plan, "Cargo.toml");
            let (built, dev) = manifest.split_once("[dev-dependencies]").expect("a dev-dependencies table");
            assert!(!built.lines().any(|line| line.starts_with("tokio ")), "{transport:?}: tokio outside [dev-dependencies]:\n{manifest}");
            assert!(dev.lines().any(|line| line.starts_with("tokio ")), "{transport:?}: no tokio in [dev-dependencies]:\n{manifest}");
            assert!(plan.dependencies().iter().any(|name| name == "tokio"), "{transport:?}: a project named `tokio` is not refused");
        }
    }

    #[test]
    fn the_logger_shows_info_when_rust_log_is_unset() {
        let plan = new(&[]);
        let main = file(&plan, "src/main.rs");
        assert!(main.contains("EnvFilter::new(\"info\")"), "the default filter is not info:\n{main}");
        assert!(!main.contains("fmt::init();"), "`fmt::init()` hides the \"listening\" line:\n{main}");
    }

    #[test]
    fn a_grpc_project_writes_the_proto_and_build_script() {
        for what in [&["grpc"][..], &["http", "grpc"]] {
            let plan = new(what);
            file(&plan, "proto/greetings.proto");
            file(&plan, "build.rs");
            assert!(file(&plan, "Cargo.toml").contains("[build-dependencies]\nulo-build = "));
        }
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

        use super::super::Plan;
        use super::{Db, Transport, arguments, asked, catalog, words};
        use crate::commands::compose::{Catalog, additions, exclusions};
        use crate::editor::{Edit, ModuleAt, Staged};

        type Files = BTreeMap<String, String>;

        /// The files of `ulo new demo <what>`.
        fn files(what: &[&str]) -> Files {
            super::new(what).files.into_iter().collect()
        }

        /// `project` with the capability `id` added to it.
        fn add(catalog: &Catalog, project: &Files, id: &str) -> Files {
            let mut staged = Staged::over(project.clone());
            staged.stage(&additions(catalog, id).expect("a capability")).unwrap_or_else(|refusal| panic!("{id}: {refusal}"));
            let mut files = project.clone();
            files.extend(staged.into_files());
            files
        }

        fn same(left: &Files, right: &Files, what: &str) {
            let names = |files: &Files| files.keys().cloned().collect::<Vec<_>>();
            assert_eq!(names(left), names(right), "{what}");
            for (name, text) in left {
                assert_eq!(text, &right[name], "{what}: {name}");
            }
        }

        /// Whether one project can hold every capability of `ids`.
        fn composable(catalog: &Catalog, ids: &[&str]) -> bool {
            exclusions(&catalog.closure(&words(ids)).expect("a closure")).is_ok()
        }

        fn ids(catalog: &Catalog) -> Vec<&str> {
            catalog.capabilities.iter().map(|capability| capability.id.as_str()).collect()
        }

        fn parses(files: &Files, what: &str) {
            for (name, text) in files {
                if name.ends_with(".rs") {
                    syn::parse_file(text).unwrap_or_else(|error| panic!("{what} {name}: {error}\n{text}"));
                } else if name.ends_with(".toml") {
                    toml::from_str::<toml::Table>(text).unwrap_or_else(|error| panic!("{what} {name}: {error}\n{text}"));
                }
            }
            for name in ["src/main.rs", "src/greetings.rs"] {
                let mods: Vec<&str> =
                    files[name].lines().filter(|line| line.starts_with("mod ") || line.starts_with("pub mod ")).collect();
                let mut sorted = mods.clone();
                sorted.sort_by_key(|line| line.trim_start_matches("pub ").to_owned());
                sorted.dedup();
                assert_eq!(mods, sorted, "{what} {name}");
            }
            let infra = &files["src/infra.rs"];
            let fields: Vec<(&str, &str)> = infra
                .split("\npub struct ")
                .skip(1)
                .flat_map(|item| {
                    let name = item.split(' ').next().expect("a name");
                    let body = item.split("\n}").next().expect("a body");
                    body.lines().filter_map(move |line| Some((name, line.trim().strip_prefix("pub ")?.split(':').next()?)))
                })
                .collect();
            let mut once = fields.clone();
            once.sort();
            once.dedup();
            assert_eq!(fields.len(), once.len(), "{what}: a setting is declared twice\n{infra}");
        }

        /// `ulo new p a b` is `ulo new p a` with `b` added, for every pair a project can hold. A
        /// first capability that answers nothing brings `http` and its sample, which the second
        /// then finds there.
        #[test]
        fn a_project_of_two_is_a_project_of_one_with_the_other_added() {
            let catalog = catalog();
            for a in ids(&catalog) {
                let (first, _) = asked(&catalog, &arguments(&[a], None, None)).expect("a capability");
                let first: Vec<&str> = first.iter().map(String::as_str).collect();
                let one = files(&[a]);
                for b in ids(&catalog) {
                    let both: Vec<&str> = first.iter().copied().chain([b]).collect();
                    if a == b || !composable(&catalog, &both) {
                        continue;
                    }
                    let what = format!("{a}+{b}");
                    let added = add(&catalog, &one, b);
                    same(&added, &files(&both), &what);
                    parses(&added, &what);
                }
            }
        }

        /// The summary prints one field per client, and a service may declare all of them.
        #[test]
        fn two_clients_of_a_project_have_fields_of_their_own() {
            let catalog = catalog();
            let clients: Vec<_> =
                catalog.capabilities.iter().filter_map(|capability| Some((capability.id.as_str(), capability.client.as_ref()?))).collect();
            for (index, (a, left)) in clients.iter().enumerate() {
                for (b, right) in &clients[index + 1..] {
                    assert!(!composable(&catalog, &[a, b]) || left.field != right.field, "`{a}` and `{b}` share a field");
                }
            }
        }

        /// The order two capabilities are added to a project in does not show in it, and adding one
        /// again changes nothing.
        #[test]
        fn the_order_two_pieces_are_added_in_does_not_show() {
            let catalog = catalog();
            let base = files(&["http"]);
            let ids = ids(&catalog);
            for (index, &a) in ids.iter().enumerate() {
                for &b in &ids[index + 1..] {
                    if !composable(&catalog, &[a, b]) {
                        continue;
                    }
                    let what = format!("{a}+{b}");
                    let first = add(&catalog, &add(&catalog, &base, a), b);
                    let second = add(&catalog, &add(&catalog, &base, b), a);
                    same(&first, &second, &what);
                    same(&add(&catalog, &add(&catalog, &first, a), b), &first, &format!("{what}, added twice"));
                }
            }
        }

        #[test]
        fn the_order_the_words_are_named_in_does_not_show() {
            let named = ["http", "ws", "grpc", "graphql", "nats", "tcp-client", "postgres", "mongodb", "redis-store"];
            let written = files(&named);
            parses(&written, "everything");
            let mut reversed = named;
            reversed.reverse();
            same(&files(&reversed), &written, "reversed");
            let mut rotated = named;
            rotated.rotate_left(4);
            same(&files(&rotated), &written, "rotated");

            // And added one at a time, last first.
            let catalog = catalog();
            let added = reversed.iter().fold(files(&["http"]), |project, word| {
                add(&catalog, &project, &catalog.named(word).expect("a capability").id)
            });
            same(&added, &written, "added one at a time");
        }

        /// What `generate feature` asks of the editor: a new module, its handler file, and the
        /// lines that reach them.
        fn feature() -> Vec<Edit> {
            let module = "use ulo::module;\n\nmod http;\n\n#[module(controllers = [http::UsersHttp])]\npub struct UsersModule;\n";
            let handler = "use ulo::{controller, handlers};\n\n#[controller]\npub struct UsersHttp;\n\n#[handlers]\nimpl UsersHttp {\n    #[ulo_http::get(\"/users\")]\n    fn list(&self) -> &'static str {\n        \"[]\"\n    }\n}\n";
            vec![
                Edit::Create { file: "src/users.rs".into(), content: module.into() },
                Edit::Create { file: "src/users/http.rs".into(), content: handler.into() },
                Edit::Mod { file: "src/main.rs".into(), name: "users".into(), public: false },
                Edit::Register {
                    module: ModuleAt::Root { main: "src/main.rs".into() },
                    statement: "m.import(crate::users::UsersModule);".into(),
                    before: Vec::new(),
                },
            ]
        }

        /// A generated project on disk, removed when dropped.
        struct Project(PathBuf);

        impl Project {
            fn new(label: &str, plan: Plan) -> Project {
                let root = std::env::temp_dir().join(format!("ulo-cli-composed-{}-{label}", std::process::id()));
                let _ = fs::remove_dir_all(&root);
                for (path, text) in plan.files {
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

            fn read(&self, file: &str) -> String {
                fs::read_to_string(self.0.join(file)).expect("a file")
            }
        }

        impl Drop for Project {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn a_feature_is_added_to_a_project_of_every_template() {
            for &transport in <Transport as clap::ValueEnum>::value_variants() {
                for db in std::iter::once(None).chain(<Db as clap::ValueEnum>::value_variants().iter().copied().map(Some)) {
                    let project = Project::new(&format!("feature-{transport:?}-{db:?}"), super::build(transport, db));
                    project.apply(&feature());
                    for name in ["src/main.rs", "src/app.rs", "src/users.rs", "src/users/http.rs"] {
                        let text = project.read(name);
                        syn::parse_file(&text).unwrap_or_else(|error| panic!("{transport:?} {db:?} {name}: {error}"));
                    }
                    let main = project.read("src/main.rs");
                    assert!(main.contains("mod infra;\nmod users;\n"), "{main}");
                    let app = project.read("src/app.rs");
                    assert!(app.contains("GreetingsModule);\n        m.import(crate::users::UsersModule);\n    }"), "{app}");
                }
            }
        }

        /// Formats, tests and lints a project holding every capability one can, and a feature,
        /// against the crates of this repository. It needs their third-party dependencies in cargo's
        /// cache, and builds into `CARGO_TARGET_DIR` when that is set:
        /// `cargo test -p ulo-cli --bin ulo -- --ignored composed_project_compiles`.
        #[test]
        #[ignore = "compiles a generated project, which takes minutes"]
        fn a_composed_project_compiles() {
            let what = ["http", "ws", "grpc", "graphql", "tcp", "tcp-client", "sqlite", "mongodb", "redis-store"];
            let project = Project::new("compiles", super::new(&what));
            project.apply(&feature());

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
