//! `ulo generate feature`: a feature folder under `src/` with its handlers for the transports the
//! project serves, and the lines that reach it, added through [`crate::editor`]. gRPC handlers
//! come with a `.proto`, which [`grpc`] holds.
//!
//! Every check comes before the first write, so a refused run leaves the project as it was.

use std::collections::BTreeSet;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use proc_macro2::{TokenStream, TokenTree};
use syn::spanned::Spanned;

use super::add;
use super::compose::{Capability, Catalog, VERSION};
use super::generate::{Names, check_identifier, names, pascal_case, snake_case};
use super::render;
use crate::editor::{self, Edit, ModuleAt, Staged, Table};

mod grpc;

/// Crates that serve HTTP inside another framework's server, so that `main` names no server.
pub(super) const HOSTS: [&str; 5] = ["ulo-http-axum", "ulo-http-actix", "ulo-http-poem", "ulo-http-rocket", "ulo-http-salvo"];

/// Type names the generated files already use, which an entity of the same name would hide.
const TAKEN: [&str; 26] = [
    "Arc", "Box", "Classify", "Clone", "Copy", "Created", "Debug", "Default", "Dep", "Deserialize", "Entries", "Err",
    "Json", "Mutex", "MutexGuard", "NoContent", "None", "Ok", "Option", "Path", "Payload", "PoisonError", "Result",
    "Serialize", "String", "Vec",
];

/// The modules a feature's own module declares. A feature of one of these names would hold a
/// module of its own name, which clippy refuses.
const PARTS: [&str; 7] = ["dto", "error", "grpc", "http", "rpc", "service", "ws"];

/// What the command line asks for.
#[derive(Clone, Debug, Default)]
pub(super) struct Options {
    pub(super) name: String,
    pub(super) http: bool,
    pub(super) rpc: bool,
    pub(super) ws: bool,
    pub(super) grpc: bool,
    pub(super) crud: bool,
    pub(super) entity: Option<String>,
    pub(super) no_edit: bool,
    pub(super) dry_run: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transport {
    Http,
    Rpc,
    Ws,
    Grpc,
}

impl Transport {
    fn file(self) -> &'static str {
        match self {
            Transport::Http => "http",
            Transport::Rpc => "rpc",
            Transport::Ws => "ws",
            Transport::Grpc => "grpc",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Transport::Http => "Http",
            Transport::Rpc => "Rpc",
            Transport::Ws => "Ws",
            Transport::Grpc => "Grpc",
        }
    }

    fn krate(self) -> &'static str {
        match self {
            Transport::Http => "ulo-http",
            Transport::Rpc => "ulo-rpc",
            Transport::Ws => "ulo-ws",
            Transport::Grpc => "ulo-grpc",
        }
    }

    fn template(self, crud: bool) -> &'static str {
        match (self, crud) {
            (Transport::Http, false) => include_str!("../templates/generate/feature/http.rs"),
            (Transport::Http, true) => include_str!("../templates/generate/feature/http_crud.rs"),
            (Transport::Rpc, false) => include_str!("../templates/generate/feature/rpc.rs"),
            (Transport::Rpc, true) => include_str!("../templates/generate/feature/rpc_crud.rs"),
            (Transport::Ws, false) => include_str!("../templates/generate/feature/ws.rs"),
            (Transport::Ws, true) => include_str!("../templates/generate/feature/ws_crud.rs"),
            (Transport::Grpc, false) => include_str!("../templates/generate/feature/grpc.rs"),
            (Transport::Grpc, true) => include_str!("../templates/generate/feature/grpc_crud.rs"),
        }
    }
}

/// Writes the feature into the project at `root` and returns what to print. `ask` is called with
/// a question when the entity's name cannot be told from the feature's, and answers `None` when
/// nobody is there to ask.
pub(super) fn run(root: &Path, options: &Options, ask: impl FnOnce(&str) -> Result<Option<String>>) -> Result<String> {
    if options.name.contains('/') {
        bail!("A feature's name is one word; `<feature>/<name>` is for `provider`, `controller`, `gateway` and `resolver`");
    }
    let names = names(&options.name)?;
    let snake = names.snake.as_str();
    let manifest_text = std::fs::read_to_string(root.join("Cargo.toml")).context("Failed to read Cargo.toml")?;
    let manifest: toml::Table = toml::from_str(&manifest_text).context("Cargo.toml does not parse")?;
    check_version(&manifest, options.no_edit)?;

    for taken in [format!("src/{snake}.rs"), format!("src/{snake}")] {
        if root.join(&taken).exists() {
            bail!("{taken} already exists; `ulo generate feature` writes a new feature only");
        }
    }
    let dependencies = dependency_names(&manifest, &["dependencies", "dev-dependencies", "build-dependencies"]);
    if dependencies.contains(snake) || ["std", "core", "alloc", "proc_macro", "test", "lib"].contains(&snake) {
        bail!("`mod {snake};` would hide the crate `{snake}`; choose another name");
    }

    if PARTS.contains(&snake) {
        bail!("`{snake}` is the name of a file inside a feature; choose another name");
    }

    let served = served(root, &dependency_names(&manifest, &["dependencies"]))?;
    let transports = chosen(root, options, &served, &dependencies)?;
    let entity = entity(options.entity.as_deref(), snake, ask)?;
    let serves_grpc = transports.contains(&Transport::Grpc);
    // In a `.proto` the entity is a message, beside the service and the requests.
    let message = grpc::message(&entity);
    // `Message` and `From` are written in `grpc.rs`, where the entity's type is imported.
    let in_proto = serves_grpc
        && (["Message", "From"].contains(&entity.as_str())
            || message == grpc::message(&names.pascal)
            || grpc::messages(options.crud).contains(&message.as_str()));
    let suffixed = ["Service", "Error", "Module", "Http", "Rpc", "Ws", "Grpc"];
    if in_proto || suffixed.iter().any(|part| entity == format!("{}{part}", names.pascal)) {
        bail!("`{entity}` is a name the generated files already use; pass `--entity` with another");
    }
    let proto = grpc::proto_file(snake);
    let mut script = None;
    if serves_grpc {
        grpc::package(snake)?;
        if grpc::messages(options.crud).contains(&names.pascal.as_str()) {
            bail!("`{}` is a message of the feature's own `.proto`, which its service would also be named; choose another name", names.pascal);
        }
        grpc::free(root, snake)?;
        script = Some(grpc::script(root, &manifest, &proto)?);
    }
    let mut files = files(&names, &entity, &transports, options.crud)?;
    if script == Some(grpc::Script::Absent) {
        files.push(("build.rs".to_owned(), super::compose::template("grpc/build.rs")?.to_owned()));
    }
    let package = manifest.get("package").and_then(toml::Value::as_table);
    let edition = package.and_then(|package| package.get("edition")).and_then(toml::Value::as_str).unwrap_or("2024");
    let files: Vec<(String, String)> = files
        .into_iter()
        .map(|(path, text)| match path.ends_with(".rs") {
            true => (path, formatted(root, edition, text)),
            false => (path, text),
        })
        .collect();

    let mut edits: Vec<Edit> =
        files.iter().map(|(file, content)| Edit::Create { file: file.clone(), content: content.clone() }).collect();
    let mut others = Vec::new();
    let pin = |name: &str| Edit::Dependency { table: Table::Dependencies, line: format!("{name} = \"={VERSION}\"") };
    let dependency = |line: &str| Edit::Dependency { table: Table::Dependencies, line: line.to_owned() };
    others.extend(transports.iter().map(|transport| pin(transport.krate())));
    others.push(dependency(r#"serde = { version = "1", features = ["derive"] }"#));
    if options.crud {
        others.push(dependency(r#"thiserror = "2""#));
    }
    if serves_grpc {
        others.push(Edit::Dependency { table: Table::BuildDependencies, line: format!("ulo-build = \"={VERSION}\"") });
    }
    let (crate_root, module) = placement(root, &manifest);
    others.push(Edit::Mod { file: crate_root, name: snake.to_owned(), public: false });
    others.push(Edit::Register {
        module,
        statement: format!("m.import(crate::{snake}::{}Module);", names.pascal),
        before: Vec::new(),
    });

    let mut staged = Staged::new(root);
    if !options.no_edit {
        edits.append(&mut others);
    }
    let missed = match &script {
        Some(grpc::Script::Misses { file, why }) => Some((file.as_str(), why.as_str())),
        _ => None,
    };
    let staging = staged.stage(&edits);
    let changes = match staging {
        Ok(changes) if options.no_edit || missed.is_none() => changes,
        staging => {
            let mut message = String::new();
            for (file, reason) in staging.err().into_iter().flat_map(|refusal| refusal.reasons) {
                message.push_str(&format!("{file}: {reason}\n"));
            }
            if let Some((file, why)) = missed {
                message.push_str(&format!("{file}: {why}\n"));
            }
            message.push_str("Nothing was written. `--no-edit` writes the feature's files and leaves these to you:\n");
            if let Some((file, _)) = missed {
                message.push_str(&grpc::by_hand(file, &proto));
            }
            let project = Staged::new(root);
            message.push_str(&by_hand(missing(&project, &edits).filter(|edit| !matches!(edit, Edit::Create { .. }))));
            if missed.is_some() {
                let others: Vec<String> = transports
                    .iter()
                    .filter(|transport| **transport != Transport::Grpc)
                    .map(|transport| format!("--{}", transport.file()))
                    .collect();
                if !others.is_empty() {
                    message.push_str(&format!("`{}` writes the feature without gRPC.\n", others.join(" ")));
                }
            }
            bail!(message.trim_end().to_owned());
        }
    };

    let width = changes.iter().map(|change| change.file.len()).max().unwrap_or(0) + 2;
    let mut report = format!("Entity: {entity}\n");
    for (edit, change) in edits.iter().zip(&changes).filter(|(_, change)| change.changed) {
        let what = match edit {
            Edit::Create { .. } => "new".to_owned(),
            Edit::Dependency { line, .. } => format!("+ {line}"),
            Edit::Mod { name, .. } => format!("+ mod {name};"),
            Edit::Register { statement, .. } => format!("+ {statement}"),
            other => format!("+ {}", other.by_hand().1),
        };
        report.push_str(&format!("  {:<width$}{what}\n", change.file));
    }
    if options.no_edit {
        report.push_str("\nAdd these by hand, without which the feature is not part of the application:\n");
        if let Some((file, why)) = missed {
            report.push_str(&format!("{file} {why}.\n"));
            report.push_str(&grpc::by_hand(file, &proto));
        }
        report.push_str(&by_hand(missing(&Staged::new(root), &others)));
    }
    if options.dry_run {
        report.push_str("\nNothing was written (--dry-run).");
        return Ok(report);
    }
    staged.commit()?;
    report.push_str(&format!("\nCreated the {snake} feature."));
    if root.ancestors().any(|dir| dir.join(".git").exists()) {
        report.push_str(" Review it with `git status` and `git diff`.");
    }
    Ok(report)
}

fn string_at<'a>(table: Option<&'a toml::Value>, key: &str) -> Option<&'a str> {
    table?.get(key)?.as_str()
}

/// The file that takes the feature's `mod` line, and the module that imports it. In a project with
/// a library, both are the library's unless `main.rs` declares the root module's tree itself.
pub(super) fn placement(root: &Path, manifest: &toml::Table) -> (String, ModuleAt) {
    let main = "src/main.rs".to_owned();
    let lib = manifest.get("lib");
    let lib_file = string_at(lib, "path").unwrap_or("src/lib.rs").to_owned();
    let in_main = (main.clone(), ModuleAt::Root { main: main.clone() });
    if !root.join(&lib_file).is_file() {
        return in_main;
    }
    let in_lib = (lib_file.clone(), ModuleAt::Root { main: lib_file.clone() });
    let Ok(text) = std::fs::read_to_string(root.join(&main)) else { return in_lib };
    let name = string_at(lib, "name").or_else(|| string_at(manifest.get("package"), "name")).unwrap_or_default();
    let library = name.replace('-', "_");
    match editor::root_module(&text) {
        Ok((module, path)) if path.first() == Some(&library) => {
            let below = path[1..].join("/");
            let file = match below.is_empty() {
                true => lib_file.clone(),
                false if root.join(format!("src/{below}/mod.rs")).is_file() => format!("src/{below}/mod.rs"),
                false => format!("src/{below}.rs"),
            };
            (lib_file, ModuleAt::Named { file, name: module })
        }
        Ok(_) => in_main,
        // `main` names no root: the library builds the application, unless `main` has modules.
        Err(_) if text.lines().any(|line| line.starts_with("mod ")) => in_main,
        Err(_) => in_lib,
    }
}

/// The edits the project does not already hold, one that cannot be placed among them.
pub(super) fn missing<'a>(
    project: &'a Staged,
    edits: impl IntoIterator<Item = &'a Edit> + 'a,
) -> impl Iterator<Item = &'a Edit> {
    edits.into_iter().filter(move |edit| {
        let alone = project.clone().stage(std::slice::from_ref(*edit));
        !matches!(alone, Ok(changes) if changes.iter().all(|change| !change.changed))
    })
}

/// The edits as lines under the file each goes in.
pub(super) fn by_hand<'a>(edits: impl Iterator<Item = &'a Edit>) -> String {
    let mut files: Vec<(String, String)> = Vec::new();
    for edit in edits {
        let (file, added) = edit.by_hand();
        let lines: String = added.lines().map(|line| format!("    {line}\n")).collect();
        match files.iter_mut().find(|(under, _)| *under == file) {
            Some((_, under)) => under.push_str(&lines),
            None => files.push((file, lines)),
        }
    }
    files.iter().map(|(file, lines)| format!("  {file}\n{lines}")).collect()
}

/// The templates name this CLI's version of the framework, so a project on another one is left
/// alone.
fn check_version(manifest: &toml::Table, no_edit: bool) -> Result<()> {
    let Some(ulo) = manifest.get("dependencies").and_then(|table| table.get("ulo")) else {
        bail!("Cargo.toml has no `ulo` dependency, so this is not a project `ulo generate feature` can write into");
    };
    let elsewhere = ["workspace", "path", "git"].iter().find(|key| ulo.get(key).is_some());
    if let Some(key) = elsewhere {
        if no_edit {
            return Ok(());
        }
        bail!(
            "This project takes `ulo` by `{key}`, so its version cannot be checked. `--no-edit` writes the feature's \
             files, for ulo {VERSION}, and prints the lines to add."
        );
    }
    let version = ulo.as_str().or_else(|| ulo.get("version").and_then(toml::Value::as_str)).unwrap_or_default();
    if version.trim_start_matches(['=', '^']).trim() != VERSION {
        let theirs = version.trim_start_matches(['=', '^']).trim();
        bail!(
            "This project uses ulo {theirs}; this CLI writes code for {VERSION}.\n  \
             cargo install ulo-cli --version {theirs}     to add to the project as it is"
        );
    }
    Ok(())
}

/// The crates `tables` of the manifest list, as the names code refers to them by.
pub(super) fn dependency_names(manifest: &toml::Table, tables: &[&str]) -> BTreeSet<String> {
    tables
        .iter()
        .filter_map(|table| manifest.get(*table).and_then(toml::Value::as_table))
        .flat_map(|table| table.keys().map(|name| name.replace('-', "_")))
        .collect()
}

#[derive(Debug, Default)]
pub(super) struct Served {
    pub(super) http: bool,
    pub(super) rpc: bool,
    pub(super) ws: bool,
    pub(super) grpc: bool,
}

/// What the project's code serves, outside its tests and its `src/bin` programs: a transport is served once its server type,
/// or `WsModule` for gateways on the HTTP port, is named anywhere under `src/`, however the
/// server is then handed over.
pub(super) fn served(root: &Path, dependencies: &BTreeSet<String>) -> Result<Served> {
    let mut code = Vec::new();
    let mut tests = Vec::new();
    let bin = root.join("src/bin");
    for path in sources(&root.join("src"))? {
        if path.starts_with(&bin) {
            continue;
        }
        let text = std::fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
        let text = text.trim_start_matches('\u{feff}');
        // A file that does not parse stops the build before anything generated is read.
        let Ok(file) = syn::parse_file(text) else { continue };
        for item in &file.items {
            if let syn::Item::Mod(module) = item
                && module.content.is_none()
                && editor::test_only(&module.attrs)
            {
                tests.push(children(&path).join(module.ident.to_string()));
            }
            if !editor::test_only(item_attributes(item))
                && let Some(tokens) = text.get(item.span().byte_range()).and_then(|item| item.parse::<TokenStream>().ok())
            {
                code.push((path.clone(), tokens));
            }
        }
    }
    // `#[cfg(test)] mod name;` stands in another file than the module it names.
    code.retain(|(path, _)| !tests.iter().any(|test| path.starts_with(test) || path.with_extension("") == *test));
    let named = |krate: &str, item: &str| code.iter().any(|(_, tokens)| names_item(tokens.clone(), krate, item));
    let hosted = HOSTS.iter().any(|host| dependencies.contains(&host.replace('-', "_")));
    let http = hosted || named("ulo_http_hyper", "Server");
    Ok(Served {
        http,
        rpc: named("ulo_rpc", "Server"),
        ws: http && named("ulo_ws", "WsModule"),
        grpc: named("ulo_grpc", "Server"),
    })
}

/// The directory `mod name;` in the file at `path` looks in.
fn children(path: &Path) -> PathBuf {
    match path.file_name().and_then(|name| name.to_str()) {
        Some("main.rs" | "lib.rs" | "mod.rs") => path.parent().unwrap_or(path).to_path_buf(),
        _ => path.with_extension(""),
    }
}

fn item_attributes(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        _ => &[],
    }
}

/// Every `.rs` file below `dir`.
pub(super) fn sources(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let entries = std::fs::read_dir(dir).with_context(|| format!("Failed to read {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            found.extend(sources(&path)?);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
    Ok(found)
}

/// Whether `tokens` hold `krate::item`, or `item` in a `krate::{..}` group.
pub(super) fn names_item(tokens: TokenStream, krate: &str, item: &str) -> bool {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    let colon = |tree: Option<&TokenTree>| matches!(tree, Some(TokenTree::Punct(punct)) if punct.as_char() == ':');
    let is_item = |tree: &TokenTree| matches!(tree, TokenTree::Ident(ident) if ident == item);
    trees.iter().enumerate().any(|(at, tree)| match tree {
        TokenTree::Ident(ident) if ident == krate && colon(trees.get(at + 1)) && colon(trees.get(at + 2)) => {
            match trees.get(at + 3) {
                Some(TokenTree::Group(group)) => group.stream().into_iter().any(|tree| is_item(&tree)),
                Some(tree) => is_item(tree),
                None => false,
            }
        }
        TokenTree::Group(group) => names_item(group.stream(), krate, item),
        _ => false,
    })
}

/// The transports to write handlers for: those named, or else every one the project serves. In the
/// order the catalog lists them, which is the order of the module's `controllers`.
fn chosen(root: &Path, options: &Options, served: &Served, dependencies: &BTreeSet<String>) -> Result<Vec<Transport>> {
    let asked = [
        (Transport::Http, options.http, served.http),
        (Transport::Ws, options.ws, served.ws),
        (Transport::Grpc, options.grpc, served.grpc),
        (Transport::Rpc, options.rpc, served.rpc),
    ];
    let named = asked.iter().any(|(_, named, _)| *named);
    let chosen: Vec<Transport> = asked
        .iter()
        .filter(|(_, asked, served)| if named { *asked } else { *served })
        .map(|(transport, ..)| *transport)
        .collect();
    if chosen.is_empty() {
        bail!(
            "This project serves no HTTP, gRPC, RPC or WebSocket. Name one with --http, --grpc, --rpc or --ws to see \
             what it needs."
        );
    }
    let missing: Vec<Transport> = asked
        .iter()
        .filter(|(_, asked, served)| *asked && !*served)
        .map(|(transport, ..)| *transport)
        .collect();
    if !missing.is_empty() && !options.no_edit {
        return Err(unserved(root, &missing, served, dependencies)?);
    }
    Ok(chosen)
}

/// The refusal for a transport no server of the project answers, with the command that adds one,
/// or the lines where the manifest already holds what it would add.
fn unserved(
    root: &Path,
    transports: &[Transport],
    served: &Served,
    dependencies: &BTreeSet<String>,
) -> Result<anyhow::Error> {
    let catalog = Catalog::read()?;
    let capability = |id: &str| -> Result<&Capability> {
        let found = catalog.closure(&[id.to_owned()])?.into_iter().find(|capability| capability.id == id);
        found.with_context(|| format!("catalog.toml has no capability `{id}`"))
    };
    let mut edits = Vec::new();
    let mut said = Vec::new();
    let mut wanted: Vec<&Capability> = Vec::new();
    for transport in transports {
        match transport {
            Transport::Http => {
                said.push("HTTP");
                wanted.push(capability("http")?);
            }
            Transport::Ws => {
                said.push("WebSocket gateway on the HTTP server's port");
                if !served.http && !transports.contains(&Transport::Http) {
                    wanted.push(capability("http")?);
                }
                wanted.push(capability("ws")?);
            }
            Transport::Grpc => {
                said.push("gRPC");
                wanted.push(capability("grpc")?);
            }
            Transport::Rpc => {
                said.push("RPC");
                // A link the manifest already names, as a client's does, or else TCP.
                let present = ["nats", "redis", "rabbitmq", "mqtt", "kafka", "udp"]
                    .into_iter()
                    .find(|link| dependencies.contains(&format!("ulo_rpc_{link}")));
                wanted.push(capability(&format!("rpc-{}", present.unwrap_or("tcp")))?);
            }
        }
    }
    let project = Staged::new(root);
    let held = add::present(&catalog, &project)?;
    let head = format!(
        "This project serves no {}, and an application does not start with handlers no server answers. Nothing was \
         written.",
        said.join(" and no ")
    );
    if wanted.iter().all(|capability| held.iter().all(|other| other.id != capability.id)) {
        let words: Vec<&str> = wanted
            .iter()
            // `ws` brings `http` with it.
            .filter(|capability| capability.id != "http" || !wanted.iter().any(|other| other.needs.contains(&capability.id)))
            .map(|capability| capability.word())
            .collect();
        let note = match transports.contains(&Transport::Rpc) {
            true => "\n`ulo add --list` names the other links.",
            false => "",
        };
        return Ok(anyhow::anyhow!("{head} Add it first:\n  ulo add {}{note}", words.join(" ")));
    }
    for capability in wanted {
        for name in &capability.crates {
            edits.push(Edit::Dependency { table: Table::Dependencies, line: format!("{name} = \"={VERSION}\"") });
        }
        for name in &capability.build {
            edits.push(Edit::Dependency { table: Table::BuildDependencies, line: format!("{name} = \"={VERSION}\"") });
        }
        if let (Some(server), Some(setting)) = (&capability.server, &capability.config) {
            edits.push(Edit::Config {
                file: "config/app.toml".into(),
                section: setting.path.clone(),
                key: setting.key.clone(),
                value: setting.value.clone(),
                before: Vec::new(),
            });
            edits.push(Edit::Settings {
                file: "src/infra.rs".into(),
                root: "AppConfig".into(),
                path: setting.path.split('.').map(str::to_owned).collect(),
                key: setting.key.clone(),
                before: Vec::new(),
            });
            edits.push(Edit::Server { file: "src/main.rs".into(), expr: server.clone(), before: Vec::new() });
        }
        for statement in &capability.infra {
            edits.push(Edit::Register {
                module: ModuleAt::Named { file: "src/infra.rs".into(), name: "Infra".into() },
                statement: statement.clone(),
                before: Vec::new(),
            });
        }
    }
    Ok(anyhow::anyhow!("{head} Add these first:\n{}", by_hand(missing(&project, &edits)).trim_end()))
}

/// `users` to `user`, where dropping the `s` is safe: not after `s`, `u`, `i` or `w`, and not from
/// `ies` or `ses`.
fn singular(snake: &str) -> Option<&str> {
    if ["ss", "us", "is", "ws", "ies", "ses"].iter().any(|ending| snake.ends_with(ending)) {
        return None;
    }
    snake.strip_suffix('s').filter(|stem| !stem.is_empty() && !stem.ends_with('_'))
}

/// The name of the type the feature holds, from `--entity`, the feature's name, or an answer.
fn entity(given: Option<&str>, snake: &str, ask: impl FnOnce(&str) -> Result<Option<String>>) -> Result<String> {
    let name = match (given, singular(snake)) {
        (Some(given), _) => given.to_owned(),
        (None, Some(stem)) => stem.to_owned(),
        (None, None) => {
            let question = format!("What is one of the `{snake}` called? (a type name, such as Invoice): ");
            ask(&question)?.with_context(|| {
                format!("Cannot tell what one of the `{snake}` is called; pass `--entity <Name>`")
            })?
        }
    };
    check_identifier(&name)?;
    let entity = pascal_case(&name);
    if !entity.starts_with(|c: char| c.is_ascii_alphabetic()) {
        bail!("'{name}' must have a letter before any digit");
    }
    if TAKEN.contains(&entity.as_str()) || entity == "Self" {
        bail!("`{entity}` is a name the generated files already use; pass `--entity` with another");
    }
    Ok(entity)
}

/// The feature's files, rendered.
fn files(names: &Names, entity: &str, transports: &[Transport], crud: bool) -> Result<Vec<(String, String)>> {
    let Names { pascal, snake, route, .. } = names;
    let words = snake_case(entity).replace('_', " ");
    // `Classify` is one trait, offered by every transport crate; the first the feature uses names it.
    let classify = [Transport::Http, Transport::Rpc, Transport::Ws, Transport::Grpc]
        .into_iter()
        .find(|transport| transports.contains(transport))
        .map_or("ulo_http", |transport| match transport {
            Transport::Http => "ulo_http",
            Transport::Rpc => "ulo_rpc",
            Transport::Ws => "ulo_ws",
            Transport::Grpc => "ulo_grpc",
        });
    let message = grpc::message(entity);
    let module = grpc::marker_module(pascal);
    let mut modules = vec!["mod dto;".to_owned(), "mod service;".to_owned()];
    if crud {
        modules.push("mod error;".to_owned());
    }
    modules.extend(transports.iter().map(|transport| format!("mod {};", transport.file())));
    modules.sort();
    let controllers: Vec<String> = transports
        .iter()
        .map(|transport| format!("{}::{pascal}{}", transport.file(), transport.suffix()))
        .collect();
    let modules = modules.join("\n");
    let controllers = controllers.join(",\n        ");
    let slots = [
        ("pascal", pascal.as_str()),
        ("snake", snake.as_str()),
        ("route", route.as_str()),
        ("entity", entity),
        ("words", words.as_str()),
        ("classify", classify),
        ("modules", modules.as_str()),
        ("controllers", controllers.as_str()),
        ("message", message.as_str()),
        ("module", module.as_str()),
    ];

    let mut templates = vec![
        (format!("src/{snake}.rs"), include_str!("../templates/generate/feature/module.rs")),
        (
            format!("src/{snake}/dto.rs"),
            match crud {
                true => include_str!("../templates/generate/feature/dto_crud.rs"),
                false => include_str!("../templates/generate/feature/dto.rs"),
            },
        ),
        (
            format!("src/{snake}/service.rs"),
            match crud {
                true => include_str!("../templates/generate/feature/service_crud.rs"),
                false => include_str!("../templates/generate/feature/service.rs"),
            },
        ),
    ];
    if crud {
        templates.push((format!("src/{snake}/error.rs"), include_str!("../templates/generate/feature/error.rs")));
    }
    for transport in transports {
        templates.push((format!("src/{snake}/{}.rs", transport.file()), transport.template(crud)));
    }
    if transports.contains(&Transport::Grpc) {
        let proto = match crud {
            true => include_str!("../templates/generate/feature/feature_crud.proto"),
            false => include_str!("../templates/generate/feature/feature.proto"),
        };
        templates.push((grpc::proto_file(snake), proto));
    }
    templates.into_iter().map(|(path, template)| Ok((path, render(template, &slots)?))).collect()
}

/// A new file as the project's `rustfmt` would leave it, since how a line breaks and how imports
/// sort depend on the names in it. As written when `rustfmt` cannot be run.
fn formatted(root: &Path, edition: &str, text: String) -> String {
    let run = || -> std::io::Result<Option<String>> {
        let mut child = Command::new("rustfmt")
            .args(["--edition", edition, "--emit", "stdout"])
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut input) = child.stdin.take() {
            input.write_all(text.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        let formatted = String::from_utf8(output.stdout).ok().filter(|text| output.status.success() && !text.is_empty());
        Ok(formatted)
    };
    run().ok().flatten().unwrap_or(text)
}

/// Asks on the terminal; `None` when there is none.
pub(super) fn ask_terminal(question: &str) -> Result<Option<String>> {
    let (stdin, stdout) = (std::io::stdin(), std::io::stdout());
    if !stdin.is_terminal() || !stdout.is_terminal() {
        return Ok(None);
    }
    print!("{question}");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    stdin.lock().read_line(&mut answer)?;
    Ok(Some(answer.trim().to_owned()).filter(|answer| !answer.is_empty()))
}

#[cfg(test)]
mod tests;
