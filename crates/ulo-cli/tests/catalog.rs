//! `catalog.toml` names what the workspace publishes, and the root README's table is rendered from
//! it. `ULO_CATALOG=overwrite` rewrites the table.
//!
//! Each check is a function over parsed data, run here on the workspace and on a catalog carrying
//! the fault it exists to report.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

const BEGIN: &str = "<!-- catalog:begin -->";
const END: &str = "<!-- catalog:end -->";
/// The `rust-version` a row of the table leaves unsaid.
const BASE_RUST: &str = "1.88";

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    every_project: Vec<String>,
    #[serde(rename = "crate")]
    crates: Vec<Entry>,
    #[serde(rename = "capability")]
    capabilities: Vec<Capability>,
    by_hand: Vec<ByHand>,
    ambiguous: Vec<Ambiguous>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ambiguous {
    word: String,
    choices: Vec<Choice>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    word: String,
    means: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    audience: String,
    use_when: String,
    rust: String,
    runtime: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Capability {
    id: String,
    #[serde(default)]
    aliases: Vec<String>,
    want: String,
    #[expect(dead_code, reason = "the CLI's own tests hold the questions to it")]
    ask: Ask,
    crates: Vec<String>,
    #[serde(default)]
    build: Vec<String>,
    #[serde(default)]
    also: Vec<String>,
    #[serde(default)]
    needs: Vec<String>,
    #[serde(default)]
    excludes: Vec<String>,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    third_party: Vec<String>,
    server: Option<String>,
    config: Option<Setting>,
    #[serde(default)]
    root: Vec<String>,
    #[serde(default)]
    infra: Vec<String>,
    client: Option<Client>,
    sample: Option<Sample>,
    #[serde(default)]
    files: Vec<Extra>,
    #[serde(default)]
    settings: bool,
    needs_running: Option<Running>,
    system: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Running {
    name: String,
    start: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Setting {
    path: String,
    key: String,
    value: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Client {
    field: String,
    #[serde(rename = "type")]
    ty: String,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    file: String,
    #[serde(rename = "type")]
    ty: String,
    #[serde(default = "yes")]
    controller: bool,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "parsed to refuse a key the CLI does not read")]
struct Ask {
    question: String,
    label: String,
    library: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Extra {
    path: String,
    template: String,
    without_sample: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ByHand {
    want: String,
    #[serde(default)]
    words: Vec<String>,
    #[serde(default)]
    crates: Vec<String>,
    #[serde(default)]
    one_of: Vec<String>,
    #[serde(default)]
    needs: Vec<String>,
    note: Option<String>,
    see: String,
}

/// What `cargo metadata` and `ci/runtime-levels.txt` say of a publishable crate.
#[derive(Clone)]
struct Published {
    rust: String,
    description: String,
    features: BTreeSet<String>,
    dependencies: BTreeSet<String>,
    tokio_bound: bool,
}

type Workspace = BTreeMap<String, Published>;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn catalog() -> Catalog {
    let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("catalog.toml")).expect("the catalog");
    toml::from_str(&text).expect("catalog.toml parses")
}

fn workspace() -> Workspace {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--no-deps", "--format-version", "1", "--manifest-path"])
        .arg(root().join("Cargo.toml"))
        .output()
        .expect("cargo runs");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).expect("metadata is JSON");
    let levels = std::fs::read_to_string(root().join("ci/runtime-levels.txt")).expect("the runtime levels");

    let text = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_owned();
    metadata["packages"]
        .as_array()
        .expect("packages")
        .iter()
        // `publish = false` is reported as an empty list of registries.
        .filter(|package| package["publish"].as_array().is_none_or(|registries| !registries.is_empty()))
        .map(|package| {
            let name = text(&package["name"]);
            let dependencies = package["dependencies"]
                .as_array()
                .expect("dependencies")
                .iter()
                .filter(|dependency| dependency["kind"].is_null())
                .map(|dependency| text(&dependency["name"]))
                .collect();
            let own: Vec<&str> = levels
                .lines()
                .filter_map(|line| {
                    let mut words = line.split_whitespace();
                    let (first, level) = (words.next()?, words.next()?);
                    (first == name && (level.starts_with("runtime-") || level == "tokio-bound")).then_some(level)
                })
                .collect();
            let published = Published {
                rust: text(&package["rust_version"]),
                description: text(&package["description"]),
                features: package["features"].as_object().expect("features").keys().cloned().collect(),
                dependencies,
                tokio_bound: !own.is_empty() && own.iter().all(|level| *level == "tokio-bound"),
            };
            (name, published)
        })
        .collect()
}

/// Every publishable crate has one row, and every row names a publishable crate.
fn rows(catalog: &Catalog, workspace: &Workspace) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in &catalog.crates {
        if !seen.insert(entry.name.as_str()) {
            problems.push(format!("`{}` has two rows", entry.name));
        }
        if !workspace.contains_key(&entry.name) {
            problems.push(format!("`{}` has a row and is no publishable crate", entry.name));
        }
    }
    for name in workspace.keys().filter(|name| !seen.contains(name.as_str())) {
        problems.push(format!("`{name}` is publishable and has no row"));
    }
    problems
}

/// The conformance suites and what they share, which only an extension's tests depend on.
fn is_suite(name: &str) -> bool {
    name.ends_with("-conformance") || name.ends_with("-conformance-support")
}

/// An `app` crate is reachable from something an application asks for, and a `transitive` one
/// arrives without being asked for and says so where crates.io shows it.
fn audiences(catalog: &Catalog, workspace: &Workspace) -> Vec<String> {
    let mut named: BTreeSet<&str> = catalog.every_project.iter().map(String::as_str).collect();
    for capability in &catalog.capabilities {
        named.extend(capability.crates.iter().chain(&capability.build).chain(&capability.also).map(String::as_str));
    }
    for row in &catalog.by_hand {
        named.extend(row.crates.iter().chain(&row.one_of).map(String::as_str));
    }

    let mut problems = Vec::new();
    for entry in &catalog.crates {
        let name = entry.name.as_str();
        match entry.audience.as_str() {
            "app" | "transitive" if is_suite(name) => {
                problems.push(format!("`{name}` is a suite for extension authors"));
            }
            "extension-author" if !is_suite(name) => {
                problems.push(format!("`{name}` is no suite and is kept from applications"));
            }
            "app" if !named.contains(name) => {
                problems.push(format!("`{name}` is for applications and nothing names it"));
            }
            "transitive" => {
                if named.contains(name) {
                    problems.push(format!("`{name}` arrives on its own and something asks for it"));
                }
                if !workspace.values().any(|other| other.dependencies.contains(name)) {
                    problems.push(format!("`{name}` arrives on its own and nothing depends on it"));
                }
                let told = ["applications do not list", "applications seldom list", "not applications"];
                if !workspace.get(name).is_some_and(|published| told.iter().any(|phrase| published.description.contains(phrase))) {
                    problems.push(format!("`{name}` does not tell applications in its description not to list it"));
                }
            }
            "app" | "extension-author" => {}
            other => problems.push(format!("`{name}` has the audience `{other}`")),
        }
        if entry.use_when.is_empty() {
            problems.push(format!("`{name}` says nothing about when it is used"));
        }
    }
    problems
}

/// `rust` is the crate's `rust-version`, and `runtime` agrees with `ci/runtime-levels.txt`.
fn requirements(catalog: &Catalog, workspace: &Workspace) -> Vec<String> {
    let mut problems = Vec::new();
    for entry in &catalog.crates {
        let Some(published) = workspace.get(&entry.name) else { continue };
        if entry.rust != published.rust {
            problems.push(format!("`{}` says Rust {}, its manifest {}", entry.name, entry.rust, published.rust));
        }
        // The levels file does not tell smol from either runtime; a crate made for smol says so in
        // its name.
        let smol = entry.name.ends_with("-smol");
        let agrees = match entry.runtime.as_str() {
            "tokio" => published.tokio_bound,
            "smol" => !published.tokio_bound && smol,
            "any" => !published.tokio_bound && !smol,
            _ => false,
        };
        if !agrees {
            problems.push(format!("`{}` says the runtime `{}`", entry.name, entry.runtime));
        }
    }
    problems
}

/// Every crate, feature, capability and example a row names exists.
fn references(catalog: &Catalog, workspace: &Workspace, exists: impl Fn(&str) -> bool) -> Vec<String> {
    let ids: BTreeSet<&str> = catalog.capabilities.iter().map(|capability| capability.id.as_str()).collect();
    let mut problems = Vec::new();
    let crates = |owner: &str, names: &mut dyn Iterator<Item = &String>, problems: &mut Vec<String>| {
        for name in names.filter(|name| !workspace.contains_key(*name)) {
            problems.push(format!("{owner} names the crate `{name}`"));
        }
    };
    crates("every_project", &mut catalog.every_project.iter(), &mut problems);
    for capability in &catalog.capabilities {
        let owner = format!("`{}`", capability.id);
        let mut names = capability.crates.iter().chain(&capability.build).chain(&capability.also);
        crates(&owner, &mut names, &mut problems);
        for (krate, features) in &capability.features {
            if !capability.crates.contains(krate) {
                problems.push(format!("{owner} sets features of `{krate}`, which it does not add"));
            }
            for feature in features {
                if !workspace.get(krate).is_some_and(|published| published.features.contains(feature)) {
                    problems.push(format!("{owner} names the feature `{krate}/{feature}`"));
                }
            }
        }
        // A store crate holds no driver until a feature names its database.
        for krate in &capability.crates {
            if workspace.get(krate).is_some_and(|published| published.features.contains("postgres"))
                && capability.features.get(krate).is_none_or(Vec::is_empty)
            {
                problems.push(format!("{owner} picks no database of `{krate}`"));
            }
        }
        for needed in capability.needs.iter().filter(|needed| !ids.contains(needed.as_str())) {
            problems.push(format!("{owner} needs `{needed}`, which is no capability"));
        }
    }
    for row in &catalog.by_hand {
        let owner = format!("`{}`", row.want);
        crates(&owner, &mut row.crates.iter().chain(&row.one_of), &mut problems);
        for needed in row.needs.iter().filter(|needed| !ids.contains(needed.as_str())) {
            problems.push(format!("{owner} needs `{needed}`, which is no capability"));
        }
        if !exists(&row.see) {
            problems.push(format!("{owner} shows `{}`, which is not there", row.see));
        }
    }
    problems
}

/// A tag in `excludes` rules out a second capability, so two or more carry it.
fn tags(catalog: &Catalog) -> Vec<String> {
    let mut carriers: BTreeMap<&str, usize> = BTreeMap::new();
    for tag in catalog.capabilities.iter().flat_map(|capability| &capability.excludes) {
        *carriers.entry(tag).or_default() += 1;
    }
    carriers
        .into_iter()
        .filter(|(_, count)| *count < 2)
        .map(|(tag, _)| format!("only one capability carries the tag `{tag}`"))
        .collect()
}

/// A word `ulo new` takes means one thing: an id, an alias, a row added by hand or a word that
/// offers choices, each of which is one of the first three.
fn names(catalog: &Catalog) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut problems: Vec<String> = catalog
        .capabilities
        .iter()
        .flat_map(|capability| std::iter::once(&capability.id).chain(&capability.aliases))
        .filter(|name| !seen.insert(name.as_str()))
        .map(|name| format!("`{name}` names two capabilities"))
        .collect();
    // Rows added by hand may share a word, which then shows both.
    let by_hand: BTreeSet<&str> = catalog.by_hand.iter().flat_map(|row| &row.words).map(String::as_str).collect();
    let offering = catalog.ambiguous.iter().map(|ambiguous| ambiguous.word.as_str());
    for word in by_hand.iter().copied().chain(offering).filter(|word| !seen.insert(word)) {
        problems.push(format!("`{word}` is taken twice"));
    }
    for ambiguous in &catalog.ambiguous {
        if ambiguous.choices.len() < 2 {
            problems.push(format!("`{}` offers no choice", ambiguous.word));
        }
        for choice in &ambiguous.choices {
            let named = catalog
                .capabilities
                .iter()
                .any(|capability| capability.id == choice.word || capability.aliases.contains(&choice.word));
            if !named && !by_hand.contains(choice.word.as_str()) {
                problems.push(format!("`{}` offers `{}`, which names nothing", ambiguous.word, choice.word));
            }
            if choice.means.is_empty() {
                problems.push(format!("`{}` does not say what `{}` means", ambiguous.word, choice.word));
            }
        }
    }
    problems
}

/// The text of a template under `src/templates/new/`.
fn template(path: &str) -> Option<String> {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/templates/new").join(path)).ok()
}

/// What `ulo new` writes for a capability holds together: a server reads the setting beside it, the
/// templates exist and declare what is named, and each Rust path names a crate the project depends
/// on.
fn scaffolding(catalog: &Catalog, template: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let find = |id: &str| catalog.capabilities.iter().find(|capability| capability.id == id);
    let mut problems = Vec::new();
    let mut sections: BTreeMap<&str, &Capability> = BTreeMap::new();
    for capability in &catalog.capabilities {
        let owner = format!("`{}`", capability.id);
        let mut closure = vec![capability];
        let mut at = 0;
        while at < closure.len() {
            let more: Vec<&Capability> = closure[at].needs.iter().filter_map(|id| find(id)).collect();
            closure.extend(more);
            at += 1;
        }

        let mut depended: BTreeSet<String> = catalog.every_project.iter().cloned().collect();
        depended.extend(closure.iter().flat_map(|c| c.crates.iter().chain(&c.also).cloned()));
        for line in closure.iter().flat_map(|c| &c.third_party) {
            match toml::from_str::<BTreeMap<String, toml::Value>>(line) {
                Ok(table) if table.len() == 1 && !table.keys().any(|name| name.starts_with("ulo")) => {
                    depended.extend(table.into_keys());
                }
                _ => problems.push(format!("{owner} has the third-party line `{line}`")),
            }
        }
        let paths = capability.server.iter().chain(&capability.root).chain(&capability.infra);
        for text in paths.chain(capability.client.iter().map(|client| &client.ty)) {
            for (end, _) in text.match_indices("::") {
                let head = &text[..end];
                let start = head.rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_').map_or(0, |at| at + 1);
                let segment = &head[start..];
                // A crate's path starts with a lower-case segment that follows no `::`.
                if head[..start].ends_with("::") || segment == "crate" || !segment.starts_with(|c: char| c.is_ascii_lowercase()) {
                    continue;
                }
                let name = segment.replace('_', "-");
                if !depended.contains(&name) && !depended.contains(segment) {
                    problems.push(format!("{owner} writes a path into `{segment}`, which it does not depend on"));
                }
            }
        }

        if let Some(server) = &capability.server {
            match &capability.config {
                Some(setting) if server.contains(&format!("settings.{}.{}", setting.path, setting.key)) => {}
                _ => problems.push(format!("{owner} has a server that does not read its setting")),
            }
        }
        if let Some(setting) = &capability.config {
            // A store's module reads its section; a client's line reads the field of `AppConfig`.
            let key = match capability.settings {
                true => format!(".{}.{})", setting.path, setting.key),
                false => format!("\"{}\"", setting.path),
            };
            let squashed = |line: &String| line.split_whitespace().collect::<String>().replace(",)", ")");
            let read = capability.infra.iter().any(|line| squashed(line).contains(&key));
            if capability.server.is_none() && !read {
                problems.push(format!("{owner} writes `[{}]`, which nothing reads", setting.path));
            }
            if setting.value.is_empty() {
                problems.push(format!("{owner} starts `{}.{}` empty", setting.path, setting.key));
            }
            if let Some(other) = sections.insert(&setting.path, capability)
                && !other.excludes.iter().any(|tag| capability.excludes.contains(tag))
            {
                problems.push(format!("{owner} and `{}` both write `[{}]`", other.id, setting.path));
            }
        }
        if capability.settings && (capability.server.is_some() || capability.config.is_none()) {
            problems.push(format!("{owner} declares a setting it does not have, or a server's twice"));
        }
        if capability.needs_running.as_ref().is_some_and(|running| running.name.is_empty() || running.start.is_empty())
            || capability.system.as_ref().is_some_and(String::is_empty)
        {
            problems.push(format!("{owner} says nothing of what it needs"));
        }
        if let Some(client) = &capability.client
            && (client.field.is_empty() || capability.infra.is_empty() || capability.config.is_none())
        {
            problems.push(format!("{owner} has a client with no field, import or setting"));
        }
        if let Some(sample) = &capability.sample {
            let file = format!("greetings/{}", sample.file);
            let declared = match sample.controller {
                true => format!("pub struct {} {{", sample.ty),
                false => format!("pub struct {};", sample.ty),
            };
            if !template(&file).is_some_and(|text| text.contains(&declared)) {
                problems.push(format!("{owner} names `{}` in `{file}`, which does not declare it", sample.ty));
            }
            if !closure.iter().any(|c| c.server.is_some()) {
                problems.push(format!("{owner} has a sample and no server"));
            }
        }
        for extra in &capability.files {
            for from in std::iter::once(&extra.template).chain(&extra.without_sample) {
                if extra.path.is_empty() || template(from).is_none() {
                    problems.push(format!("{owner} writes `{}` from `{from}`, which is not there", extra.path));
                }
            }
        }
    }
    problems
}

/// The table's rows, in the order their `want` first appears. Crates every alternative adds are
/// listed, the rest are offered as one of, and a row whose capability needs another names it.
fn table(catalog: &Catalog) -> String {
    struct Row<'a> {
        want: &'a str,
        alternatives: Vec<(Vec<&'a str>, Vec<&'a str>)>,
    }

    let mut rows: Vec<Row<'_>> = Vec::new();
    for capability in &catalog.capabilities {
        let crates = capability.crates.iter().map(String::as_str).collect();
        let build = capability.build.iter().map(String::as_str).collect();
        match rows.iter_mut().find(|row| row.want == capability.want) {
            Some(row) => row.alternatives.push((crates, build)),
            None => rows.push(Row { want: &capability.want, alternatives: vec![(crates, build)] }),
        }
    }

    let code = |name: &str| {
        let rust = catalog.crates.iter().find(|entry| entry.name == name).map(|entry| entry.rust.as_str());
        match rust {
            Some(rust) if rust != BASE_RUST => format!("`{name}` (Rust {rust})"),
            _ => format!("`{name}`"),
        }
    };
    let listed = |names: &[&str]| -> String {
        let names: Vec<String> = names.iter().map(|name| code(name)).collect();
        match names.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => names.concat(),
        }
    };
    let add = |common: &[&str], choices: &[&str]| {
        let mut parts = Vec::new();
        if !common.is_empty() {
            parts.push(listed(common));
        }
        if !choices.is_empty() {
            let choices: Vec<String> = choices.iter().map(|name| code(name)).collect();
            parts.push(format!("one of {}", choices.join(", ")));
        }
        parts.join(", with ")
    };

    // ", beside" the row of each capability another sits on.
    let beside = |needs: &[&String]| -> String {
        let wants: BTreeSet<&str> = needs
            .iter()
            .filter_map(|id| catalog.capabilities.iter().find(|capability| capability.id == **id))
            .map(|capability| capability.want.as_str())
            .collect();
        wants.iter().map(|want| format!(", beside \"{want}\"")).collect()
    };

    let mut text = String::from("| I want to | Add |\n| --- | --- |\n");
    for row in &rows {
        let (first, build) = &row.alternatives[0];
        let common: Vec<&str> =
            first.iter().copied().filter(|name| row.alternatives.iter().all(|(crates, _)| crates.contains(name))).collect();
        let mut choices: Vec<&str> = Vec::new();
        for name in row.alternatives.iter().flat_map(|(crates, _)| crates) {
            if !common.contains(name) && !choices.contains(name) {
                choices.push(name);
            }
        }
        let mut cell = add(&common, &choices);
        if !build.is_empty() {
            cell += &format!(", and {} as a build dependency", listed(build));
        }
        let alternatives: Vec<&Capability> =
            catalog.capabilities.iter().filter(|capability| capability.want == row.want).collect();
        let mut features: Vec<String> = Vec::new();
        for feature in alternatives.iter().flat_map(|capability| capability.features.values()).flatten() {
            let feature = format!("`{feature}`");
            if !features.contains(&feature) {
                features.push(feature);
            }
        }
        if let Some((last, rest)) = features.split_last() {
            let or = if rest.is_empty() { last.clone() } else { format!("{} or {last}", rest.join(", ")) };
            cell += &format!(", with the feature {or}");
        }
        cell += &beside(&alternatives.iter().flat_map(|capability| &capability.needs).collect::<Vec<_>>());
        text += &format!("| {} | {cell} |\n", row.want);
    }
    for row in &catalog.by_hand {
        let common: Vec<&str> = row.crates.iter().map(String::as_str).collect();
        let choices: Vec<&str> = row.one_of.iter().map(String::as_str).collect();
        let mut cell = add(&common, &choices);
        if let Some(note) = &row.note {
            cell += &format!(", {note}");
        }
        cell += &beside(&row.needs.iter().collect::<Vec<_>>());
        text += &format!("| {} | {cell} |\n", row.want);
    }
    text
}

/// The README with the text between the markers replaced by the catalog's table.
fn rendered(readme: &str, table: &str) -> Option<String> {
    let (head, rest) = readme.split_once(BEGIN)?;
    let (_, tail) = rest.split_once(END)?;
    Some(format!("{head}{BEGIN}\n{table}{END}{tail}"))
}

#[test]
fn the_catalog_matches_the_workspace() {
    let (catalog, workspace) = (catalog(), workspace());
    let problems: Vec<String> = [
        rows(&catalog, &workspace),
        audiences(&catalog, &workspace),
        requirements(&catalog, &workspace),
        references(&catalog, &workspace, |path| root().join(path).exists()),
        names(&catalog),
        tags(&catalog),
        scaffolding(&catalog, template),
    ]
    .concat();
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn the_readme_table_is_the_catalog_s() {
    let path = root().join("README.md");
    let readme = std::fs::read_to_string(&path).expect("the README");
    let expected = rendered(&readme, &table(&catalog())).expect("the README holds both markers");
    if std::env::var_os("ULO_CATALOG").is_some_and(|value| value == "overwrite") {
        std::fs::write(&path, expected).expect("the README is written");
        return;
    }
    assert!(readme == expected, "the README's table is stale: run this test with ULO_CATALOG=overwrite");
}

#[test]
fn each_fault_is_reported() {
    let (good, workspace) = (catalog(), workspace());
    let broken = |edit: &dyn Fn(&mut Catalog)| {
        let mut catalog = good.clone();
        edit(&mut catalog);
        catalog
    };
    let at = |catalog: &Catalog, name: &str| catalog.crates.iter().position(|entry| entry.name == name).expect(name);
    let found = |problems: Vec<String>, part: &str| {
        assert!(problems.iter().any(|problem| problem.contains(part)), "{part}: {problems:?}");
    };

    let removed = broken(&|catalog| {
        let index = at(catalog, "ulo-http");
        catalog.crates.remove(index);
    });
    found(rows(&removed, &workspace), "`ulo-http` is publishable and has no row");

    let fake = broken(&|catalog| {
        let mut entry = catalog.crates[0].clone();
        entry.name = "ulo-fake".to_owned();
        catalog.crates.push(entry);
    });
    found(rows(&fake, &workspace), "`ulo-fake` has a row and is no publishable crate");

    let unnamed = broken(&|catalog| catalog.by_hand.retain(|row| !row.crates.iter().any(|name| name == "ulo-net")));
    found(audiences(&unnamed, &workspace), "`ulo-net` is for applications and nothing names it");

    let asked_for = broken(&|catalog| catalog.every_project.push("ulo-macros".to_owned()));
    found(audiences(&asked_for, &workspace), "`ulo-macros` arrives on its own and something asks for it");

    let older = broken(&|catalog| {
        let index = at(catalog, "ulo-db-sqlx");
        catalog.crates[index].rust = BASE_RUST.to_owned();
    });
    found(requirements(&older, &workspace), "`ulo-db-sqlx` says Rust 1.88");

    let neutral = broken(&|catalog| {
        let index = at(catalog, "ulo-grpc");
        catalog.crates[index].runtime = "any".to_owned();
    });
    found(requirements(&neutral, &workspace), "`ulo-grpc` says the runtime `any`");

    let feature = broken(&|catalog| {
        let capability = catalog.capabilities.iter_mut().find(|capability| !capability.features.is_empty()).expect("one");
        capability.features.values_mut().for_each(|features| features.push("oracle".to_owned()));
    });
    found(references(&feature, &workspace, |_| true), "/oracle`");

    let needs = broken(&|catalog| catalog.capabilities[0].needs.push("nothing".to_owned()));
    found(references(&needs, &workspace, |_| true), "needs `nothing`");

    found(references(&good, &workspace, |_| false), "which is not there");

    let twice = broken(&|catalog| {
        let id = catalog.capabilities[0].id.clone();
        catalog.capabilities[1].aliases.push(id);
    });
    found(names(&twice), "names two capabilities");

    let taken = broken(&|catalog| catalog.ambiguous[0].word = "nats".to_owned());
    found(names(&taken), "`nats` is taken twice");

    let dangling = broken(&|catalog| catalog.ambiguous[0].choices[0].word = "nowhere".to_owned());
    found(names(&dangling), "offers `nowhere`, which names nothing");

    let lone = broken(&|catalog| catalog.capabilities[0].excludes.push("alone".to_owned()));
    found(tags(&lone), "the tag `alone`");

    let doubled = broken(&|catalog| catalog.crates.push(catalog.crates[0].clone()));
    found(rows(&doubled, &workspace), "has two rows");

    let audience = |name: &str, audience: &str| {
        broken(&|catalog| {
            let index = at(catalog, name);
            catalog.crates[index].audience = audience.to_owned();
        })
    };
    found(audiences(&audience("ulo-http", "everyone"), &workspace), "the audience `everyone`");
    found(audiences(&audience("ulo-http", "extension-author"), &workspace), "`ulo-http` is no suite");
    found(audiences(&audience("ulo-ws-conformance", "app"), &workspace), "`ulo-ws-conformance` is a suite");
    found(audiences(&audience("ulo-cli", "transitive"), &workspace), "nothing depends on it");

    let silent = broken(&|catalog| {
        let index = at(catalog, "ulo-http");
        catalog.crates[index].use_when.clear();
    });
    found(audiences(&silent, &workspace), "`ulo-http` says nothing");

    let mut untold = workspace.clone();
    untold.get_mut("ulo-macros").expect("ulo-macros").description = "Macros for applications".to_owned();
    found(audiences(&good, &untold), "`ulo-macros` does not tell");

    let smol = |name: &str, runtime: &str| {
        broken(&|catalog| {
            let index = at(catalog, name);
            catalog.crates[index].runtime = runtime.to_owned();
        })
    };
    found(requirements(&smol("ulo-listener-smol", "any"), &workspace), "`ulo-listener-smol` says the runtime");
    found(requirements(&smol("ulo-http", "smol"), &workspace), "`ulo-http` says the runtime");

    let unknown = broken(&|catalog| catalog.every_project.push("ulo-nothing".to_owned()));
    found(references(&unknown, &workspace, |_| true), "names the crate `ulo-nothing`");

    let undecided = broken(&|catalog| catalog.capabilities.iter_mut().for_each(|capability| capability.features.clear()));
    found(references(&undecided, &workspace, |_| true), "picks no database");

    let elsewhere = broken(&|catalog| {
        catalog.capabilities[0].features.insert("ulo-db-sqlx".to_owned(), vec!["postgres".to_owned()]);
    });
    found(references(&elsewhere, &workspace, |_| true), "which it does not add");

    let beside = broken(&|catalog| catalog.by_hand[0].needs.push("nothing".to_owned()));
    found(references(&beside, &workspace, |_| true), "needs `nothing`");

    let capability = |id: &str, edit: &dyn Fn(&mut Capability)| {
        broken(&|catalog| edit(catalog.capabilities.iter_mut().find(|capability| capability.id == id).expect(id)))
    };
    let scaffold = |catalog: &Catalog, part: &str| found(scaffolding(catalog, template), part);
    scaffold(
        &capability("http", &|c| c.config.as_mut().expect("config").key = "port".to_owned()),
        "does not read its setting",
    );
    scaffold(&capability("http", &|c| c.sample.as_mut().expect("sample").ty = "Nothing".to_owned()), "does not declare it");
    scaffold(&capability("http", &|c| c.server = None), "which nothing reads");
    scaffold(&capability("ws", &|c| c.needs.clear()), "has a sample and no server");
    scaffold(&capability("grpc", &|c| c.files[0].template = "grpc/nothing.rs".to_owned()), "which is not there");
    scaffold(
        &capability("graphql", &|c| c.files[0].without_sample = Some("graphql/nothing.rs".to_owned())),
        "graphql/nothing.rs",
    );
    scaffold(&capability("grpc", &|c| c.also.clear()), "a path into `ulo_health`");
    scaffold(&capability("mongodb", &|c| c.third_party.clear()), "a path into `mongodb`");
    scaffold(&capability("mongodb", &|c| c.third_party.push("ulo-http = \"1\"".to_owned())), "third-party line");
    scaffold(&capability("mongodb", &|c| c.infra.clear()), "a client with no field");
    scaffold(&capability("mongodb", &|c| c.config.as_mut().expect("config").value.clear()), "empty");
    scaffold(&capability("mongodb", &|c| c.config.as_mut().expect("config").path = "database".to_owned()), "both write");

    scaffold(&capability("rpc-nats-client", &|c| c.infra[0] = c.infra[0].replace(".url", "")), "which nothing reads");
    scaffold(&capability("rpc-nats", &|c| c.settings = true), "a server's twice");
    scaffold(&capability("mongodb", &|c| c.needs_running.as_mut().expect("running").start.clear()), "what it needs");
    scaffold(&capability("graphql", &|c| c.sample.as_mut().expect("sample").controller = true), "does not declare it");

    assert!(rendered("no markers", &table(&good)).is_none());
}
