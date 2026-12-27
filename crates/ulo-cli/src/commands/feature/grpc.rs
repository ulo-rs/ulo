//! What a feature's gRPC handlers need beyond a Rust file: its `.proto`, a build script that
//! compiles it, and no name the project's protos already hold.

use std::path::Path;

use anyhow::{Context, Result, bail};
use heck::{ToSnakeCase, ToUpperCamelCase};
use proc_macro2::{TokenStream, TokenTree};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use super::super::{compose, is_keyword};

/// The file a feature's service is declared in.
pub(super) fn proto_file(snake: &str) -> String {
    format!("proto/{snake}.proto")
}

/// The Rust name `ulo-build` gives the message `name`: prost's casing, which lowers an acronym.
pub(super) fn message(name: &str) -> String {
    name.to_upper_camel_case()
}

/// The module `ulo-build` writes the method markers of the service `name` in.
pub(super) fn marker_module(name: &str) -> String {
    // tonic-build's casing of the name prost-build gives the service.
    let name = message(name);
    let mut chars = name.chars().peekable();
    let mut module = String::new();
    while let Some(c) = chars.next() {
        module.push(c.to_ascii_lowercase());
        if chars.peek().is_some_and(|next| next.is_uppercase()) {
            module.push('_');
        }
    }
    module
}

/// The names of the messages the `.proto` declares beside the entity's.
pub(super) fn messages(crud: bool) -> &'static [&'static str] {
    match crud {
        true => &["ListRequest", "ListReply", "FindRequest", "CreateRequest", "UpdateRequest", "DeleteRequest"],
        false => &["ListRequest", "ListReply"],
    }
}

/// Refuses a feature whose name prost-build would not keep as a package: it names the generated
/// file in its own snake case, `r#mod.v1.rs` for `mod_.v1`, which `include_proto!` then misses.
pub(super) fn package(snake: &str) -> Result<()> {
    if snake.to_snake_case() != snake || is_keyword(snake) {
        bail!(
            "`{snake}` cannot name the protobuf package of a gRPC feature: use words with one `_` between them, none \
             of them a Rust keyword alone"
        );
    }
    Ok(())
}

/// Refuses a feature whose `.proto` would take a file or a package that one under `root` holds
/// already. A service of the feature's name in another package has paths of its own and is left
/// alone.
pub(super) fn free(root: &Path, snake: &str) -> Result<()> {
    let file = proto_file(snake);
    if root.join(&file).exists() {
        bail!("{file} already exists; choose another name");
    }
    let mut found = Vec::new();
    protos(root, &mut found)?;
    found.sort();
    for path in found {
        let shown = path.strip_prefix(root).unwrap_or(&path).display().to_string();
        let text = std::fs::read_to_string(&path).with_context(|| format!("Failed to read {shown}"))?;
        let words = words(&text);
        for pair in words.windows(2) {
            let (keyword, name) = (pair[0].as_str(), pair[1].as_str());
            if keyword == "package" && (name == snake || name == format!("{snake}.v1")) {
                bail!("{shown} already declares `package {name};`; choose another name");
            }
        }
    }
    Ok(())
}

/// Every `.proto` of the package at `dir`: not those under `target/`, a hidden directory or
/// another package.
fn protos(dir: &Path, found: &mut Vec<std::path::PathBuf>) -> Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("Failed to read {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_dir() {
            let skipped = name.starts_with('.') || name == "target" || name == "node_modules";
            if !skipped && !path.join("Cargo.toml").is_file() {
                protos(&path, found)?;
            }
        } else if name.ends_with(".proto") {
            found.push(path);
        }
    }
    Ok(())
}

/// The words of a `.proto` outside its comments and strings, a dotted name being one word.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        match c {
            '/' if chars.peek() == Some(&'/') => {
                chars.by_ref().find(|&c| c == '\n');
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                chars.by_ref().find(|&c| std::mem::replace(&mut last, c) == '*' && c == '/');
            }
            '"' | '\'' => {
                let mut escaped = false;
                chars.by_ref().find(|&next| {
                    let ends = next == c && !escaped;
                    escaped = next == '\\' && !escaped;
                    ends
                });
            }
            _ => {}
        }
    }
    words.extend((!word.is_empty()).then_some(word));
    words
}

/// What the project's build script does with a new file under `proto/`.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Script {
    /// There is none, and cargo runs `build.rs` once it exists.
    Absent,
    /// It compiles the file.
    Compiles,
    /// It would leave the file out, so the handlers would include code nothing generates.
    Misses { file: String, why: String },
}

/// Reads the build script cargo runs for the manifest, for the new file `proto`.
///
/// Two scripts are known to compile it: one that calls `ulo_build` on every `.proto` under
/// `proto/`, as the script `ulo new` writes does, and one that hands `compile` a list naming
/// `proto`. Whether the call runs is not read: a script that returns before it is accepted.
pub(super) fn script(root: &Path, manifest: &toml::Table, proto: &str) -> Result<Script> {
    let named = manifest.get("package").and_then(|package| package.get("build"));
    let file = match named {
        None | Some(toml::Value::Boolean(true)) => "build.rs",
        Some(toml::Value::String(path)) => path.as_str(),
        Some(_) => {
            let why = "`package.build` keeps cargo from running one build script".to_owned();
            return Ok(Script::Misses { file: "Cargo.toml".to_owned(), why });
        }
    };
    let misses = |why: &str| Ok(Script::Misses { file: file.to_owned(), why: why.to_owned() });
    if !root.join(file).is_file() {
        return match file {
            "build.rs" => Ok(Script::Absent),
            _ => misses("`package.build` names it, and it does not exist"),
        };
    }
    let text = std::fs::read_to_string(root.join(file)).with_context(|| format!("Failed to read {file}"))?;
    let Ok(parsed) = syn::parse_file(&text) else { return misses("does not parse") };
    let tokens: TokenStream = match text.parse() {
        Ok(tokens) => tokens,
        Err(_) => return misses("does not parse"),
    };
    if !holds(tokens.clone(), &|tree| matches!(tree, TokenTree::Ident(ident) if ident == "ulo_build")) {
        return misses("does not call `ulo_build`, which writes the types the handlers name");
    }
    let calls = compile_calls(&text, &parsed);
    if calls.iter().any(|call| !call.elsewhere && names(call, proto)) || compiles_every_proto(&text, &parsed, &calls)? {
        return Ok(Script::Compiles);
    }
    if !calls.is_empty() && calls.iter().all(|call| call.elsewhere) {
        return misses("writes the generated code to an `out_dir`, and the handlers include it from `OUT_DIR`");
    }
    misses(&format!("is not known to compile {proto}"))
}

fn holds(tokens: TokenStream, is: &dyn Fn(&TokenTree) -> bool) -> bool {
    tokens.into_iter().any(|tree| match &tree {
        TokenTree::Group(group) => holds(group.stream(), is),
        tree => is(tree),
    })
}

/// Whether a call compiles what the template's `protos` function finds under `proto/`, and that
/// function is the template's.
fn compiles_every_proto(text: &str, file: &syn::File, calls: &[Call]) -> Result<bool> {
    let template = compose::template("grpc/build.rs")?;
    let parsed = syn::parse_file(template).context("the build script template does not parse")?;
    let same = finder(template, &parsed).is_some_and(|theirs| finder(text, file).is_some_and(|ours| ours == theirs));
    let wanted = r#"&protos(Path::new("proto"))?"#.parse::<TokenStream>().map(|tokens| tokens.to_string());
    Ok(same && wanted.is_ok_and(|wanted| calls.iter().any(|call| !call.elsewhere && call.files.to_string() == wanted)))
}

/// The signature and body of the function `protos`, without its comments.
fn finder(text: &str, file: &syn::File) -> Option<String> {
    let found = file.items.iter().find_map(|item| match item {
        syn::Item::Fn(item) if item.sig.ident == "protos" => Some(item),
        _ => None,
    })?;
    tokens(text, found.sig.span().byte_range().start..found.block.span().byte_range().end)
}

fn tokens(text: &str, range: std::ops::Range<usize>) -> Option<String> {
    text.get(range)?.parse::<TokenStream>().ok().map(|tokens| tokens.to_string())
}

/// A `.compile(files, ..)` call of the build script.
struct Call {
    /// The first argument.
    files: TokenStream,
    /// What the names in the first argument are bound to.
    bound: Vec<TokenStream>,
    /// Whether the builder it is called on has an `out_dir`, where `include_proto!` does not look.
    elsewhere: bool,
}

/// Whether the call's list, or a variable or constant it is given, spells `proto`.
fn names(call: &Call, proto: &str) -> bool {
    let spelled = |tree: &TokenTree| {
        let TokenTree::Literal(literal) = tree else { return false };
        syn::parse_str::<syn::LitStr>(&literal.to_string()).is_ok_and(|value| value.value().trim_start_matches("./") == proto)
    };
    std::iter::once(&call.files).chain(&call.bound).any(|tokens| holds(tokens.clone(), &spelled))
}

fn compile_calls(text: &str, file: &syn::File) -> Vec<Call> {
    #[derive(Default)]
    struct Found<'ast> {
        calls: Vec<&'ast syn::ExprMethodCall>,
        bindings: Vec<(&'ast syn::Ident, &'ast syn::Expr)>,
    }
    impl<'ast> Visit<'ast> for Found<'ast> {
        fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
            if node.method == "compile" {
                self.calls.push(node);
            }
            visit::visit_expr_method_call(self, node);
        }
        fn visit_local(&mut self, node: &'ast syn::Local) {
            let pattern = match &node.pat {
                syn::Pat::Type(typed) => &*typed.pat,
                pattern => pattern,
            };
            if let (syn::Pat::Ident(name), Some(init)) = (pattern, &node.init) {
                self.bindings.push((&name.ident, &init.expr));
            }
            visit::visit_local(self, node);
        }
        fn visit_item_const(&mut self, node: &'ast syn::ItemConst) {
            self.bindings.push((&node.ident, &node.expr));
        }
        fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
            self.bindings.push((&node.ident, &node.expr));
        }
    }
    let source = |span: proc_macro2::Span| text.get(span.byte_range())?.parse::<TokenStream>().ok();
    let mut found = Found::default();
    found.visit_file(file);
    let call = |node: &&syn::ExprMethodCall| {
        let files = source(node.args.first()?.span())?;
        let given = |name: &syn::Ident| holds(files.clone(), &|tree| matches!(tree, TokenTree::Ident(ident) if ident == name));
        let bound = found.bindings.iter().filter(|(name, _)| given(name)).filter_map(|(_, value)| source(value.span())).collect();
        let mut builder = &*node.receiver;
        let mut elsewhere = false;
        while let syn::Expr::MethodCall(setting) = builder {
            elsewhere |= setting.method == "out_dir";
            builder = &setting.receiver;
        }
        Some(Call { files, bound, elsewhere })
    };
    found.calls.iter().filter_map(call).collect()
}

/// What to write in `file` so that it compiles `proto`.
pub(super) fn by_hand(file: &str, proto: &str) -> String {
    match file {
        "Cargo.toml" => format!("  Cargo.toml\n    a `package.build` script that compiles {proto} with `ulo_build`\n"),
        file => format!(
            "  {file}\n    \"{proto}\" among the files `compile` is given, or a call of its own in `main`:\n    \
             ulo_build::configure().build_client(false).compile(&[\"{proto}\"], &[\"proto\"])?;\n"
        ),
    }
}
