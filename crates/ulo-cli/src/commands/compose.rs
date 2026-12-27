//! What a project is made of: `catalog.toml`, the words that name its capabilities, and the edits
//! that add one of them to a project.
//!
//! [`additions`] is the one description of what a capability adds. It answers [`Edit`]s, so what a
//! project gains does not depend on the order its capabilities were added in.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::render;
use crate::editor::{Edit, ModuleAt, Table};

/// The version every `ulo-*` dependency of a generated project is pinned to, exactly. The
/// framework's crates are released together, and a caret requirement on a pre-release or a `0.x`
/// would let a later release meet templates written for an earlier one.
pub(super) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where the examples and crates a by-hand capability is shown in are read.
const SOURCE: &str = "https://github.com/ulo-rs/ulo/tree/master";

/// The capability that serves the probes and sample of a project that names no other.
pub(super) const DEFAULT: &str = "http";

/// `catalog.toml`, as far as a project is written from it. `tests/catalog.rs` holds the file.
#[derive(Deserialize)]
pub(super) struct Catalog {
    pub(super) every_project: Vec<String>,
    #[serde(rename = "crate")]
    crates: Vec<Published>,
    #[serde(rename = "capability")]
    pub(super) capabilities: Vec<Capability>,
    by_hand: Vec<ByHand>,
    ambiguous: Vec<Ambiguous>,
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
    #[serde(default)]
    aliases: Vec<String>,
    pub(super) crates: Vec<String>,
    #[serde(default)]
    pub(super) build: Vec<String>,
    #[serde(default)]
    pub(super) also: Vec<String>,
    #[serde(default)]
    pub(super) needs: Vec<String>,
    #[serde(default)]
    excludes: Vec<String>,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub(super) third_party: Vec<String>,
    pub(super) server: Option<String>,
    pub(super) config: Option<Setting>,
    #[serde(default)]
    settings: bool,
    #[serde(default)]
    pub(super) root: Vec<String>,
    #[serde(default)]
    pub(super) infra: Vec<String>,
    pub(super) client: Option<Client>,
    pub(super) sample: Option<Sample>,
    #[serde(default)]
    pub(super) files: Vec<Extra>,
    pub(super) needs_running: Option<Running>,
    pub(super) system: Option<String>,
}

impl Capability {
    /// Whether the client it binds is one of another service, not of a database.
    pub(super) fn settings_client(&self) -> bool {
        self.client.is_some() && self.settings
    }

    /// The setting `AppConfig` declares for it, so that a missing one is reported by `wire()`.
    pub(super) fn app_setting(&self) -> Option<&Setting> {
        self.config.as_ref().filter(|_| self.server.is_some() || self.settings)
    }
}

/// One key of `config/app.toml`, under the section `path`, and the value the project starts with.
#[derive(Deserialize)]
pub(super) struct Setting {
    pub(super) path: String,
    pub(super) key: String,
    pub(super) value: String,
}

/// The type a service injects to reach a database or another service, and what to call the field.
#[derive(Deserialize)]
pub(super) struct Client {
    pub(super) field: String,
    #[serde(rename = "type")]
    pub(super) ty: String,
}

/// The handler file of the sample feature, and the type it declares.
#[derive(Deserialize)]
pub(super) struct Sample {
    pub(super) file: String,
    #[serde(rename = "type")]
    pub(super) ty: String,
    /// Whether the feature registers the type. One it does not is reached from outside the
    /// feature, so its module is `pub`.
    #[serde(default = "yes")]
    controller: bool,
}

fn yes() -> bool {
    true
}

/// A file of the project and the template it is written from.
#[derive(Deserialize)]
pub(super) struct Extra {
    pub(super) path: String,
    pub(super) template: String,
}

#[derive(Deserialize)]
pub(super) struct Running {
    pub(super) name: String,
    pub(super) start: String,
}

#[derive(Deserialize)]
struct ByHand {
    want: String,
    #[serde(default)]
    words: Vec<String>,
    see: String,
}

#[derive(Deserialize)]
struct Ambiguous {
    word: String,
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    word: String,
    means: String,
}

impl Catalog {
    pub(super) fn read() -> Result<Catalog> {
        toml::from_str(include_str!("../../catalog.toml")).context("catalog.toml does not parse")
    }

    /// The capability whose id or alias is `word`.
    pub(super) fn named(&self, word: &str) -> Option<&Capability> {
        self.capabilities.iter().find(|capability| capability.id == word || capability.aliases.iter().any(|alias| alias == word))
    }

    /// The ids `words` name, each once, in the catalog's order. A word that names no capability, or
    /// could name several, is refused with what to write; every such word is reported.
    pub(super) fn resolve(&self, words: &[String]) -> Result<Vec<String>> {
        let mut wanted = BTreeSet::new();
        let mut refused = Vec::new();
        let mut unknown = false;
        for typed in words {
            // Ids, aliases, crate names and by-hand words are all written in lower case.
            let word = &typed.to_ascii_lowercase();
            if let Some(capability) = self.named(word) {
                wanted.insert(capability.id.as_str());
            } else if let Some(ambiguous) = self.ambiguous.iter().find(|ambiguous| ambiguous.word == *word) {
                let mut message = format!("`{word}` can mean several things here; name one:");
                for choice in &ambiguous.choices {
                    message.push_str(&format!("\n  {:<18} {}", choice.word, choice.means));
                }
                refused.push(message);
            } else if self.by_hand.iter().any(|row| row.words.contains(word)) {
                let mut message = format!("`{word}` is added by hand; `ulo new` does not write it.");
                if word.contains("smol") {
                    message.push_str(" `ulo new` writes tokio projects only.");
                }
                for row in self.by_hand.iter().filter(|row| row.words.contains(word)) {
                    message.push_str(&format!("\n  {}: {SOURCE}/{}", row.want, row.see));
                }
                refused.push(message);
            } else if self.crates.iter().any(|published| published.name == *word) {
                let ids: Vec<&str> = self
                    .capabilities
                    .iter()
                    .filter(|capability| capability.crates.iter().chain(&capability.also).chain(&capability.build).any(|name| name == word))
                    .map(|capability| capability.id.as_str())
                    .collect();
                refused.push(match ids.as_slice() {
                    [] => format!("`{word}` is a ulo crate with no capability of its own."),
                    ids => format!("`{word}` is a crate; name what it comes with: `{}`.", ids.join("`, `")),
                });
            } else {
                unknown = true;
                refused.push(format!("`{word}` is not in this CLI's catalog; `cargo add {word}` if it is a crate."));
            }
        }
        if !refused.is_empty() {
            if unknown {
                refused.push(format!("The capabilities are:\n{}", self.listing()));
            }
            bail!("{}", refused.join("\n"));
        }
        Ok(self
            .capabilities
            .iter()
            .filter(|capability| wanted.contains(capability.id.as_str()))
            .map(|capability| capability.id.clone())
            .collect())
    }

    /// Every id, with its aliases.
    fn listing(&self) -> String {
        let named: Vec<String> = self
            .capabilities
            .iter()
            .map(|capability| match capability.aliases.as_slice() {
                [] => capability.id.clone(),
                aliases => format!("{} ({})", capability.id, aliases.join(", ")),
            })
            .collect();
        named.chunks(4).map(|line| format!("  {}", line.join(", "))).collect::<Vec<_>>().join("\n")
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
    pub(super) fn rust_version<'a>(&self, crates: impl Iterator<Item = &'a str>) -> String {
        crates
            .filter_map(|name| self.crates.iter().find(|published| published.name == name))
            .map(|published| published.rust.as_str())
            .max_by_key(|version| version_number(version))
            .unwrap_or_default()
            .to_owned()
    }
}

/// `major.minor` of a Rust version.
pub(super) fn version_number(version: &str) -> (u32, u32) {
    let mut parts = version.split(['.', '-']).map(|part| part.parse().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// Refuses two capabilities of which a project takes one.
pub(super) fn exclusions(chosen: &[&Capability]) -> Result<()> {
    let mut taken: BTreeMap<&str, &str> = BTreeMap::new();
    for capability in chosen {
        for tag in &capability.excludes {
            if let Some(first) = taken.insert(tag, &capability.id) {
                let (both, second) = match tag.as_str() {
                    "sql-store" => ("SQL stores", format!("{SOURCE}/examples/36-db-two-instances binds a second one")),
                    "served-link" => ("RPC servers", format!("a second is added by hand, with a link from {SOURCE}/examples/28-rpc-links")),
                    "rpc-client" => ("RPC clients", "`RpcClientModule::keyed` binds a second one by hand".to_owned()),
                    _ => ("of one kind", "a second one is added by hand".to_owned()),
                };
                bail!("`{first}` and `{}` are both {both}, and `ulo new` writes one: {second}.", capability.id);
            }
        }
    }
    Ok(())
}

/// What a person should know about this combination before the first run.
pub(super) fn notes(chosen: &[&Capability]) -> Vec<String> {
    let has = |id: &str| chosen.iter().any(|capability| capability.id == id);
    let mut notes: Vec<String> =
        chosen.iter().filter_map(|capability| Some(format!("Building `{}` needs {}.", capability.id, capability.system.as_ref()?))).collect();
    // Each of these brings the rustls crypto provider the NATS link does not, and rustls picks none
    // for a process that holds two.
    let other_provider: Vec<&str> = ["rpc-mqtt", "rpc-rabbitmq", "rpc-mqtt-client", "rpc-rabbitmq-client", "mongodb"]
        .into_iter()
        .filter(|id| has(id))
        .collect();
    if (has("rpc-nats") || has("rpc-nats-client")) && !other_provider.is_empty() {
        notes.push(format!(
            "With `{}` beside NATS, a `tls://` NATS url is refused until `main` calls `rustls::crypto::CryptoProvider::install_default`.",
            other_provider.join("`, `")
        ));
    }
    notes
}

/// The template a path under `src/templates/new/` names.
pub(super) fn template(path: &str) -> Result<&'static str> {
    Ok(match path {
        "graphql/api.rs" => include_str!("../templates/new/graphql/api.rs"),
        "greetings/graphql.rs" => include_str!("../templates/new/greetings/graphql.rs"),
        "greetings/grpc.rs" => include_str!("../templates/new/greetings/grpc.rs"),
        "greetings/http.rs" => include_str!("../templates/new/greetings/http.rs"),
        "greetings/rpc.rs" => include_str!("../templates/new/greetings/rpc.rs"),
        "greetings/ws.rs" => include_str!("../templates/new/greetings/ws.rs"),
        "grpc/build.rs" => include_str!("../templates/new/grpc/build.rs"),
        "grpc/greetings.proto" => include_str!("../templates/new/grpc/greetings.proto"),
        _ => bail!("catalog.toml names the template `{path}`, which the CLI does not hold"),
    })
}

/// The manifest line for a `ulo-*` crate with `features`.
pub(super) fn pin(name: &str, features: &[&str]) -> String {
    match features {
        [] => format!(r#"{name} = "={VERSION}""#),
        features => format!(r#"{name} = {{ version = "={VERSION}", features = ["{}"] }}"#, features.join(r#"", ""#)),
    }
}

/// The argument of `m.import(..);`.
fn imported(statement: &str) -> Option<String> {
    let squashed: String = statement.chars().filter(|c| !c.is_whitespace()).collect();
    squashed.strip_prefix("m.import(").and_then(|rest| rest.strip_suffix(");")).map(str::to_owned)
}

/// What adding the capability `asked`, and every one it needs, is to a project laid out as
/// `ulo new` lays one out. A capability that another one needs brings its server and its crates,
/// and not its sample. Edits a project already holds change nothing.
pub(super) fn additions(catalog: &Catalog, asked: &str) -> Result<Vec<Edit>> {
    let main = || "src/main.rs".to_owned();
    let infra = || "src/infra.rs".to_owned();
    let greetings = || "src/greetings.rs".to_owned();
    let named = |file: String, name: &str| ModuleAt::Named { file, name: name.into() };
    let mut edits = Vec::new();
    for capability in catalog.closure(&[asked.to_owned()])? {
        // What comes after this capability in the catalog, in front of which its lines go.
        let at = catalog.capabilities.iter().position(|other| other.id == capability.id).map_or(0, |at| at + 1);
        let later = &catalog.capabilities[at..];

        let mut crates: BTreeMap<&str, Vec<&str>> =
            capability.crates.iter().chain(&capability.also).map(|name| (name.as_str(), Vec::new())).collect();
        for (name, features) in &capability.features {
            crates.entry(name).or_default().extend(features.iter().map(String::as_str));
        }
        let dependency = |table, line: String| Edit::Dependency { table, line };
        edits.extend(crates.iter().map(|(name, features)| dependency(Table::Dependencies, pin(name, features))));
        edits.extend(capability.third_party.iter().map(|line| dependency(Table::Dependencies, line.clone())));
        edits.extend(capability.build.iter().map(|name| dependency(Table::BuildDependencies, pin(name, &[]))));
        let names = crates.keys().copied().chain(capability.build.iter().map(String::as_str));
        edits.push(Edit::RustVersion { version: catalog.rust_version(names) });

        if let Some(setting) = &capability.config {
            edits.push(Edit::Config {
                file: "config/app.toml".into(),
                section: setting.path.clone(),
                key: setting.key.clone(),
                value: setting.value.clone(),
                before: later.iter().filter_map(|other| Some(other.config.as_ref()?.path.clone())).collect(),
            });
        }
        if let Some(setting) = capability.app_setting() {
            let path: Vec<String> = setting.path.split('.').map(str::to_owned).collect();
            // At each depth, the fields later capabilities put beside this one's.
            let before = later
                .iter()
                .filter_map(Capability::app_setting)
                .flat_map(|other| {
                    other.path.split('.').enumerate().skip_while(|(depth, segment)| path.get(*depth).is_some_and(|own| own == segment))
                })
                .map(|(_, segment)| segment.to_owned())
                .collect();
            edits.push(Edit::Settings { file: infra(), root: "AppConfig".into(), path, key: setting.key.clone(), before });
        }
        if let Some(server) = &capability.server {
            edits.push(Edit::Server {
                file: main(),
                expr: server.clone(),
                before: later
                    .iter()
                    .filter_map(|other| other.server.as_ref()?.split_once("new(").map(|(path, _)| format!("{path}new(")))
                    .collect(),
            });
        }
        // The client's re-export follows its import, so both go in front of the same later import.
        // A line a later capability shares, as the stores of one library do, marks no place.
        let before: Vec<String> = later
            .iter()
            .flat_map(|other| &other.infra)
            .filter(|line| !capability.infra.contains(line))
            .filter_map(|line| imported(line))
            .collect();
        let client = capability.client.iter().map(|client| format!("m.reexport::<{}>();", client.ty));
        for statement in capability.infra.iter().cloned().chain(client) {
            edits.push(Edit::Register { module: named(infra(), "Infra"), statement, before: before.clone() });
        }
        for statement in &capability.root {
            // A line this capability shares with a later one, as `http` and `grpc` share the health
            // module, marks no place for its other lines.
            let mut before: Vec<String> = later
                .iter()
                .flat_map(|other| &other.root)
                .filter(|line| !capability.root.contains(line))
                .filter_map(|line| imported(line))
                .collect();
            // The features come after whatever the application serves as a whole.
            before.push("crate::".into());
            edits.push(Edit::Register { module: ModuleAt::Root { main: main() }, statement: statement.clone(), before });
        }

        if let Some(sample) = capability.sample.as_ref().filter(|_| capability.id == asked) {
            let module = sample.file.trim_end_matches(".rs");
            edits.push(Edit::Mod { file: greetings(), name: module.to_owned(), public: !sample.controller });
            if sample.controller {
                edits.push(Edit::Register {
                    module: named(greetings(), "GreetingsModule"),
                    statement: format!("m.controller::<{module}::{}>();", sample.ty),
                    before: later
                        .iter()
                        .filter_map(|other| other.sample.as_ref())
                        .map(|other| format!("{}::{}", other.file.trim_end_matches(".rs"), other.ty))
                        .collect(),
                });
            }
            edits.push(Edit::Create {
                file: format!("src/greetings/{}", sample.file),
                content: template(&format!("greetings/{}", sample.file))?.to_owned(),
            });
        }
        for extra in &capability.files {
            let module = extra.path.strip_prefix("src/").and_then(|path| path.strip_suffix(".rs")).filter(|name| !name.contains('/'));
            if let Some(name) = module {
                edits.push(Edit::Mod { file: main(), name: name.to_owned(), public: false });
            }
            let content = render(template(&extra.template)?, &[("version", VERSION)])?;
            edits.push(Edit::Create { file: extra.path.clone(), content });
        }
    }
    Ok(edits)
}
