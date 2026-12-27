//! `ulo add`: capabilities added to a project laid out as `ulo new` lays one out, through
//! [`crate::editor`].
//!
//! What a capability adds is [`compose::parts`]. The plumbing of one run is staged as one group,
//! all or nothing. The handler of each capability's sample is a group of its own, written only
//! while the sample feature is as `ulo new` left it; a group left out does not fail the run. A
//! capability the manifest already holds is not staged again.
//!
//! In a terminal the plan is shown and confirmed before it is written, and with nothing named the
//! words are asked for first.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use proc_macro2::TokenStream;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use super::ask;
use super::compose::{self, Capability, Catalog, Layout, Parts, VERSION};
use super::feature::{self, HOSTS};
use super::generate::project_root;
use super::new::older_compiler;
use crate::editor::{self, Change, Edit, ModuleAt, Staged};

/// The arguments of `ulo add`.
#[derive(clap::Args)]
pub struct AddArgs {
    /// What to add, in the words `ulo new` takes: `ws`, `grpc`, `graphql`, `nats`, `nats-client`,
    /// `postgres`, `redis-store`, .. Left out in a terminal, it is asked for
    // Required wherever nothing can ask, which `main` holds: it depends on the terminal.
    what: Vec<String>,

    /// Print every capability and add nothing
    #[arg(long)]
    list: bool,

    /// Print what would change and write nothing
    #[arg(long)]
    dry_run: bool,

    /// Ask nothing before writing
    #[arg(long)]
    yes: bool,
}

impl AddArgs {
    /// Whether what is added is asked for: nothing on the command line says, and `--yes` does not
    /// say to ask nothing. The caller holds the other condition, a terminal.
    pub(crate) fn asks(&self) -> bool {
        self.what.is_empty() && !self.list && !self.yes
    }
}

/// Adds to the nearest project at or above the current directory. Exits with a failure, having
/// written nothing, when a word names no capability, when the project takes another version of
/// the framework, when two capabilities exclude each other, or when a line of the plumbing has
/// nowhere to go.
///
/// In a terminal, without `--yes`, it shows the changes and asks before writing them. Esc, Ctrl-C
/// or a no writes nothing and fails.
pub async fn execute(args: AddArgs) -> Result<()> {
    let catalog = Catalog::read()?;
    if args.list {
        println!("{}", catalog.listing());
        return Ok(());
    }
    let here = std::env::current_dir().context("Failed to read the current directory")?;
    let Some(root) = project_root(&here) else {
        bail!("No project found: neither this directory nor any above it holds a `Cargo.toml` beside a `src` directory");
    };
    let interactive = !args.yes && ask::terminal();
    let mut words = args.what.clone();
    // `main` lets an empty list through only where there is a terminal to ask on.
    if words.is_empty() && interactive {
        let Some(chosen) = answered(&root, &catalog, &mut ask::Terminal::open()?)? else {
            println!("Everything `ulo add` asks about is already added.");
            return Ok(());
        };
        words = chosen;
    }
    let again = args.what.is_empty().then(|| format!("ulo add {}", words.join(" ")));

    let mut shown = false;
    let told = {
        let mut approve = interactive.then(|| {
            let shown = &mut shown;
            move |plan: &str| {
                println!("{plan}");
                *shown = true;
                ask::confirm(&mut ask::Terminal::open()?, "Apply?")
            }
        });
        let approve = approve.as_mut().map(|approve| approve as &mut Approve<'_>);
        run(&root, &catalog, &words, args.dry_run, approve)
    };
    let told = match (told, &again) {
        (Ok(told), _) => told,
        // Refused before the changes were shown, so the answers are not lost with the run.
        (Err(error), Some(again)) if !shown => bail!("{error:#}\nWithout the questions: {again}"),
        (Err(error), _) => return Err(error),
    };
    println!("{told}");
    if let Some(again) = again {
        println!("{}: {again}", if args.dry_run || !shown { "Without the questions" } else { "Next time" });
    }
    Ok(())
}

/// Shown the changes before they are written; an error leaves them unwritten.
type Approve<'a> = dyn FnMut(&str) -> Result<()> + 'a;

/// The words for what a person chooses to add to the project at `root`, out of what it can still
/// take; `None` when there is nothing to choose.
fn answered(root: &Path, catalog: &Catalog, answers: &mut dyn ask::Answers) -> Result<Option<Vec<String>>> {
    // What `run` would refuse the project for, before the questions and not after them.
    editable(root)?;
    let held = present(catalog, &Staged::new(root))?;
    let offered = offered(catalog, &held);
    if offered.is_empty() {
        return Ok(None);
    }
    let words = ask::words(&offered, ask::Subject::Existing, answers)?;
    if words.is_empty() {
        bail!("Nothing was chosen, so nothing was written.");
    }
    Ok(Some(words))
}

/// The capabilities a project holding `held` can take: those it does not hold, and that need
/// nothing it cannot hold beside what it has.
fn offered<'a>(catalog: &'a Catalog, held: &[&Capability]) -> Vec<&'a Capability> {
    let taken: BTreeSet<&str> = held.iter().flat_map(|capability| capability.excludes()).map(String::as_str).collect();
    catalog
        .capabilities
        .iter()
        .filter(|capability| held.iter().all(|other| other.id != capability.id))
        .filter(|capability| capability.excludes().iter().all(|tag| !taken.contains(tag.as_str())))
        .collect()
}

/// The project's manifest, when `ulo add` writes into the project at `root`, and the key it takes
/// `ulo` by when that gives no version.
fn editable(root: &Path) -> Result<(toml::Table, Option<&'static str>)> {
    let text = std::fs::read_to_string(root.join("Cargo.toml")).context("Failed to read Cargo.toml")?;
    let manifest: toml::Table = toml::from_str(&text).context("Cargo.toml does not parse")?;
    let elsewhere = framework(&manifest)?;
    if dependencies(&manifest).contains_key("ulo-runtime-smol") {
        bail!(
            "This project runs on smol, and `ulo add` writes tokio projects only. Nothing was written. \
             https://github.com/ulo-rs/ulo/tree/master/examples/22-http-on-smol shows a smol application."
        );
    }
    Ok((manifest, elsewhere))
}

/// Adds `words` to the project at `root` and returns what to print. Where there is something to
/// write, `approve` is given the changes first, and what is returned then leaves them out.
fn run(root: &Path, catalog: &Catalog, words: &[String], dry_run: bool, approve: Option<&mut Approve<'_>>) -> Result<String> {
    let ids = catalog.resolve(words)?;
    let (manifest, elsewhere) = editable(root)?;

    let (crate_root, module) = feature::placement(root, &manifest);
    let serving = serving(root, &crate_root);
    let layout = Layout { crate_root, root: module, serving };
    let base = Staged::new(root);
    let mut staged = Staged::new(root);
    let outcome = plan(catalog, &mut staged, &layout, &ids)?;
    unserved(root, catalog, &manifest, &layout, &ids, &outcome.held)?;

    if outcome.edits.iter().all(|(_, change)| !change.changed) && outcome.skipped.is_empty() {
        let lines: Vec<String> = ids.iter().map(|id| format!("`{id}` is already added.")).collect();
        return Ok(format!("{}\nNothing to change.", lines.join("\n")));
    }
    if let Some(key) = elsewhere {
        bail!(
            "This project takes `ulo` by `{key}`, so its version cannot be checked. Nothing was written. These are \
             the lines for ulo {VERSION}:\n{}",
            feature::by_hand(feature::missing(&base, outcome.edits.iter().map(|(edit, _)| edit))).trim_end()
        );
    }
    let mut reasons = written_out(root, &base, &staged)?;
    let script = manifest.get("package").and_then(|package| package.get("build"));
    let runs = script.is_none_or(|script| script.as_bool() == Some(true) || script.as_str() == Some("build.rs"));
    if !runs && outcome.edits.iter().any(|(_, change)| change.changed && change.file == "build.rs") {
        reasons.push(("Cargo.toml".to_owned(), "`package.build` keeps cargo from running a new `build.rs`".to_owned()));
    }
    let needed = outcome.added.iter().flat_map(|c| c.crates.iter().chain(&c.also).chain(&c.build)).map(String::as_str);
    let needed = catalog.rust_version(needed);
    if inherits_rust_version(&manifest) && !needed.is_empty() {
        reasons.extend(workspace_too_old(root, &manifest, &needed));
    }
    if !reasons.is_empty() {
        return Err(refused(&base, &reasons, outcome.edits.iter().map(|(edit, _)| edit)));
    }
    staged.check()?;

    // A missing `rustc` is left for cargo to report.
    let installed = std::process::Command::new("rustc").arg("--version").current_dir(root).output().ok();
    let outdated = installed
        .filter(|_| !needed.is_empty())
        .and_then(|output| older_compiler(&String::from_utf8_lossy(&output.stdout), &needed))
        .map(|installed| format!("The project needs Rust {needed} and `rustc` here is {installed}: run `rustup update`."));

    let mut report = report(catalog, &ids, &outcome);
    if dry_run {
        for (edit, change) in &outcome.edits {
            if let Edit::Create { file, content } = edit
                && change.changed
            {
                report.push_str(&format!("\n\n--- {file}\n{}", content.trim_end()));
            }
        }
        if let Some(outdated) = outdated {
            report.push_str(&format!("\n\n{outdated}"));
        }
        report.push_str("\n\nNothing was written (--dry-run).");
        return Ok(report);
    }
    if let Some(outdated) = outdated {
        bail!("{outdated} Nothing was written.");
    }
    let changed = outcome.edits.iter().any(|(_, change)| change.changed);
    if changed
        && let Some(approve) = approve
    {
        approve(&report)?;
        report = "Done.".to_owned();
    }
    staged.commit()?;
    if changed {
        report.push_str("\nRun `cargo check`: `ulo add` does not build what it edits.");
        if root.ancestors().any(|dir| dir.join(".git").exists()) {
            report.push_str("\nReview the changes with `git status` and `git diff`.");
        }
    }
    Ok(report)
}

/// Whether the manifest says `rust-version.workspace = true`, which leaves the version to the
/// workspace's manifest, one `ulo add` does not edit.
fn inherits_rust_version(manifest: &toml::Table) -> bool {
    let declared = manifest.get("package").and_then(|package| package.get("rust-version"));
    declared.and_then(|version| version.get("workspace")).and_then(toml::Value::as_bool) == Some(true)
}

/// Why the workspace's `rust-version` does not do for what needs `needed`; `None` when it does.
fn workspace_too_old(root: &Path, manifest: &toml::Table, needed: &str) -> Option<(String, String)> {
    // As cargo finds it: the one `package.workspace` names, or else the nearest manifest upward
    // with a `[workspace]` table.
    let named = manifest.get("package").and_then(|package| package.get("workspace")).and_then(toml::Value::as_str);
    let found = match named {
        Some(named) => Some(root.join(named).join("Cargo.toml")),
        None => root.ancestors().map(|dir| dir.join("Cargo.toml")).find(|file| {
            // One that does not parse ends cargo's search too.
            std::fs::read_to_string(file)
                .is_ok_and(|text| toml::from_str::<toml::Table>(&text).map_or(true, |table| table.contains_key("workspace")))
        }),
    };
    let Some(file) = found else {
        let reason = format!("takes `rust-version` from a workspace, and none was found; {needed} or higher is needed");
        return Some(("Cargo.toml".to_owned(), reason));
    };
    let declared = std::fs::read_to_string(&file)
        .ok()
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
        .and_then(|table| Some(table.get("workspace")?.get("package")?.get("rust-version")?.as_str()?.to_owned()));
    let reason = match declared {
        Some(version) if compose::version_number(&version) >= compose::version_number(needed) => return None,
        Some(version) => format!(
            "`[workspace.package] rust-version` is {version}, and what is added needs {needed}; raise it there, \
             which `ulo add` does not do"
        ),
        None => format!("`[workspace.package] rust-version` cannot be read, and what is added needs {needed} or higher"),
    };
    Some((file.display().to_string(), reason))
}

/// The refusal that gives `reasons` and lists the lines of `edits` the project does not hold.
fn refused<'a>(base: &'a Staged, reasons: &[(String, String)], edits: impl IntoIterator<Item = &'a Edit> + 'a) -> anyhow::Error {
    let mut message: String = reasons.iter().map(|(file, reason)| format!("{file}: {reason}\n")).collect();
    message.push_str("Nothing was written. Add these by hand:\n");
    message.push_str(&feature::by_hand(feature::missing(base, edits)));
    anyhow::anyhow!(message.trim_end().to_owned())
}

/// Refuses a capability whose crates are in the manifest and whose server or module no code under
/// `src/` names, as after `cargo add ulo-ws`. Nothing is added for one: the server may be in
/// another crate, and a second would take the same address.
fn unserved(
    root: &Path,
    catalog: &Catalog,
    manifest: &toml::Table,
    layout: &Layout,
    ids: &[String],
    held: &[&Capability],
) -> Result<()> {
    let named: Vec<&Capability> = held.iter().filter(|capability| ids.contains(&capability.id)).copied().collect();
    if named.is_empty() {
        return Ok(());
    }
    let served = feature::served(root, &feature::dependency_names(manifest, &["dependencies"]))?;
    let mut code = Vec::new();
    for path in feature::sources(&root.join("src"))? {
        code.push(std::fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?);
    }
    let base = Staged::new(root);
    for capability in named {
        let (what, found) = match capability.id.as_str() {
            "http" => ("ulo_http_hyper::Server".to_owned(), served.http),
            "ws" => ("ulo_ws::WsModule".to_owned(), served.ws),
            "grpc" => ("ulo_grpc::Server".to_owned(), served.grpc),
            "graphql" => ("ulo_graphql_http".to_owned(), code.iter().any(|text| text.contains("ulo_graphql_http"))),
            _ if capability.settings_client() => {
                ("ulo_rpc::RpcClientModule".to_owned(), code.iter().any(|text| text.contains("RpcClientModule")))
            }
            _ if capability.server.is_some() => ("ulo_rpc::Server".to_owned(), served.rpc),
            _ => {
                let krate = capability.crates.last().map(|name| name.replace('-', "_")).unwrap_or_default();
                let found = code.iter().any(|text| text.contains(&krate));
                (krate, found)
            }
        };
        if !found {
            let parts = compose::parts(catalog, capability, layout, false)?;
            let reason = format!("holds the crates of `{}`, and nothing under src/ names `{what}`", capability.id);
            return Err(refused(&base, &[("Cargo.toml".to_owned(), reason)], &parts.plumbing));
        }
    }
    Ok(())
}

/// The files outside `src/infra.rs` that write out, field by field, a settings struct the edits add
/// a field to. The editor looks for such a literal in the struct's own file.
fn written_out(root: &Path, base: &Staged, staged: &Staged) -> Result<Vec<(String, String)>> {
    let infra = "src/infra.rs";
    let fields = |project: &Staged| -> Result<BTreeMap<String, usize>> {
        let file = project.read(infra)?.and_then(|text| syn::parse_file(&text).ok());
        let structs = file.into_iter().flat_map(|file| file.items).filter_map(|item| match item {
            syn::Item::Struct(item) => Some((item.ident.to_string(), item.fields.len())),
            _ => None,
        });
        Ok(structs.collect())
    };
    let after = fields(staged)?;
    let grown: Vec<String> =
        fields(base)?.into_iter().filter(|(name, count)| after.get(name).is_some_and(|now| now > count)).map(|(name, _)| name).collect();
    if grown.is_empty() {
        return Ok(Vec::new());
    }
    let mut reasons = Vec::new();
    for dir in ["src", "tests"].map(|dir| root.join(dir)).into_iter().filter(|dir| dir.is_dir()) {
        for path in feature::sources(&dir)? {
            let file = path.strip_prefix(root).unwrap_or(&path).display().to_string();
            let text = std::fs::read_to_string(&path).with_context(|| format!("Failed to read {file}"))?;
            for name in grown.iter().filter(|name| editor::written_out(&text, name)) {
                reasons.push((file.clone(), format!("writes `{name}` out field by field, and a new field would break that")));
            }
        }
    }
    Ok(reasons)
}

/// Where a server goes: `src/main.rs`, or the library's root when only that hands servers to the
/// runtime. `src/main.rs` when neither does, which the editor then reports.
fn serving(root: &Path, crate_root: &str) -> String {
    let serves = |file: &str| {
        let probe = Edit::Server { file: file.to_owned(), expr: "Probe::new()".to_owned(), before: Vec::new() };
        Staged::new(root).stage(&[probe]).is_ok()
    };
    let main = "src/main.rs";
    let file = if !serves(main) && serves(crate_root) { crate_root } else { main };
    file.to_owned()
}

/// The key `ulo` is taken by when the manifest gives it no version. A version other than the
/// CLI's is refused: what would be written names this one.
fn framework(manifest: &toml::Table) -> Result<Option<&'static str>> {
    let Some(ulo) = manifest.get("dependencies").and_then(|table| table.get("ulo")) else {
        bail!("Cargo.toml has no `ulo` dependency, so this is not a project `ulo add` can write into");
    };
    if let Some(key) = ["workspace", "path", "git"].into_iter().find(|key| ulo.get(key).is_some()) {
        return Ok(Some(key));
    }
    let version = ulo.as_str().or_else(|| ulo.get("version").and_then(toml::Value::as_str)).unwrap_or_default();
    let theirs = version.trim_start_matches(['=', '^']).trim();
    if theirs != VERSION {
        bail!(
            "This project uses ulo {theirs}; this CLI writes code for {VERSION}. Nothing was written.\n  \
             cargo install ulo-cli --version {theirs}     to add to the project as it is"
        );
    }
    Ok(None)
}

/// The crates `[dependencies]` holds in every build, each with the features asked of it.
fn dependencies(manifest: &toml::Table) -> BTreeMap<String, BTreeSet<String>> {
    let Some(table) = manifest.get("dependencies").and_then(toml::Value::as_table) else { return BTreeMap::new() };
    table
        .iter()
        .filter(|(_, spec)| spec.get("optional").and_then(toml::Value::as_bool) != Some(true))
        .map(|(key, spec)| {
            let name = spec.get("package").and_then(toml::Value::as_str).unwrap_or(key);
            let features = spec.get("features").and_then(toml::Value::as_array);
            let features = features.into_iter().flatten().filter_map(|feature| Some(feature.as_str()?.to_owned()));
            (name.to_owned(), features.collect())
        })
        .collect()
}

/// The capabilities the project holds, by its manifest.
///
/// A link's server and its client take the same crates, so the two are told apart by the section of
/// `config/app.toml` and the client module `src/infra.rs` names: a link crate with neither of the
/// client's marks is a server's.
pub(super) fn present<'a>(catalog: &'a Catalog, project: &Staged) -> Result<Vec<&'a Capability>> {
    let parsed = |file: &str| -> Result<toml::Table> {
        let text = project.read(file)?.unwrap_or_default();
        toml::from_str(&text).with_context(|| format!("{file} does not parse"))
    };
    let dependencies = dependencies(&parsed("Cargo.toml")?);
    let config = parsed("config/app.toml")?;
    let infra = project.read("src/infra.rs")?.unwrap_or_default();

    let holds = |capability: &Capability| {
        capability
            .required()
            .all(|(name, features)| dependencies.get(name).is_some_and(|has| features.iter().all(|f| has.contains(f))))
    };
    let section = |capability: &Capability| {
        capability.config.as_ref().is_some_and(|setting| {
            let mut segments = setting.path.split('.');
            let first = segments.next().and_then(|segment| config.get(segment));
            segments.fold(first, |found, segment| found?.get(segment)).is_some()
        })
    };
    let client = |capability: &Capability| {
        let link = capability.crates.iter().find_map(|name| name.strip_prefix("ulo-rpc-"));
        let named = link.is_some_and(|link| infra.contains("RpcClientModule") && infra.contains(&format!("ulo_rpc_{link}::")));
        holds(capability) && (section(capability) || named)
    };

    Ok(catalog
        .capabilities
        .iter()
        .filter(|capability| match capability.id.as_str() {
            // HTTP inside another framework's server, and GraphQL over another engine, are served.
            "http" => holds(capability) || HOSTS.iter().any(|host| dependencies.contains_key(*host)),
            "graphql" => dependencies.contains_key("ulo-graphql-http"),
            _ if capability.settings_client() => client(capability),
            id if id.starts_with("rpc-") => {
                let twin = format!("{id}-client");
                let twin = catalog.capabilities.iter().find(|other| other.id == twin);
                holds(capability) && (section(capability) || !matches!(twin, Some(twin) if client(twin)))
            }
            _ => holds(capability),
        })
        .collect())
}

/// What one run does to a project.
struct Outcome<'a> {
    /// The capabilities the project did not hold.
    added: Vec<&'a Capability>,
    /// The ones it did.
    held: Vec<&'a Capability>,
    /// Every edit staged, with what it did.
    edits: Vec<(Edit, Change)>,
    /// Each sample handler left out, and why.
    skipped: Vec<(&'a Capability, String)>,
}

/// Stages what adding `ids` to the project is.
fn plan<'a>(catalog: &'a Catalog, staged: &mut Staged, layout: &Layout, ids: &[String]) -> Result<Outcome<'a>> {
    let held = present(catalog, staged)?;
    let has = |capability: &Capability| held.iter().any(|other| other.id == capability.id);
    let added: Vec<&Capability> = catalog.closure(ids)?.into_iter().filter(|capability| !has(capability)).collect();

    let mut taken: BTreeMap<&str, &str> = BTreeMap::new();
    for capability in &held {
        taken.extend(capability.excludes().iter().map(|tag| (tag.as_str(), capability.id.as_str())));
    }
    for capability in &added {
        for tag in capability.excludes() {
            if let Some(first) = taken.insert(tag, &capability.id) {
                bail!("{} Nothing was written.", compose::excluded(first, &capability.id, tag));
            }
        }
    }

    // The samples are decided before the plumbing, since a file of the plumbing may name one.
    let starter = starter(staged, layout)?;
    let mut trial = staged.clone();
    let mut sample_edits = Vec::new();
    let mut sampled = BTreeSet::new();
    let mut skipped = Vec::new();
    for capability in catalog.closure(ids)? {
        let Some(sample) = capability.sample.as_ref().filter(|_| ids.contains(&capability.id)) else { continue };
        // One held because another needs it, as `http` is beside `ws`, was added with no sample of
        // its own, and naming it asks for that.
        let needed = held.iter().any(|other| other.needs.contains(&capability.id));
        let file = format!("src/greetings/{}", sample.file);
        let written = staged.read(&file)?.is_some();
        if has(capability) && (!needed || written) {
            continue;
        }
        let parts = compose::parts(catalog, capability, layout, true)?;
        let result = match (&starter, written) {
            (Err(reason), _) => Err(reason.clone()),
            (Ok(()), true) => Err(format!("{file} already exists")),
            (Ok(()), false) => trial.stage(&parts.sample).map(drop).map_err(|refusal| {
                let (file, reason) = refusal.reasons.into_iter().next().unwrap_or_default();
                format!("{file}: {reason}")
            }),
        };
        match result {
            Ok(()) => {
                sampled.insert(capability.id.as_str());
                sample_edits.extend(parts.sample);
            }
            Err(reason) if !has(capability) => skipped.push((capability, reason)),
            Err(_) => {}
        }
    }

    let mut edits = Vec::new();
    for capability in &added {
        let Parts { plumbing, .. } = compose::parts(catalog, capability, layout, sampled.contains(capability.id.as_str()))?;
        edits.extend(plumbing);
    }
    // A module two capabilities share may be imported already under another spelling or with
    // settings, as `HealthModule::new().lag(..)` is, and a second import of it does not wire.
    let shared = |statement: &str| {
        catalog.capabilities.iter().filter(|capability| capability.root.iter().any(|line| line == statement)).count() > 1
    };
    let mut code = Vec::new();
    for file in staged.module_file(&layout.root).into_iter().chain(["src/infra.rs".to_owned()]) {
        code.extend(staged.read(&file)?.and_then(|text| text.parse::<TokenStream>().ok()));
    }
    edits.retain(|edit| {
        let Edit::Register { statement, .. } = edit else { return true };
        let path = statement.strip_prefix("m.import(").filter(|_| shared(statement));
        let mut segments = path.into_iter().flat_map(|path| path.split("::"));
        let (Some(krate), Some(module)) = (segments.next(), segments.next()) else { return true };
        !code.iter().any(|tokens| feature::names_item(tokens.clone(), krate, module))
    });
    let manifest = staged.read("Cargo.toml")?.and_then(|text| toml::from_str::<toml::Table>(&text).ok());
    if manifest.is_some_and(|manifest| inherits_rust_version(&manifest)) {
        edits.retain(|edit| !matches!(edit, Edit::RustVersion { .. }));
    }
    let all: Vec<Edit> = edits.iter().chain(&sample_edits).cloned().collect();

    let base = staged.clone();
    let mut reasons = unbound(staged, layout, &edits)?;
    let mut changes = match staged.stage(&edits) {
        Ok(changes) => changes,
        Err(refusal) => {
            reasons.extend(refusal.reasons);
            Vec::new()
        }
    };
    if !reasons.is_empty() {
        return Err(refused(&base, &reasons, &all));
    }
    changes.extend(staged.stage(&sample_edits).context("the sample handler could not be added")?);

    Ok(Outcome { added, held, edits: all.into_iter().zip(changes).collect(), skipped })
}

/// Why the sample feature is no longer as `ulo new` left it, so that a handler written against it
/// might not build or be served.
fn starter(project: &Staged, layout: &Layout) -> Result<Result<(), String>> {
    let service = "src/greetings/service.rs";
    let Some(found) = project.read(service)? else { return Ok(Err(format!("there is no {service}"))) };
    if found.replace("\r\n", "\n") != include_str!("../templates/new/greetings/service.rs").replace("\r\n", "\n") {
        return Ok(Err(format!("{service} is not the starter's")));
    }
    let module = "src/greetings.rs";
    let Some(text) = project.read(module)? else { return Ok(Err(format!("there is no {module}"))) };
    let Ok(file) = syn::parse_file(&text) else { return Ok(Err(format!("{module} does not parse"))) };
    let service_declared = declares(&file, "service");
    let service_named = file.items.iter().any(|item| matches!(item, syn::Item::Use(item)
        if !matches!(item.vis, syn::Visibility::Inherited) && names(&item.tree, "GreetingsService")));
    if !service_declared || !service_named {
        return Ok(Err(format!("{module} no longer declares `mod service` and re-exports `GreetingsService`")));
    }
    // The GraphQL module re-exports the service, which the feature has to export for that to wire.
    let export = Edit::Register {
        module: ModuleAt::Named { file: module.to_owned(), name: "GreetingsModule".to_owned() },
        statement: "m.export::<GreetingsService>();".to_owned(),
        before: Vec::new(),
    };
    match project.clone().stage(&[export]) {
        Ok(changes) if changes.iter().all(|change| !change.changed) => {}
        Ok(_) => return Ok(Err(format!("`GreetingsModule` in {module} no longer exports `GreetingsService`"))),
        Err(refusal) => {
            let (file, reason) = refusal.reasons.into_iter().next().unwrap_or_default();
            return Ok(Err(format!("{file}: {reason}")));
        }
    }
    let crate_root = project.read(&layout.crate_root)?.unwrap_or_default();
    if !syn::parse_file(&crate_root).is_ok_and(|file| declares(&file, "greetings")) {
        return Ok(Err(format!("{} declares no `mod greetings`", layout.crate_root)));
    }
    let root = project.module_file(&layout.root).map(|file| project.read(&file)).transpose()?.flatten();
    // As tokens, which leave out an import that is commented out.
    let root = root.and_then(|text| text.parse::<TokenStream>().ok()).map(|tokens| tokens.to_string());
    if !root.is_some_and(|text| text.contains("GreetingsModule")) {
        return Ok(Err("the root module does not import `GreetingsModule`".to_owned()));
    }
    Ok(Ok(()))
}

fn declares(file: &syn::File, name: &str) -> bool {
    file.items.iter().any(|item| matches!(item, syn::Item::Mod(module) if module.ident == name))
}

/// Whether a `use` tree brings in `name` under that name.
fn names(tree: &syn::UseTree, name: &str) -> bool {
    match tree {
        syn::UseTree::Path(path) => names(&path.tree, name),
        syn::UseTree::Name(leaf) => leaf.ident == name,
        syn::UseTree::Group(group) => group.items.iter().any(|tree| names(tree, name)),
        syn::UseTree::Rename(_) | syn::UseTree::Glob(_) => false,
    }
}

/// The inserted lines read `settings` where the servers are and `self.config` in `Infra`, which the editor
/// does not look for. A file that is missing or does not parse is left for the editor to report.
fn unbound(project: &Staged, layout: &Layout, edits: &[Edit]) -> Result<Vec<(String, String)>> {
    struct Binds(bool);
    impl<'ast> Visit<'ast> for Binds {
        fn visit_pat_ident(&mut self, node: &'ast syn::PatIdent) {
            self.0 |= node.ident == "settings";
            visit::visit_pat_ident(self, node);
        }
    }
    let parsed = |file: &str| -> Result<Option<syn::File>> {
        Ok(project.read(file)?.and_then(|text| syn::parse_file(&text).ok()))
    };
    // An edit the project already holds reads nothing new.
    let inserts = |edit: &Edit| project.clone().stage(std::slice::from_ref(edit)).is_ok_and(|c| c.iter().any(|c| c.changed));
    let mut reasons = Vec::new();
    let serves = edits.iter().any(|edit| matches!(edit, Edit::Server { expr, .. } if expr.contains("settings.")) && inserts(edit));
    if serves
        && let Some(serving) = parsed(&layout.serving)?
    {
        // The function that serves; another one's `settings` is not in scope there.
        let text = project.read(&layout.serving)?.unwrap_or_default();
        let probe = Edit::Server { file: layout.serving.clone(), expr: "Probe::new()".to_owned(), before: Vec::new() };
        let serves = |item: &&syn::ItemFn| {
            let alone = text.get(item.span().byte_range()).unwrap_or_default().to_owned();
            Staged::over([(layout.serving.clone(), alone)]).stage(std::slice::from_ref(&probe)).is_ok()
        };
        let functions = serving.items.iter().filter_map(|item| match item {
            syn::Item::Fn(item) => Some(item),
            _ => None,
        });
        let mut binds = Binds(false);
        match functions.into_iter().find(serves) {
            Some(function) => binds.visit_item_fn(function),
            None => binds.visit_file(&serving),
        }
        if !binds.0 {
            reasons.push((layout.serving.clone(), "binds no `settings`, which the server's line reads".to_owned()));
        }
    }
    let registers = edits.iter().any(|edit| {
        matches!(edit, Edit::Register { module: ModuleAt::Named { .. }, statement, .. } if statement.contains("self.config"))
            && inserts(edit)
    });
    if registers
        && let Some(infra) = parsed("src/infra.rs")?
    {
        let holds = infra.items.iter().any(|item| {
            matches!(item, syn::Item::Struct(item) if item.ident == "Infra"
                && item.fields.iter().any(|field| field.ident.as_ref().is_some_and(|ident| ident == "config")))
        });
        if !holds {
            reasons.push(("src/infra.rs".to_owned(), "`Infra` has no `config` field, which the new line reads".to_owned()));
        }
    }
    Ok(reasons)
}

/// The changes, and what a person does next.
fn report(catalog: &Catalog, ids: &[String], outcome: &Outcome<'_>) -> String {
    let width = outcome.edits.iter().map(|(_, change)| change.file.len()).max().unwrap_or(0) + 2;
    let mut lines = Vec::new();
    for (edit, change) in outcome.edits.iter().filter(|(_, change)| change.changed) {
        let what = match edit {
            Edit::Create { .. } => "new".to_owned(),
            Edit::Dependency { line, .. } => format!("+ {line}"),
            Edit::RustVersion { version } => format!("rust-version is now \"{version}\""),
            Edit::Mod { name, public, .. } => format!("+ {}mod {name};", if *public { "pub " } else { "" }),
            Edit::Config { section, key, value, .. } => format!("+ [{section}] {key} = \"{value}\""),
            other => format!("+ {}", other.by_hand().1),
        };
        let what = what.replace('\n', &format!("\n  {:width$}  ", ""));
        lines.push(format!("  {:<width$}{what}", change.file));
    }
    for id in ids {
        let held = outcome.held.iter().any(|capability| capability.id == *id);
        if held && !outcome.edits.iter().any(|(_, change)| change.changed) {
            lines.push(format!("`{id}` is already added."));
        } else if held {
            lines.push(format!("`{id}` was already added."));
        }
    }
    for capability in &outcome.added {
        if !ids.contains(&capability.id) {
            lines.push(format!("`{}` was added, being needed.", capability.id));
        }
    }

    let holding: Vec<&Capability> = outcome.held.iter().chain(&outcome.added).copied().collect();
    let before = compose::notes(&outcome.held);
    lines.extend(compose::notes(&holding).into_iter().filter(|note| !before.contains(note)));

    let mut running: BTreeMap<&str, &str> = BTreeMap::new();
    for found in outcome.added.iter().filter_map(|capability| capability.needs_running.as_ref()) {
        running.entry(&found.name).or_insert(&found.start);
    }
    if !running.is_empty() {
        lines.push("\nStart these first:".to_owned());
        lines.extend(running.into_iter().map(|(name, start)| format!("  {name}\n    {start}")));
    }
    for capability in &outcome.added {
        if let Some(client) = &capability.client {
            let what = if capability.settings_client() { "RPC" } else { "database" };
            lines.push(format!("Inject the {what} client in a service as `{}: Dep<{}>`.", client.field, client.ty));
        }
    }
    for (capability, reason) in &outcome.skipped {
        lines.push(format!("\nNo handler was written for `{}`: {reason}.", capability.id));
        lines.push(write_one(catalog, capability));
    }
    lines.join("\n")
}

/// How a handler of `capability` is written in a project whose starter has changed.
fn write_one(catalog: &Catalog, capability: &Capability) -> String {
    let rpc = catalog.capabilities.iter().any(|other| other.id == capability.id && other.id.starts_with("rpc-"));
    let feature = |flag: &str, does: &str| format!("  ulo generate feature <name> {flag}   a new feature that {does}");
    match capability.id.as_str() {
        "http" => feature("--http", "answers requests"),
        "ws" => feature("--ws", "answers WebSocket messages"),
        "graphql" => "  src/graphql.rs holds a query of its own; add a feature's query object to `Query` there.".to_owned(),
        "grpc" => "  `ulo generate` writes no gRPC handler: write a `.proto` under proto/ and a controller for it, as\n  \
                   https://github.com/ulo-rs/ulo/tree/master/examples/29-grpc-service does."
            .to_owned(),
        _ if rpc => feature("--rpc", "answers messages"),
        _ => "  Write its handler in a feature's folder.".to_owned(),
    }
}

#[cfg(test)]
mod tests;
