//! Insertions into an existing project's Rust and TOML files.
//!
//! An [`Edit`] is computed against the text of the file it names and only inserts; `rust-version`
//! is the one value replaced. [`Staged::stage`] takes a batch whole or not at all, holding the
//! result in memory, and [`Staged::commit`] writes it. A [`Refusal`] carries the lines of every
//! edit of the batch, to be added by hand.
//!
//! A `before` list places a new entry in front of the first existing one that starts with any of
//! its markers, and at the end when none does. A caller passes the entries that come later in the
//! catalog, so that the result does not depend on the order two pieces were added in. Markers are
//! compared with whitespace, comments and trailing commas removed. A marker may not match an entry
//! the caller adds itself, such as a line two capabilities share.

mod config;
mod rust;
mod text;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub(crate) use rust::{root_module, test_only, written_out};

/// The manifest table a dependency line goes in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Table {
    Dependencies,
    BuildDependencies,
}

impl Table {
    fn name(self) -> &'static str {
        match self {
            Table::Dependencies => "dependencies",
            Table::BuildDependencies => "build-dependencies",
        }
    }
}

/// The module a registration goes into.
#[derive(Clone, Debug)]
pub(crate) enum ModuleAt {
    /// The type `main` passes to `ulo_runtime_tokio::run` or `App::builder`, followed through
    /// `main`'s `use` to the file that declares it.
    Root { main: String },
    /// The module `name` in `file`.
    Named { file: String, name: String },
    /// The one module `file` declares.
    #[cfg_attr(not(test), expect(dead_code, reason = "no command registers in an unnamed module yet"))]
    Only { file: String },
}

/// One thing to add to a project. Every path is relative to the project's root, with `/` between
/// its parts. An edit whose content the file already holds changes nothing.
#[derive(Clone, Debug)]
pub(crate) enum Edit {
    /// A new file. An existing file with other content is refused.
    Create { file: String, content: String },
    /// A line of `Cargo.toml`, `name = ..`, placed by name when the table's names are sorted and
    /// last otherwise. A crate the table already has is left as written, and refused when it
    /// lacks a feature `line` asks for.
    Dependency { table: Table, line: String },
    /// `package.rust-version`, raised to `version` when it is lower. A manifest that declares
    /// none is left alone.
    RustVersion { version: String },
    /// `key = "value"` under `[section]`, the section added when absent. An existing key keeps
    /// its value. `before` names sections.
    Config { file: String, section: String, key: String, value: String, before: Vec<String> },
    /// The `key: String` setting at `path` below the struct `root`: each missing segment adds a
    /// field and the struct `<Segment>Config` it holds. `before` names fields.
    Settings { file: String, root: String, path: Vec<String>, key: String, before: Vec<String> },
    /// `mod name;`, or `pub mod name;` when `public`, placed by name when the file's `mod` lines
    /// are sorted and after the last one otherwise. A `mod name;` the file has is left as written.
    Mod { file: String, name: String, public: bool },
    /// A server, in the second argument of `ulo_runtime_tokio::run` or in a `.bind(..)` before
    /// `.listen()`. `before` markers are matched against server expressions.
    Server { file: String, expr: String, before: Vec<String> },
    /// `m.import(..)`, `m.controller::<..>()`, `m.export::<..>()` or `m.reexport::<..>()`, added
    /// to the module's `register` or, for a `#[module(..)]` struct, to the matching list.
    /// `before` markers are matched against the argument of every such registration, whatever its
    /// kind, so that a re-export goes in front of the import it would otherwise follow.
    Register { module: ModuleAt, statement: String, before: Vec<String> },
}

impl Edit {
    /// The file the edit names, and what a person adds to it by hand.
    pub(crate) fn by_hand(&self) -> (String, String) {
        match self {
            Edit::Create { file, content } => (file.clone(), format!("a new file holding:\n{}", content.trim_end())),
            Edit::Dependency { table, line } => ("Cargo.toml".into(), format!("in [{}]: {line}", table.name())),
            Edit::RustVersion { version } => ("Cargo.toml".into(), format!("rust-version = \"{version}\", or higher")),
            Edit::Config { file, section, key, value, .. } => (file.clone(), format!("[{section}]\n{key} = \"{value}\"")),
            Edit::Settings { file, root, path, key, .. } => {
                (file.clone(), format!("the setting `{key}: String` at `{}` in `{root}`", path.join(".")))
            }
            Edit::Mod { file, name, public } => (file.clone(), rust::module_declaration(name, *public)),
            Edit::Server { file, expr, .. } => (file.clone(), format!("the server {expr}")),
            Edit::Register { module, statement, .. } => {
                let file = match module {
                    ModuleAt::Root { .. } => "the root module".to_owned(),
                    ModuleAt::Named { file, name } => format!("{file}, `{name}`"),
                    ModuleAt::Only { file } => file.clone(),
                };
                (file, statement.clone())
            }
        }
    }
}

/// What one edit did to the staged project.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Change {
    /// The file, relative to the root.
    pub(crate) file: String,
    /// Whether anything was inserted; `false` when the file already held it.
    pub(crate) changed: bool,
}

/// Why a batch was not staged.
#[derive(Debug)]
pub(crate) struct Refusal {
    /// Each file an edit could not be placed in, and why.
    pub(crate) reasons: Vec<(String, String)>,
    /// Every edit of the batch as lines to add by hand.
    pub(crate) by_hand: Vec<(String, String)>,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (file, reason) in &self.reasons {
            writeln!(f, "{file}: {reason}")?;
        }
        writeln!(f, "Nothing was written. Add these by hand:")?;
        for (file, lines) in &self.by_hand {
            writeln!(f, "  {file}")?;
            for line in lines.lines() {
                writeln!(f, "    {line}")?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for Refusal {}

#[derive(Clone, Debug)]
struct Staging {
    /// The text on disk when the file was first read; `None` for a new file.
    original: Option<String>,
    text: String,
}

/// A project with edits held in memory.
#[derive(Clone, Debug)]
pub(crate) struct Staged {
    /// `None` for a project held in memory alone, which reads nothing from disk.
    root: Option<PathBuf>,
    files: BTreeMap<String, Staging>,
}

impl Staged {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Staged { root: Some(root.into()), files: BTreeMap::new() }
    }

    /// A project that is not on disk yet, whose files are `files`.
    pub(crate) fn over(files: impl IntoIterator<Item = (String, String)>) -> Self {
        let files = files.into_iter().map(|(file, text)| (file, Staging { original: None, text })).collect();
        Staged { root: None, files }
    }

    /// The staged text of `file`; `None` when the project has no such file.
    pub(crate) fn read(&self, file: &str) -> Result<Option<String>> {
        self.text(file).map_err(|reason| anyhow::anyhow!("{file} {reason}"))
    }

    /// The file that declares `module`; `None` when `main` does not name it.
    pub(crate) fn module_file(&self, module: &ModuleAt) -> Option<String> {
        self.find_module(module).ok().map(|(file, _)| file)
    }

    /// Refuses an edited file that cannot be replaced as one: a read-only one, which the rename
    /// would overwrite, and two names of one file, of which the second would undo the first.
    pub(crate) fn check(&self) -> Result<()> {
        let Some(root) = &self.root else { return Ok(()) };
        let mut seen: BTreeMap<PathBuf, &str> = BTreeMap::new();
        for (file, _) in self.files.iter().filter(|(_, staging)| staging.original.is_some()) {
            let path = fs::canonicalize(root.join(file)).with_context(|| format!("Failed to find {file}"))?;
            let metadata = fs::metadata(&path).with_context(|| format!("Failed to read {file}"))?;
            if metadata.permissions().readonly() {
                bail!("{file} is read-only; nothing was written");
            }
            if let Some(other) = seen.insert(path, file) {
                bail!("{other} and {file} are one file; nothing was written");
            }
        }
        Ok(())
    }

    /// Every file read or written so far, with its text, by path.
    pub(crate) fn into_files(self) -> impl Iterator<Item = (String, String)> {
        self.files.into_iter().map(|(file, staging)| (file, staging.text))
    }

    /// Adds `edits` in order, each seeing the ones before it. When any is refused, the staged
    /// project is as it was before the call.
    pub(crate) fn stage(&mut self, edits: &[Edit]) -> Result<Vec<Change>, Refusal> {
        let before = self.files.clone();
        let mut changes = Vec::new();
        let mut reasons: Vec<(String, String)> = Vec::new();
        for edit in edits {
            match self.apply(edit) {
                Ok(change) => changes.push(change),
                Err((file, reason)) => {
                    let found = (file, reason);
                    if !reasons.contains(&found) {
                        reasons.push(found);
                    }
                }
            }
        }
        if reasons.is_empty() {
            return Ok(changes);
        }
        self.files = before;
        Err(Refusal { reasons, by_hand: edits.iter().map(Edit::by_hand).collect() })
    }

    /// The staged text of `file`, or the text on disk when no edit has read it.
    fn text(&self, file: &str) -> Result<Option<String>, String> {
        // Two spellings of one path would be staged as two files, and the second would undo the first.
        if file.split(['/', '\\']).any(|part| matches!(part, "" | "." | "..")) || Path::new(file).is_absolute() {
            return Err("is not a plain path below the project".into());
        }
        if let Some(staging) = self.files.get(file) {
            return Ok(Some(staging.text.clone()));
        }
        let Some(root) = &self.root else { return Ok(None) };
        match fs::read_to_string(root.join(file)) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("cannot be read: {error}")),
        }
    }

    fn apply(&mut self, edit: &Edit) -> Result<Change, (String, String)> {
        let mut module_name = None;
        let file = match edit {
            Edit::Create { file, content } => return self.create(file, content),
            Edit::Dependency { .. } | Edit::RustVersion { .. } => "Cargo.toml".to_owned(),
            Edit::Config { file, .. }
            | Edit::Settings { file, .. }
            | Edit::Mod { file, .. }
            | Edit::Server { file, .. } => file.clone(),
            Edit::Register { module, .. } => {
                let (file, name) = self.find_module(module)?;
                module_name = name;
                file
            }
        };
        let refused = |reason: String| (file.clone(), reason);
        let text = self.editable(&file)?;
        let toml = matches!(edit, Edit::Dependency { .. } | Edit::RustVersion { .. } | Edit::Config { .. });
        let place = |text: &str| match edit {
            Edit::Dependency { table, line } => config::dependency(text, *table, line),
            Edit::RustVersion { version } => config::rust_version(text, version),
            Edit::Config { section, key, value, before, .. } => config::setting(text, section, key, value, before),
            Edit::Settings { root, path, key, before, .. } => rust::settings(text, root, path, key, before),
            Edit::Mod { name, public, .. } => rust::module_line(text, name, *public),
            Edit::Server { expr, before, .. } => rust::server(text, expr, before),
            Edit::Register { statement, before, .. } => rust::register(text, module_name.as_deref(), statement, before),
            Edit::Create { .. } => unreachable!("returned above"),
        };
        let splices = place(&text).map_err(refused)?;
        if splices.is_empty() {
            return Ok(Change { file, changed: false });
        }
        let edited = text::splice(&text, splices);
        let parsed = if toml { config::parses(&edited) } else { rust::parses(&edited) };
        parsed.map_err(|error| refused(format!("the edited file would not parse: {error}")))?;
        // Text inserted into a comment, a string or another item parses and adds nothing.
        if !place(&edited).is_ok_and(|again| again.is_empty()) {
            return Err(refused("the edit would not take effect where it goes".into()));
        }
        let original = match self.files.get(&file) {
            Some(staging) => staging.original.clone(),
            None => Some(text),
        };
        self.files.insert(file.clone(), Staging { original, text: edited });
        Ok(Change { file, changed: true })
    }

    /// The text of a file an edit reads, which must exist and carry no byte-order mark: `syn`
    /// strips one and reports every offset without it.
    fn editable(&self, file: &str) -> Result<String, (String, String)> {
        let refused = |reason: &str| (file.to_owned(), reason.to_owned());
        let text = self.text(file).map_err(|reason| refused(&reason))?.ok_or_else(|| refused("does not exist"))?;
        match text.starts_with('\u{feff}') {
            true => Err(refused("starts with a byte-order mark")),
            false => Ok(text),
        }
    }

    fn create(&mut self, file: &str, content: &str) -> Result<Change, (String, String)> {
        let refused = |reason: String| (file.to_owned(), reason);
        match self.text(file).map_err(refused)? {
            Some(text) if text == content => Ok(Change { file: file.to_owned(), changed: false }),
            Some(_) => Err(refused("already exists".into())),
            None => {
                if file.ends_with(".rs") {
                    rust::parses(content).map_err(|error| refused(format!("the new file would not parse: {error}")))?;
                    let twin = match file.strip_suffix("/mod.rs") {
                        Some(module) => format!("{module}.rs"),
                        None => format!("{}/mod.rs", file.trim_end_matches(".rs")),
                    };
                    if self.files.contains_key(&twin) || self.root.as_ref().is_some_and(|root| root.join(&twin).exists()) {
                        return Err(refused(format!("`{twin}` already holds this module")));
                    }
                }
                self.files.insert(file.to_owned(), Staging { original: None, text: content.to_owned() });
                Ok(Change { file: file.to_owned(), changed: true })
            }
        }
    }

    /// The file that declares `module`, and the module's name unless the file holds only one.
    fn find_module(&self, module: &ModuleAt) -> Result<(String, Option<String>), (String, String)> {
        let main = match module {
            ModuleAt::Named { file, name } => return Ok((file.clone(), Some(name.clone()))),
            ModuleAt::Only { file } => return Ok((file.clone(), None)),
            ModuleAt::Root { main } => main,
        };
        let refused = |reason: String| (main.clone(), reason);
        let text = self.editable(main)?;
        let (name, segments) = rust::root_module(&text).map_err(refused)?;
        if segments.is_empty() {
            return Ok((main.clone(), Some(name)));
        }
        // Joined as text: a staged file is found by the name an edit gives it, on every platform.
        let source = main.rsplit_once('/').map_or(String::new(), |(source, _)| format!("{source}/"));
        let path = format!("{source}{}", segments.join("/"));
        [format!("{path}.rs"), format!("{path}/mod.rs")]
            .into_iter()
            .find(|file| self.files.contains_key(file) || self.root.as_ref().is_some_and(|root| root.join(file).is_file()))
            .map(|file| (file, Some(name)))
            .ok_or_else(|| refused(format!("the root module's file, `{path}.rs`, does not exist")))
    }

    /// Writes the new files, then replaces each edited one through a temporary file and a rename.
    /// Nothing is written when an edited file changed on disk since it was read. A failure puts
    /// the edited files back and removes what was created.
    pub(crate) fn commit(self) -> Result<()> {
        let root = self.root.as_deref().context("a project held in memory has nowhere to be written")?;
        self.check()?;
        for (file, staging) in &self.files {
            if let Some(original) = &staging.original {
                let now = fs::read_to_string(root.join(file)).with_context(|| format!("Failed to read {file}"))?;
                if now != *original {
                    bail!("{file} changed while the edits were computed; nothing was written");
                }
            }
        }
        let mut undo = Undo::default();
        let written = self.write(root, &mut undo);
        if let Err(error) = written {
            let left = undo.run();
            return Err(match left.is_empty() {
                true => error.context("nothing was changed"),
                false => error.context(format!("these could not be put back: {}", left.join(", "))),
            });
        }
        Ok(())
    }

    fn write(&self, root: &Path, undo: &mut Undo) -> Result<()> {
        for (file, staging) in self.files.iter().filter(|(_, staging)| staging.original.is_none()) {
            let path = root.join(file);
            let missing: Vec<PathBuf> = path
                .ancestors()
                .skip(1)
                .take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists())
                .map(Path::to_path_buf)
                .collect();
            for dir in missing.into_iter().rev() {
                fs::create_dir(&dir).with_context(|| format!("Failed to create directory {}", dir.display()))?;
                undo.dirs.push(dir);
            }
            let mut out = fs::File::create_new(&path).with_context(|| format!("Failed to create {file}"))?;
            undo.created.push(path);
            out.write_all(staging.text.as_bytes()).with_context(|| format!("Failed to write {file}"))?;
        }
        for (file, staging) in &self.files {
            let Some(original) = &staging.original else { continue };
            // A symlink is followed, so the rename replaces the file it names and keeps the link.
            let path = fs::canonicalize(root.join(file)).with_context(|| format!("Failed to find {file}"))?;
            replace(&path, &staging.text).with_context(|| format!("Failed to write {file}"))?;
            undo.edited.push((path, original.clone()));
        }
        Ok(())
    }
}

/// Writes `text` beside `path` and renames it over `path`, with `path`'s permissions.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = path.with_file_name(format!(".{name}.ulo-{}", std::process::id()));
    let mut out = fs::File::create_new(&temporary)?;
    let written = out
        .write_all(text.as_bytes())
        .and_then(|()| out.set_permissions(fs::metadata(path)?.permissions()))
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// What a failed commit has done so far.
#[derive(Default)]
struct Undo {
    dirs: Vec<PathBuf>,
    created: Vec<PathBuf>,
    edited: Vec<(PathBuf, String)>,
}

impl Undo {
    /// The paths that could not be restored.
    fn run(self) -> Vec<String> {
        let mut left = Vec::new();
        for (path, original) in &self.edited {
            if replace(path, original).is_err() {
                left.push(path.display().to_string());
            }
        }
        for path in &self.created {
            if fs::remove_file(path).is_err() {
                left.push(path.display().to_string());
            }
        }
        for dir in self.dirs.iter().rev() {
            if fs::remove_dir(dir).is_err() {
                left.push(dir.display().to_string());
            }
        }
        left
    }
}
