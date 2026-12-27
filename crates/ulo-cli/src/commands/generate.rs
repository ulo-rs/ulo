//! `ulo generate`: a new file under the project's `src/`, from the templates under
//! `src/templates/generate/`, and the lines that declare and register it, printed for the user to
//! paste. No existing file is edited, except by `feature`, which [`super::feature`] holds.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use colored::Colorize;
use tokio::fs;
use tokio::io::AsyncWriteExt;

use super::{feature, is_keyword, render};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The arguments of `ulo generate`.
#[derive(clap::Args)]
pub struct GenerateArgs {
    /// What to generate
    #[arg(value_enum)]
    kind: Kind,

    /// The name, a Rust identifier in any case: `users`, `UserProfile`, `user_profile`; the
    /// single-file kinds but `module` also take `<feature>/<name>`
    name: String,

    /// The transport a controller serves; only `controller` takes it
    #[arg(long, value_enum)]
    transport: Option<ControllerTransport>,

    /// HTTP routes in the feature; only `feature` takes it and the flags below
    #[arg(long)]
    http: bool,

    /// RPC patterns in the feature
    #[arg(long)]
    rpc: bool,

    /// A WebSocket gateway in the feature
    #[arg(long)]
    ws: bool,

    /// gRPC methods in the feature, with their `proto/<name>.proto`
    #[arg(long)]
    grpc: bool,

    /// Create, read, update and delete over a list in memory
    #[arg(long)]
    crud: bool,

    /// The type name for one item: `User` for `users`
    #[arg(long)]
    entity: Option<String>,

    /// Write the feature's files and print the other lines instead of adding them
    #[arg(long)]
    no_edit: bool,

    /// Print what the feature would write and write nothing
    #[arg(long)]
    dry_run: bool,
}

/// What `ulo generate` writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Kind {
    /// A feature folder, `src/<name>.rs` and `src/<name>/`, added to the root module
    #[value(alias = "resource")]
    Feature,
    /// A module: `src/<name>.rs`
    Module,
    /// An injectable service: `src/<name>.rs`
    Provider,
    /// Handlers on a transport: `src/<name>_controller.rs`
    Controller,
    /// A WebSocket gateway: `src/<name>_gateway.rs`
    Gateway,
    /// A GraphQL root object: `src/<name>_resolver.rs`
    Resolver,
}

/// The transport a generated controller serves; `Http` when `--transport` is left off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ControllerTransport {
    /// HTTP routes, needing `ulo-http`
    Http,
    /// RPC patterns, needing `ulo-rpc`
    Rpc,
}

/// A name in the spellings the templates need.
pub(super) struct Names {
    pub(super) pascal: String,
    pub(super) snake: String,
    /// The snake name with `-` between its words, for an HTTP path.
    pub(super) route: String,
    /// The Pascal name with its first letter lowered, GraphQL's field spelling.
    field: String,
}

/// What `ulo generate` wrote, and what its author does next.
struct Generated {
    file_stem: String,
    template: &'static str,
    /// The crates the file needs beyond a `ulo new` project's, as `Cargo.toml` lines.
    requires: Vec<String>,
    /// The lines that register it, to paste into the module that serves it.
    registration: Vec<String>,
}

/// Runs `ulo generate` in the nearest project at or above the current directory. `feature` writes a
/// folder and adds it to the application; every other kind writes one file and prints what to add
/// by hand. Fails before writing anything when a flag does not apply to the kind, when the name is
/// no Rust identifier or is a keyword, when no project is found, or when the file exists.
pub async fn execute(args: GenerateArgs) -> Result<()> {
    if args.transport.is_some() && args.kind != Kind::Controller {
        bail!("`--transport` applies to `controller` alone; `feature` takes `--http`, `--rpc`, `--ws` and `--grpc`");
    }
    let flags = [
        ("--http", args.http),
        ("--rpc", args.rpc),
        ("--ws", args.ws),
        ("--grpc", args.grpc),
        ("--crud", args.crud),
        ("--entity", args.entity.is_some()),
        ("--no-edit", args.no_edit),
        ("--dry-run", args.dry_run),
    ];
    if args.kind != Kind::Feature
        && let Some((flag, _)) = flags.iter().find(|(_, given)| *given)
    {
        bail!("`{flag}` applies to `feature` alone");
    }

    let here = std::env::current_dir().context("Failed to read the current directory")?;
    let Some(root) = project_root(&here) else {
        bail!("No project found: neither this directory nor any above it holds a `Cargo.toml` beside a `src` directory");
    };
    if args.kind == Kind::Feature {
        let options = feature::Options {
            name: args.name,
            http: args.http,
            rpc: args.rpc,
            ws: args.ws,
            grpc: args.grpc,
            crud: args.crud,
            entity: args.entity,
            no_edit: args.no_edit,
            dry_run: args.dry_run,
        };
        println!("{}", feature::run(&root, &options, feature::ask_terminal)?);
        return Ok(());
    }
    single(&root, &here, args.kind, args.transport, &args.name).await
}

/// Writes one file of `kind`, under `src/` or, for `<feature>/<name>`, under the feature's folder.
async fn single(root: &Path, here: &Path, kind: Kind, transport: Option<ControllerTransport>, name: &str) -> Result<()> {
    let (folder, name) = match name.split_once('/') {
        Some((folder, name)) => (Some(folder), name),
        None => (None, name),
    };
    let names = names(name)?;
    let mut generated = generated(kind, transport, &names);
    let parent = match folder {
        Some(folder) => Some(in_feature(root, kind, folder, &names, &mut generated).await?),
        None => None,
    };
    if is_keyword(&generated.file_stem) {
        bail!("'{}' is a Rust keyword and cannot name a module", generated.file_stem);
    }
    let content = render(
        generated.template,
        &[
            ("pascal", names.pascal.as_str()),
            ("snake", names.snake.as_str()),
            ("route", names.route.as_str()),
            ("pattern", names.snake.as_str()),
            ("field", names.field.as_str()),
        ],
    )?;

    let directory = match &parent {
        Some(parent) => root.join("src").join(&parent.folder),
        None => root.join("src"),
    };
    fs::create_dir_all(&directory).await.with_context(|| format!("Failed to create {}", directory.display()))?;
    let path = directory.join(format!("{}.rs", generated.file_stem));
    if let Err(error) = write_new(&path, &content).await {
        // `module users` and `provider users` name one file.
        match folder.is_none() && kind != Kind::Module && path.exists() {
            true => bail!("{error}. To add it to the `{}` feature, name it `{}/<name>`", names.snake, names.snake),
            false => return Err(error),
        }
    }
    // A manifest that cannot be read leaves every line printed, as if the project had none.
    let manifest = fs::read_to_string(root.join("Cargo.toml")).await.unwrap_or_default();
    let requires: Vec<&String> = generated.requires.iter().filter(|line| !declares(&manifest, line)).collect();

    let shown = path.strip_prefix(here).unwrap_or(&path);
    println!("{}", format!("Created {}", shown.display()).green());
    match &parent {
        Some(parent) => println!("\nDeclare it in {}:\n    mod {};", parent.file, generated.file_stem),
        None => println!("\nDeclare it where the project's modules are, usually src/main.rs:\n    mod {};", generated.file_stem),
    }
    match &parent {
        Some(parent) => println!("\nRegister it in the module in {}:", parent.file),
        None => println!("\nRegister it in the module that serves it:"),
    }
    for line in &generated.registration {
        println!("    {line}");
    }
    if !requires.is_empty() {
        println!("\nIt needs these in Cargo.toml:");
        for line in requires {
            println!("    {line}");
        }
    }
    Ok(())
}

/// The feature a `<feature>/<name>` file goes into.
struct Parent {
    /// Its folder under `src/`.
    folder: String,
    /// The file that declares its module, from the project's root.
    file: String,
}

/// Finds the feature `folder` names and rewrites `generated` for a file inside it: the file takes
/// the bare name, and the registration is a path from the feature's module, as an entry of its
/// `#[module(..)]` lists when it is written that way.
async fn in_feature(root: &Path, kind: Kind, folder: &str, names: &Names, generated: &mut Generated) -> Result<Parent> {
    if kind == Kind::Module {
        bail!("A module is a feature of its own; name it without `/`, or use `ulo generate feature`");
    }
    let folder = self::names(folder)?.snake;
    if ["main", "lib"].contains(&folder.as_str()) {
        bail!("src/{folder}.rs is the crate's root, not a feature; name the file without `{folder}/`");
    }
    let found = [format!("src/{folder}.rs"), format!("src/{folder}/mod.rs")]
        .into_iter()
        .find(|file| root.join(file).is_file());
    let Some(file) = found else {
        bail!("There is no feature `{folder}`: src/{folder}.rs does not exist. `ulo generate module {folder}` writes it.");
    };
    let text = fs::read_to_string(root.join(&file)).await.with_context(|| format!("Failed to read {file}"))?;
    let snake = &names.snake;
    let item = match kind {
        Kind::Provider => names.pascal.clone(),
        Kind::Controller => format!("{}Controller", names.pascal),
        Kind::Gateway => format!("{}Gateway", names.pascal),
        Kind::Resolver => format!("{}Resolver", names.pascal),
        Kind::Module | Kind::Feature => unreachable!("neither goes in a feature's folder"),
    };
    let listed = text.contains("#[module");
    let line = match kind {
        Kind::Resolver => format!("// add {snake}::{item} to the query root's #[derive(MergedObject)]"),
        Kind::Provider if listed => format!("{snake}::{item}, in `providers` of #[module(..)]"),
        Kind::Provider => format!("m.provide::<{snake}::{item}>();"),
        _ if listed => format!("{snake}::{item}, in `controllers` of #[module(..)]"),
        _ => format!("m.controller::<{snake}::{item}>();"),
    };
    // The `WsModule` import a gateway needs is once per application, and not the feature's.
    let mut rest = generated.registration.split_off(1);
    if listed && kind == Kind::Gateway {
        rest = vec!["ulo_ws::WsModule::for_root(), in `imports` of #[module(..)], once per application".to_owned()];
    }
    generated.registration = [line].into_iter().chain(rest).collect();
    generated.file_stem = snake.clone();
    Ok(Parent { folder, file })
}

/// The nearest directory from `start` upward holding a `Cargo.toml` beside a `src` directory, which
/// is where `generate` writes however deep in the project it is run. A virtual workspace's root has
/// no `src`, so the search passes it rather than write beside the members.
pub(super) fn project_root(start: &Path) -> Option<PathBuf> {
    start.ancestors().find(|dir| dir.join("Cargo.toml").is_file() && dir.join("src").is_dir()).map(Path::to_path_buf)
}

/// Whether `manifest` already declares the crate a `Cargo.toml` line names, in any of the spellings
/// that declare one: `name = ..` or `name.workspace = true` under a dependencies table, or a
/// `[dependencies.name]` table of its own. A `[patch]` entry and a workspace's shared
/// `[workspace.dependencies]` do not make the member depend on it.
fn declares(manifest: &str, line: &str) -> bool {
    let Some(name) = line.split(|c: char| c.is_whitespace() || c == '=').next().filter(|name| !name.is_empty()) else {
        return false;
    };
    let mut in_dependencies = false;
    for text in manifest.lines().map(str::trim) {
        if let Some(header) = text.strip_prefix('[') {
            let table = header.trim_start_matches('[').trim_end_matches(']').trim();
            let own = !table.starts_with("workspace.");
            if own && table.ends_with(&format!("dependencies.{name}")) {
                return true;
            }
            in_dependencies = own && table.ends_with("dependencies");
        } else if in_dependencies {
            let key = text.strip_prefix(name).and_then(|rest| rest.chars().next());
            if matches!(key, Some(c) if c.is_whitespace() || c == '=' || c == '.') {
                return true;
            }
        }
    }
    false
}

/// The file's stem, template, requirements and registration for `kind`.
fn generated(kind: Kind, transport: Option<ControllerTransport>, names: &Names) -> Generated {
    let Names { pascal, snake, .. } = names;
    match kind {
        Kind::Feature => unreachable!("`feature` writes a folder of files"),
        Kind::Module => Generated {
            file_stem: snake.clone(),
            template: include_str!("../templates/generate/module.rs"),
            requires: Vec::new(),
            registration: vec![format!("m.import(crate::{snake}::{pascal}Module);")],
        },
        Kind::Provider => Generated {
            file_stem: snake.clone(),
            template: include_str!("../templates/generate/provider.rs"),
            requires: Vec::new(),
            registration: vec![format!("m.provide::<crate::{snake}::{pascal}>();")],
        },
        Kind::Controller => {
            let (template, requires) = match transport.unwrap_or(ControllerTransport::Http) {
                ControllerTransport::Http => {
                    (include_str!("../templates/generate/controller_http.rs"), format!("ulo-http = \"={VERSION}\""))
                }
                ControllerTransport::Rpc => {
                    (include_str!("../templates/generate/controller_rpc.rs"), format!("ulo-rpc = \"={VERSION}\""))
                }
            };
            Generated {
                file_stem: format!("{snake}_controller"),
                template,
                requires: vec![requires],
                registration: vec![format!("m.controller::<crate::{snake}_controller::{pascal}Controller>();")],
            }
        }
        Kind::Gateway => Generated {
            file_stem: format!("{snake}_gateway"),
            template: include_str!("../templates/generate/gateway.rs"),
            requires: vec![format!("ulo-ws = \"={VERSION}\"")],
            // A gateway on the HTTP server's port is reachable only once `WsModule` is imported,
            // which is once per application and not once per gateway.
            registration: vec![
                format!("m.controller::<crate::{snake}_gateway::{pascal}Gateway>();"),
                "m.import(ulo_ws::WsModule::for_root()); // once per application".to_owned(),
            ],
        },
        Kind::Resolver => Generated {
            file_stem: format!("{snake}_resolver"),
            template: include_str!("../templates/generate/resolver.rs"),
            requires: vec!["async-graphql = \"7\"".to_owned()],
            registration: vec![format!(
                "// add crate::{snake}_resolver::{pascal}Resolver to the query root's #[derive(MergedObject)]"
            )],
        },
    }
}

/// Writes `content` to `path`, which must not exist: `create_new` refuses an existing file
/// atomically, so a file that appears between a check and the write is not overwritten either.
async fn write_new(path: &Path, content: &str) -> Result<()> {
    let mut file = match fs::OpenOptions::new().write(true).create_new(true).open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            bail!("{} already exists; `ulo generate` does not overwrite", path.display())
        }
        Err(error) => return Err(error).with_context(|| format!("Failed to create {}", path.display())),
    };
    let written = async {
        file.write_all(content.as_bytes()).await?;
        file.flush().await
    }
    .await;
    if let Err(error) = written {
        // A half-written file would refuse the next attempt as existing.
        drop(file);
        let _ = fs::remove_file(path).await;
        return Err(error).with_context(|| format!("Failed to write {}", path.display()));
    }
    Ok(())
}

/// The spellings of `name`, once it is known to be a name a Rust item can carry.
pub(super) fn names(name: &str) -> Result<Names> {
    check_identifier(name)?;
    let snake = snake_case(name);
    let pascal = pascal_case(name);
    if !pascal.starts_with(|c: char| c.is_ascii_alphabetic()) {
        bail!("'{name}' must have a letter before any digit");
    }
    let route = snake.split('_').filter(|word| !word.is_empty()).collect::<Vec<_>>().join("-");
    let mut field = pascal.clone();
    field[..1].make_ascii_lowercase();
    Ok(Names { pascal, snake, route, field })
}

pub(super) fn check_identifier(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        bail!("The name cannot be empty");
    };
    if !(first.is_ascii_alphabetic() || first == '_') || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!("'{name}' is not an identifier: use letters, digits and '_', and do not start with a digit");
    }
    if !name.chars().any(|c| c.is_ascii_alphanumeric()) {
        bail!("'{name}' has no letter or digit in it");
    }
    if is_keyword(name) {
        bail!("'{name}' is a Rust keyword");
    }
    Ok(())
}

/// `UserProfile` and `user_profile` to `user_profile`, `HTTPServer` to `http_server`.
pub(super) fn snake_case(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut snake = String::with_capacity(name.len() + 4);
    for (at, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() && at > 0 {
            let previous = chars[at - 1];
            let word_starts = previous.is_ascii_lowercase() || previous.is_ascii_digit();
            let acronym_ends =
                previous.is_ascii_uppercase() && chars.get(at + 1).is_some_and(|next| next.is_ascii_lowercase());
            if word_starts || acronym_ends {
                snake.push('_');
            }
        }
        snake.push(c.to_ascii_lowercase());
    }
    snake
}

/// `user_profile` and `userProfile` to `UserProfile`; an acronym keeps its capitals.
pub(super) fn pascal_case(name: &str) -> String {
    name.split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{ControllerTransport, Kind, declares, generated, in_feature, names, project_root, single, snake_case, write_new};
    use crate::commands::render;

    /// A fresh directory under the system's, removed by the test that made it.
    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ulo-generate-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a directory");
        dir.canonicalize().expect("its real path")
    }

    fn project(dir: &Path) {
        std::fs::create_dir_all(dir.join("src/nested")).expect("src");
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"app\"\n").expect("a manifest");
    }

    #[test]
    fn the_root_is_found_from_a_directory_below_it() {
        let dir = scratch("root-below");
        project(&dir);
        assert_eq!(project_root(&dir.join("src/nested")), Some(dir.clone()));
        assert_eq!(project_root(&dir), Some(dir.clone()));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_workspace_root_without_src_is_passed_over() {
        let dir = scratch("root-workspace");
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"app\"]\n").expect("a manifest");
        project(&dir.join("app"));
        assert_eq!(project_root(&dir.join("app/src")), Some(dir.join("app")));
        assert_eq!(project_root(&dir), None, "the workspace's own root is no project");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn no_manifest_means_no_project() {
        let dir = scratch("root-none");
        std::fs::create_dir_all(dir.join("src")).expect("src");
        assert_eq!(project_root(&dir.join("src")), None);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_declared_crate_is_recognised_in_each_spelling() {
        let line = "ulo-http = \"=0.1.0\"";
        for manifest in [
            "[dependencies]\nulo-http = \"=0.1.0\"\n",
            "[dependencies]\nulo-http = { version = \"=0.1.0\" }\n",
            "[dependencies]\nulo-http.workspace = true\n",
            "[dependencies.ulo-http]\nversion = \"=0.1.0\"\n",
            "[dependencies]\n    ulo-http   = \"=0.1.0\"\n",
            "[dev-dependencies]\nulo-http = \"=0.1.0\"\n",
            "[target.'cfg(unix)'.dependencies]\nulo-http = \"=0.1.0\"\n",
        ] {
            assert!(declares(manifest, line), "not recognised in {manifest:?}");
        }
    }

    #[test]
    fn a_crate_sharing_a_prefix_a_name_value_or_a_patch_is_not_the_declared_one() {
        let line = "ulo-http = \"=0.1.0\"";
        for manifest in [
            "[dependencies]\nulo-http-hyper = \"=0.1.0\"\n",
            "[package]\nname = \"ulo-http\"\n",
            "[dependencies]\nulo = \"=0.1.0\"\n",
            "[patch.crates-io]\nulo-http = { path = \"../ulo-http\" }\n",
            "[workspace.dependencies]\nulo-http = \"=0.1.0\"\n",
            "[dependencies]\nulo = \"=0.1.0\"\n\n[features]\nulo-http = []\n",
            "",
        ] {
            assert!(!declares(manifest, line), "recognised in {manifest:?}");
        }
    }

    #[test]
    fn names_are_cased_for_each_place_they_appear() {
        let spelled = names("UserProfile").expect("a name");
        assert_eq!((spelled.pascal.as_str(), spelled.snake.as_str()), ("UserProfile", "user_profile"));
        assert_eq!((spelled.route.as_str(), spelled.field.as_str()), ("user-profile", "userProfile"));
        assert_eq!(snake_case("HTTPServer"), "http_server");
        assert_eq!(names("user_profile").expect("a name").pascal, "UserProfile");
    }

    #[test]
    fn a_name_that_is_not_an_identifier_is_refused() {
        for name in ["", "1abc", "a-b", "fn", "_", "9"] {
            assert!(names(name).is_err(), "{name:?} was accepted");
        }
    }

    #[test]
    fn every_kind_renders_with_no_slot_left() {
        let spelled = names("orders").expect("a name");
        let kinds = [
            (Kind::Module, None),
            (Kind::Provider, None),
            (Kind::Controller, Some(ControllerTransport::Http)),
            (Kind::Controller, Some(ControllerTransport::Rpc)),
            (Kind::Gateway, None),
            (Kind::Resolver, None),
        ];
        for (kind, transport) in kinds {
            let made = generated(kind, transport, &spelled);
            let content = render(
                made.template,
                &[
                    ("pascal", spelled.pascal.as_str()),
                    ("snake", spelled.snake.as_str()),
                    ("route", spelled.route.as_str()),
                    ("pattern", spelled.snake.as_str()),
                    ("field", spelled.field.as_str()),
                ],
            )
            .unwrap_or_else(|error| panic!("{kind:?}: {error}"));
            assert!(content.contains("Orders"), "{kind:?} wrote no name");
        }
    }

    #[tokio::test]
    async fn a_name_under_a_feature_is_written_into_its_folder() {
        let dir = scratch("feature-file");
        project(&dir);
        std::fs::write(dir.join("src/orders.rs"), "#[module]\nstruct OrdersModule;\n").expect("the feature");
        single(&dir, &dir, Kind::Gateway, None, "orders/live_prices").await.expect("written");
        let written = std::fs::read_to_string(dir.join("src/orders/live_prices.rs")).expect("the file");
        assert!(written.contains("pub struct LivePricesGateway;"), "{written}");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test]
    async fn the_lines_for_a_feature_s_file_fit_how_its_module_is_written() {
        let dir = scratch("feature-lines");
        project(&dir);
        for (source, expected) in [
            ("#[module(providers = [])]\nstruct M;\n", "pricing::Pricing, in `providers` of #[module(..)]"),
            ("impl Module for M {}\n", "m.provide::<pricing::Pricing>();"),
        ] {
            std::fs::write(dir.join("src/orders.rs"), source).expect("the feature");
            let spelled = names("pricing").expect("a name");
            let mut made = generated(Kind::Provider, None, &spelled);
            let parent = in_feature(&dir, Kind::Provider, "Orders", &spelled, &mut made).await.expect("a feature");
            assert_eq!((parent.file.as_str(), made.file_stem.as_str()), ("src/orders.rs", "pricing"));
            assert_eq!(made.registration, [expected]);
        }
        std::fs::write(dir.join("src/orders.rs"), "#[module]\nstruct M;\n").expect("the feature");
        let spelled = names("live").expect("a name");
        let mut made = generated(Kind::Gateway, None, &spelled);
        in_feature(&dir, Kind::Gateway, "orders", &spelled, &mut made).await.expect("a feature");
        assert_eq!(
            made.registration,
            [
                "live::LiveGateway, in `controllers` of #[module(..)]",
                "ulo_ws::WsModule::for_root(), in `imports` of #[module(..)], once per application",
            ]
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test]
    async fn a_file_needs_its_feature_and_a_module_takes_none() {
        let dir = scratch("feature-missing");
        project(&dir);
        let error = single(&dir, &dir, Kind::Provider, None, "orders/pricing").await.expect_err("no feature");
        assert!(error.to_string().contains("src/orders.rs does not exist"), "{error}");
        std::fs::write(dir.join("src/orders.rs"), "").expect("the feature");
        let error = single(&dir, &dir, Kind::Module, None, "orders/pricing").await.expect_err("a module");
        assert!(error.to_string().contains("without `/`"), "{error}");
        assert!(!dir.join("src/orders").exists());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test]
    async fn a_name_a_module_holds_points_to_the_feature_s_folder() {
        let dir = scratch("feature-hint");
        project(&dir);
        single(&dir, &dir, Kind::Module, None, "users").await.expect("the module");
        assert!(dir.join("src/users.rs").is_file());
        let error = single(&dir, &dir, Kind::Provider, None, "users").await.expect_err("the same file");
        assert!(error.to_string().contains("`users/<name>`"), "{error}");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test]
    async fn an_existing_file_is_not_overwritten() {
        let dir = scratch("overwrite");
        let path = dir.join("x.rs");
        write_new(&path, "first").await.expect("a new file");
        let error = write_new(&path, "second").await.expect_err("an existing file");
        assert!(error.to_string().contains("does not overwrite"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).expect("the file"), "first");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
