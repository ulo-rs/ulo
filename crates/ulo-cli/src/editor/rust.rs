//! Where an edit goes in a Rust file, found with `syn` and written as insertions into its text.
//! Items under `#[cfg(test)]` and test functions are not searched.

use std::ops::Range;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use super::text::{List, Splice, indent, indented, is_later, line_before, line_end, line_start, squash};

/// The most servers one tuple given to `run` holds.
const SERVERS: usize = 8;

pub(super) fn parses(text: &str) -> Result<(), String> {
    syn::parse_file(text).map(drop).map_err(|error| error.to_string())
}

/// The file parsed, with offsets that are offsets into `text`.
fn parse(text: &str) -> Result<syn::File, String> {
    // `syn` strips a shebang line and reports every offset without it. `#![` is an inner
    // attribute and is kept.
    if text.strip_prefix("#!").is_some_and(|rest| !rest.trim_start().starts_with('[')) {
        return Err("starts with a `#!` line".into());
    }
    syn::parse_file(text).map_err(|error| format!("does not parse: {error}"))
}

fn range(node: &impl Spanned) -> Range<usize> {
    node.span().byte_range()
}

fn source<'a>(text: &'a str, node: &impl Spanned) -> &'a str {
    &text[range(node)]
}

fn one<T>(mut found: Vec<T>, what: &str) -> Result<T, String> {
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(format!("no {what} found")),
        several => Err(format!("{several} places match {what}, and one is needed")),
    }
}

pub(crate) fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let last = attr.path().segments.last().map(|segment| segment.ident.to_string());
        let written = attr.meta.path().is_ident("cfg").then(|| match &attr.meta {
            syn::Meta::List(list) => squash(&list.tokens.to_string()),
            _ => String::new(),
        });
        last.as_deref() == Some("test") || written.is_some_and(|cfg| cfg == "test" || cfg.starts_with("all(test"))
    })
}

/// Whether the item or statement is compiled only under some configuration.
fn conditional(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| attr.path().is_ident("cfg"))
}

fn path_names(path: &syn::Path) -> Vec<String> {
    path.segments.iter().map(|segment| segment.ident.to_string()).collect()
}

pub(super) fn module_declaration(name: &str, public: bool) -> String {
    let visibility = if public { "pub " } else { "" };
    format!("{visibility}mod {name};")
}

/// `mod name;` among the file's top-level `mod` lines.
pub(super) fn module_line(text: &str, name: &str, public: bool) -> Result<Vec<Splice>, String> {
    let file = parse(text)?;
    let plain = |ident: &syn::Ident| ident.to_string().trim_start_matches("r#").to_owned();
    let mut lines = Vec::new();
    for item in &file.items {
        let syn::Item::Mod(module) = item else { continue };
        if test_only(&module.attrs) {
            continue;
        }
        if plain(&module.ident) == name {
            if conditional(&module.attrs) {
                return Err(format!("`mod {name}` is under `#[cfg]`"));
            }
            return match module.content {
                None => Ok(Vec::new()),
                Some(_) => Err(format!("`mod {name}` is written inline")),
            };
        }
        if module.content.is_none() {
            lines.push((plain(&module.ident), range(module)));
        }
    }
    let line = module_declaration(name, public);
    if let Some((_, last)) = lines.last() {
        let sorted = lines.windows(2).all(|pair| pair[0].0 <= pair[1].0);
        let later = lines.iter().find(|(existing, _)| sorted && existing.as_str() > name);
        return Ok(vec![match later {
            Some((_, found)) => match line_before(text, found.start, "//") {
                Some(at) => Splice::insert(at, format!("{}{line}\n", indent(text, found.start))),
                None => Splice::insert(found.start, format!("{line} ")),
            },
            None => Splice::insert(line_end(text, last.end), format!("\n{line}")),
        }]);
    }
    let uses = file.items.iter().rfind(|item| matches!(item, syn::Item::Use(_)));
    Ok(vec![match (uses, file.items.first()) {
        (Some(last), _) => Splice::insert(line_end(text, range(last).end), format!("\n\n{line}")),
        (None, Some(first)) => {
            let start = range(first).start;
            Splice::insert(line_before(text, start, "//").unwrap_or(start), format!("{line}\n\n"))
        }
        (None, None) => {
            let newline = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
            Splice::insert(text.len(), format!("{newline}{line}\n"))
        }
    }])
}

/// A `.bind(..)` of the chain `.listen()` ends, outermost last.
struct Bind {
    /// Where the chain before this call ends.
    after: usize,
    dot: usize,
    server: Range<usize>,
}

enum Site<'ast> {
    Run(&'ast syn::Expr),
    Listen { after: usize, dot: usize, binds: Vec<Bind> },
}

#[derive(Default)]
struct Main<'ast> {
    servers: Vec<Site<'ast>>,
    roots: Vec<&'ast syn::Expr>,
}

impl<'ast> Visit<'ast> for Main<'ast> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if !test_only(&node.attrs) {
            visit::visit_item_mod(self, node);
        }
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if !test_only(&node.attrs) {
            visit::visit_item_fn(self, node);
        }
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let syn::Expr::Path(function) = &*node.func {
            let names = path_names(&function.path);
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            match names.as_slice() {
                ["ulo_runtime_tokio", "run"] if node.args.len() == 2 => {
                    self.roots.push(&node.args[0]);
                    self.servers.push(Site::Run(&node.args[1]));
                }
                [.., "App", "builder"] if node.args.len() == 1 => self.roots.push(&node.args[0]),
                _ => {}
            }
        }
        visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if node.method == "listen" && node.args.is_empty() {
            let mut binds = Vec::new();
            let mut chain = &*node.receiver;
            while let syn::Expr::MethodCall(call) = chain {
                if call.method == "bind" && call.args.len() == 1 {
                    let after = range(&*call.receiver).end;
                    binds.push(Bind { after, dot: range(&call.dot_token).start, server: range(&call.args[0]) });
                }
                chain = &call.receiver;
            }
            binds.reverse();
            let after = range(&*node.receiver).end;
            self.servers.push(Site::Listen { after, dot: range(&node.dot_token).start, binds });
        }
        visit::visit_expr_method_call(self, node);
    }
}

fn main_sites(file: &syn::File) -> Main<'_> {
    let mut main = Main::default();
    main.visit_file(file);
    main
}

/// `expr` among the servers `run` is given or the chain `.listen()` ends.
pub(super) fn server(text: &str, expr: &str, before: &[String]) -> Result<Vec<Splice>, String> {
    let file = parse(text)?;
    let site = one(main_sites(&file).servers, "`ulo_runtime_tokio::run(..)` or `.listen()`")?;
    let present = |found: &str| squash(found).starts_with(&squash(expr));
    match site {
        Site::Run(syn::Expr::Tuple(tuple)) => {
            let entries: Vec<Range<usize>> = tuple.elems.iter().map(range).collect();
            if entries.iter().any(|entry| present(&text[entry.clone()])) {
                return Ok(Vec::new());
            }
            if entries.len() >= SERVERS {
                return Err(format!("`run` already has {SERVERS} servers, which is the most it takes"));
            }
            let anchor = entries.iter().position(|entry| is_later(&text[entry.clone()], before));
            let parens = &tuple.paren_token.span;
            let list =
                List { text, open: parens.open().byte_range().start, close: parens.close().byte_range().start, entries };
            Ok(list.insert(expr, anchor))
        }
        Site::Run(single) => {
            let found = range(single);
            let code = &text[found.clone()];
            let mut inner = single;
            while let syn::Expr::Paren(paren) = inner {
                inner = &paren.expr;
            }
            if present(source(text, inner)) {
                return Ok(Vec::new());
            }
            if !builds_one(inner) {
                return Err(format!("`run`'s servers are `{code}`, which may already be a tuple"));
            }
            let first = is_later(code, before);
            let alone = !code.contains('\n')
                && line_before(text, found.start, "//").is_some()
                && matches!(text[found.end..line_end(text, found.end)].trim(), "" | ",");
            let (open, close) = match (alone, first) {
                (true, true) => {
                    let outer = indent(text, found.start);
                    (format!("(\n{outer}    {expr},\n{outer}    "), format!(",\n{outer})"))
                }
                (true, false) => {
                    let outer = indent(text, found.start);
                    (format!("(\n{outer}    "), format!(",\n{outer}    {expr},\n{outer})"))
                }
                (false, true) => (format!("({expr}, "), ")".to_owned()),
                (false, false) => ("(".to_owned(), format!(", {expr})")),
            };
            Ok(vec![Splice::insert(found.start, open), Splice::insert(found.end, close)])
        }
        Site::Listen { after, dot, binds } => {
            if binds.iter().any(|bind| present(&text[bind.server.clone()])) {
                return Ok(Vec::new());
            }
            let later = binds.iter().find(|bind| is_later(&text[bind.server.clone()], before));
            let (after, dot) = later.map_or((after, dot), |bind| (bind.after, bind.dot));
            Ok(vec![match line_before(text, dot, "//") {
                Some(at) => Splice::insert(at, format!("{}.bind({expr})\n", indent(text, dot))),
                None => Splice::insert(after, format!(".bind({expr})")),
            }])
        }
    }
}

/// Whether `expr` is one server: a type's associated function, and any methods on its result. A
/// free function or a variable may hold a tuple, which does not nest in another.
fn builds_one(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::MethodCall(call) => builds_one(&call.receiver),
        syn::Expr::Call(call) => {
            let syn::Expr::Path(function) = &*call.func else { return false };
            let names = path_names(&function.path);
            names.iter().rev().nth(1).is_some_and(|name| name.starts_with(|c: char| c.is_ascii_uppercase()))
        }
        _ => false,
    }
}

/// The type path the root module value `expr` names: `AppModule::new(config)`, `AppModule`,
/// `AppModule(config)`, `AppModule { .. }`.
fn type_of(expr: &syn::Expr) -> Option<Vec<String>> {
    let capital = |name: &String| name.starts_with(|c: char| c.is_ascii_uppercase());
    match expr {
        syn::Expr::Path(path) => {
            let names = path_names(&path.path);
            names.last().is_some_and(capital).then_some(names)
        }
        syn::Expr::Struct(literal) => Some(path_names(&literal.path)),
        syn::Expr::MethodCall(call) => type_of(&call.receiver),
        syn::Expr::Call(call) => {
            let syn::Expr::Path(function) = &*call.func else { return None };
            let mut names = path_names(&function.path);
            if !names.last().is_some_and(capital) {
                names.pop();
            }
            names.last().is_some_and(capital).then_some(names)
        }
        _ => None,
    }
}

/// The path `use` gives `name`, if one does.
fn used(tree: &syn::UseTree, name: &str, path: &mut Vec<String>) -> bool {
    match tree {
        syn::UseTree::Path(segment) => {
            path.push(segment.ident.to_string());
            let found = used(&segment.tree, name, path);
            if !found {
                path.pop();
            }
            found
        }
        syn::UseTree::Name(leaf) => {
            let found = leaf.ident == name;
            if found {
                path.push(name.to_owned());
            }
            found
        }
        syn::UseTree::Group(group) => group.items.iter().any(|tree| used(tree, name, path)),
        syn::UseTree::Rename(_) | syn::UseTree::Glob(_) => false,
    }
}

/// The root module `main` names: its type, and the modules leading to it from `main`'s crate
/// root, empty when `main` declares it.
pub(crate) fn root_module(text: &str) -> Result<(String, Vec<String>), String> {
    let file = parse(text)?;
    let mut roots: Vec<Vec<String>> = Vec::new();
    for root in main_sites(&file).roots {
        let found = type_of(root).ok_or_else(|| format!("the root module is `{}`, and its type is not written there", source(text, root)))?;
        if !roots.contains(&found) {
            roots.push(found);
        }
    }
    let mut path = one(roots, "root module given to `ulo_runtime_tokio::run(..)` or `App::builder(..)`")?;
    if path.len() == 1 {
        let name = path[0].clone();
        for item in &file.items {
            if let syn::Item::Use(item) = item {
                let mut through = Vec::new();
                if used(&item.tree, &name, &mut through) {
                    path = through;
                    break;
                }
            }
        }
    }
    let name = path.pop().unwrap_or_default();
    path.retain(|segment| segment != "crate" && segment != "self");
    Ok((name, path))
}

/// What a registration statement adds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Import,
    Controller,
    Export,
    Reexport,
}

/// The kind and argument of `m.import(E)`, `m.controller::<T>()`, `m.export::<T>()` or
/// `m.reexport::<T>()`, and the receiver's name.
fn registration<'a>(text: &'a str, statement: &syn::Stmt) -> Option<(Kind, &'a str, String)> {
    let syn::Stmt::Expr(syn::Expr::MethodCall(call), _) = statement else { return None };
    let syn::Expr::Path(receiver) = &*call.receiver else { return None };
    let receiver = receiver.path.get_ident()?.to_string();
    let turbofish = || match &call.turbofish.as_ref()?.args.first()? {
        syn::GenericArgument::Type(ty) => Some(source(text, ty)),
        _ => None,
    };
    let (kind, argument) = match call.method.to_string().as_str() {
        "import" if call.args.len() == 1 => (Kind::Import, source(text, &call.args[0])),
        "controller" => (Kind::Controller, turbofish()?),
        "export" => (Kind::Export, turbofish()?),
        "reexport" => (Kind::Reexport, turbofish()?),
        _ => return None,
    };
    Some((kind, argument, receiver))
}

/// A module found in a file.
enum Found<'ast> {
    Impl { name: String, register: &'ast syn::ImplItemFn },
    Attribute { name: String, attr: &'ast syn::Attribute },
}

/// The top-level `impl Module` blocks, and the `#[module]` structs that have none.
fn modules(file: &syn::File) -> Vec<Found<'_>> {
    let mut found = Vec::new();
    for item in &file.items {
        let syn::Item::Impl(block) = item else { continue };
        let is_module = block.trait_.as_ref().and_then(|(_, path, _)| path.segments.last()).is_some_and(|last| last.ident == "Module");
        let syn::Type::Path(ty) = &*block.self_ty else { continue };
        let (true, false, Some(name)) = (is_module, test_only(&block.attrs), ty.path.segments.last()) else { continue };
        for item in &block.items {
            if let syn::ImplItem::Fn(register) = item
                && register.sig.ident == "register"
            {
                found.push(Found::Impl { name: name.ident.to_string(), register });
            }
        }
    }
    for item in &file.items {
        let syn::Item::Struct(item) = item else { continue };
        let name = item.ident.to_string();
        if test_only(&item.attrs) || found.iter().any(|module| matches!(module, Found::Impl { name: other, .. } if *other == name)) {
            continue;
        }
        let attr = item.attrs.iter().find(|attr| attr.path().segments.last().is_some_and(|last| last.ident == "module"));
        if let Some(attr) = attr {
            found.push(Found::Attribute { name, attr });
        }
    }
    found
}

/// `statement` in the `register` of `module`, or its argument in the `#[module]` list it names.
pub(super) fn register(text: &str, name: Option<&str>, statement: &str, before: &[String]) -> Result<Vec<Splice>, String> {
    let parsed: syn::Stmt = syn::parse_str(statement).map_err(|error| format!("`{statement}` is not a statement: {error}"))?;
    // Offsets of a parsed fragment are offsets into the fragment.
    let (kind, argument, _) = registration(statement, &parsed)
        .ok_or_else(|| format!("`{statement}` is not an import, a controller or an export"))?;
    let file = parse(text)?;
    let mut found = modules(&file);
    if let Some(name) = name {
        found.retain(|module| match module {
            Found::Impl { name: other, .. } | Found::Attribute { name: other, .. } => other == name,
        });
    }
    let what = name.map_or_else(|| "module".to_owned(), |name| format!("module `{name}`"));
    match one(found, &what)? {
        Found::Impl { register, .. } => in_register(text, register, statement, kind, argument, before),
        Found::Attribute { attr, .. } => in_attribute(text, attr, kind, argument, before),
    }
}

fn in_register(
    text: &str,
    register: &syn::ImplItemFn,
    statement: &str,
    kind: Kind,
    argument: &str,
    before: &[String],
) -> Result<Vec<Splice>, String> {
    let param = register.sig.inputs.iter().nth(1).and_then(|input| match input {
        syn::FnArg::Typed(typed) => match &*typed.pat {
            syn::Pat::Ident(ident) => Some(ident.ident.to_string()),
            _ => None,
        },
        syn::FnArg::Receiver(_) => None,
    });
    let param = param.ok_or("`register` does not name its `ModuleDef`")?;
    let statements = &register.block.stmts;
    let existing: Vec<Option<(Kind, &str)>> = statements
        .iter()
        .map(|found| registration(text, found).filter(|(.., receiver)| *receiver == param).map(|(kind, argument, _)| (kind, argument)))
        .collect();
    let matches = |found: &Option<(Kind, &str)>, test: &dyn Fn(&str) -> bool| {
        found.is_some_and(|(other, code)| other == kind && test(code))
    };
    if let Some(at) = existing.iter().position(|found| matches(found, &|code| squash(code) == squash(argument))) {
        if let syn::Stmt::Expr(syn::Expr::MethodCall(call), _) = &statements[at]
            && conditional(&call.attrs)
        {
            return Err(format!("`{argument}` is registered under `#[cfg]`"));
        }
        return Ok(Vec::new());
    }
    let anchor = existing.iter().position(|found| found.is_some_and(|(_, code)| is_later(code, before)));

    let statement = match statement.strip_prefix("m.") {
        Some(rest) => format!("{param}.{rest}"),
        None => statement.to_owned(),
    };
    let open = register.block.brace_token.span.open().byte_range().start;
    let close = register.block.brace_token.span.close().byte_range().start;
    let outer = indent(text, range(&register.sig).start);
    let body = statements
        .first()
        .map(range)
        .filter(|first| line_before(text, first.start, "//").is_some())
        .map_or_else(|| format!("{outer}    "), |first| indent(text, first.start).to_owned());
    let lines = indented(&statement, &body);

    if let Some(found) = anchor.map(|index| range(&statements[index])) {
        return Ok(vec![match line_before(text, found.start, "//") {
            Some(at) => Splice::insert(at, format!("{lines}\n")),
            None => Splice::insert(found.start, format!("{statement} ")),
        }]);
    }
    let mut splices = Vec::new();
    let last = statements.last();
    // A line after a `return` the body ends with would never run.
    if let Some(syn::Stmt::Expr(syn::Expr::Return(_), _)) = last
        && let Some(found) = last.map(range)
    {
        return Ok(vec![match line_before(text, found.start, "//") {
            Some(at) => Splice::insert(at, format!("{lines}\n")),
            None => Splice::insert(found.start, format!("{statement} ")),
        }]);
    }
    // A block needs no `;` to be followed by a statement.
    if let Some(syn::Stmt::Expr(expr, None)) = last
        && !matches!(
            expr,
            syn::Expr::Block(_) | syn::Expr::ForLoop(_) | syn::Expr::If(_) | syn::Expr::Loop(_) | syn::Expr::Match(_) | syn::Expr::Unsafe(_) | syn::Expr::While(_)
        )
    {
        splices.push(Splice::insert(range(expr).end, ";"));
    }
    let one_line = line_start(text, open) == line_start(text, close);
    splices.push(match (line_before(text, close, "//"), last) {
        (Some(_), _) if !one_line => Splice::insert(line_start(text, close), format!("{lines}\n")),
        (_, Some(last)) => Splice::insert(range(last).end, format!(" {statement}")),
        (_, None) => Splice::insert(open + 1, format!("\n{lines}\n{outer}")),
    });
    Ok(splices)
}

/// The tokens split at the commas that separate entries: not those inside `<..>`.
fn entries(tokens: TokenStream) -> Vec<Vec<TokenTree>> {
    let mut all = vec![Vec::new()];
    let mut angles = 0usize;
    let mut previous = ' ';
    for token in tokens {
        if let TokenTree::Punct(punct) = &token {
            match punct.as_char() {
                '<' => angles += 1,
                '>' if previous != '-' && previous != '=' => angles = angles.saturating_sub(1),
                ',' if angles == 0 => {
                    all.push(Vec::new());
                    previous = ',';
                    continue;
                }
                _ => {}
            }
            previous = punct.as_char();
        } else {
            previous = ' ';
        }
        if let Some(entry) = all.last_mut() {
            entry.push(token);
        }
    }
    all.retain(|entry| !entry.is_empty());
    all
}

fn span_of(entry: &[TokenTree]) -> Range<usize> {
    let start = entry.first().map_or(0, |token| token.span().byte_range().start);
    let end = entry.last().map_or(0, |token| token.span().byte_range().end);
    start..end
}

/// The entry in the list `kind` belongs to of a `#[module(..)]`.
fn in_attribute(text: &str, attr: &syn::Attribute, kind: Kind, argument: &str, before: &[String]) -> Result<Vec<Splice>, String> {
    // The order `#[module]` registers its lists in, which a new list is placed by.
    const KEYS: [&str; 4] = ["imports", "providers", "controllers", "exports"];
    let (key, entry) = match kind {
        Kind::Import => ("imports", argument.to_owned()),
        Kind::Controller => ("controllers", argument.to_owned()),
        Kind::Export => ("exports", argument.to_owned()),
        Kind::Reexport => ("exports", format!("reexport {argument}")),
    };
    let new_list = format!("{key} = [{entry}]");
    let arguments = match &attr.meta {
        syn::Meta::Path(path) => return Ok(vec![Splice::insert(range(path).end, format!("({new_list})"))]),
        syn::Meta::List(list) => list,
        syn::Meta::NameValue(_) => return Err("`#[module = ..]` is not a form the macro takes".into()),
    };
    let split = entries(arguments.tokens.clone());
    let name_of = |argument: &Vec<TokenTree>| match argument.first() {
        Some(TokenTree::Ident(ident)) => ident.to_string(),
        _ => String::new(),
    };
    if let Some(argument) = split.iter().find(|argument| name_of(argument) == key) {
        let Some(TokenTree::Group(group)) = argument.last() else {
            return Err(format!("`{key}` is not written as a list"));
        };
        if group.delimiter() != Delimiter::Bracket {
            return Err(format!("`{key}` is not written as a list"));
        }
        let found: Vec<Range<usize>> = entries(group.stream()).iter().map(|entry| span_of(entry)).collect();
        if found.iter().any(|other| squash(&text[other.clone()]) == squash(&entry)) {
            return Ok(Vec::new());
        }
        let anchor = found.iter().position(|other| is_later(&text[other.clone()], before));
        let list = List {
            text,
            open: group.span_open().byte_range().start,
            close: group.span_close().byte_range().start,
            entries: found,
        };
        return Ok(list.insert(&entry, anchor));
    }
    let after: &[&str] = KEYS.iter().position(|other| *other == key).map_or(&[], |at| &KEYS[at + 1..]);
    let anchor = split.iter().position(|argument| after.contains(&name_of(argument).as_str()));
    let list = List {
        text,
        open: arguments.delimiter.span().open().byte_range().start,
        close: arguments.delimiter.span().close().byte_range().start,
        entries: split.iter().map(|argument| span_of(argument)).collect(),
    };
    Ok(list.insert(&new_list, anchor))
}

fn pascal(segment: &str) -> String {
    segment
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map(|first| first.to_ascii_uppercase().to_string() + chars.as_str()).unwrap_or_default()
        })
        .collect()
}

fn structs<'a>(file: &'a syn::File, name: &str) -> Vec<&'a syn::ItemStruct> {
    file.items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Struct(item) if item.ident == name && !test_only(&item.attrs) => Some(item),
            _ => None,
        })
        .collect()
}

fn type_name(ty: &syn::Type) -> Option<String> {
    let syn::Type::Path(path) = ty else { return None };
    path.path.get_ident().map(ToString::to_string)
}

/// Where `item` and the structs its fields hold end, so that a sibling's structs follow them.
fn subtree_end(file: &syn::File, item: &syn::ItemStruct, seen: &mut Vec<String>) -> usize {
    seen.push(item.ident.to_string());
    let mut end = range(item).end;
    for name in item.fields.iter().filter_map(|field| type_name(&field.ty)) {
        if !seen.contains(&name)
            && let Some(child) = structs(file, &name).first()
        {
            end = end.max(subtree_end(file, child, seen));
        }
    }
    end
}

/// Whether the file declares or imports `name`.
fn taken(file: &syn::File, name: &str) -> bool {
    file.items.iter().any(|item| match item {
        syn::Item::Struct(item) => item.ident == name,
        syn::Item::Enum(item) => item.ident == name,
        syn::Item::Type(item) => item.ident == name,
        syn::Item::Union(item) => item.ident == name,
        syn::Item::Trait(item) => item.ident == name,
        syn::Item::Use(item) => used(&item.tree, name, &mut Vec::new()),
        _ => false,
    })
}

/// Whether `text` holds a literal of the struct `name` that lists every field. Text that does not
/// parse holds none.
pub(crate) fn written_out(text: &str, name: &str) -> bool {
    let mut literal = Literal { name, in_impl: false, found: false };
    if let Ok(file) = parse(text) {
        literal.visit_file(&file);
    }
    literal.found
}

/// Finds a literal of the struct `name` that lists every field, which a new field would break.
struct Literal<'a> {
    name: &'a str,
    in_impl: bool,
    found: bool,
}

impl<'ast> Visit<'ast> for Literal<'_> {
    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        let outer = std::mem::replace(&mut self.in_impl, type_name(&node.self_ty).as_deref() == Some(self.name));
        visit::visit_item_impl(self, node);
        self.in_impl = outer;
    }

    fn visit_expr_struct(&mut self, node: &'ast syn::ExprStruct) {
        let named = node.path.segments.last().is_some_and(|last| last.ident == self.name || (self.in_impl && last.ident == "Self"));
        self.found |= named && node.rest.is_none();
        visit::visit_expr_struct(self, node);
    }
}

/// The traits `item` derives besides those every settings struct does, as `, A, B`. A struct that
/// derives one needs it of each field's type.
fn other_derives(item: &syn::ItemStruct) -> String {
    let mut others = String::new();
    for attr in item.attrs.iter().filter(|attr| attr.path().is_ident("derive")) {
        let _ = attr.parse_nested_meta(|meta| {
            let path = path_names(&meta.path);
            if !matches!(path.last().map(String::as_str), Some("Clone" | "Debug" | "Default" | "Deserialize")) {
                others.push_str(&format!(", {}", path.join("::")));
            }
            Ok(())
        });
    }
    others
}

/// The setting at `path` below `root`: the first missing field, and the structs under it.
pub(super) fn settings(text: &str, root: &str, path: &[String], key: &str, before: &[String]) -> Result<Vec<Splice>, String> {
    let file = parse(text)?;
    let mut holder = one(structs(&file, root), &format!("struct `{root}`"))?;
    let mut depth = 0;
    let wanted = loop {
        let wanted = path.get(depth).map_or(key, String::as_str);
        let field = holder.fields.iter().find(|field| field.ident.as_ref().is_some_and(|ident| ident == wanted));
        let Some(field) = field else { break wanted };
        if depth == path.len() {
            return Ok(Vec::new());
        }
        let name = type_name(&field.ty).ok_or_else(|| format!("`{wanted}` is not a settings struct"))?;
        holder = one(structs(&file, &name), &format!("struct `{name}`"))?;
        depth += 1;
    };

    let holder_name = holder.ident.to_string();
    let mut literal = Literal { name: &holder_name, in_impl: false, found: false };
    literal.visit_file(&file);
    if literal.found {
        return Err(format!("`{holder_name}` is written out field by field, and a new field would break that"));
    }

    // Full path, since no `use` is added.
    let deserialize = match file.items.iter().any(|item| matches!(item, syn::Item::Use(item) if used(&item.tree, "Deserialize", &mut Vec::new()))) {
        true => "Deserialize",
        false => "serde::Deserialize",
    };
    let rest = &path[depth.min(path.len())..];
    let types: Vec<String> = rest.iter().map(|segment| format!("{}Config", pascal(segment))).collect();
    let mut added = String::new();
    let others = other_derives(holder);
    for (index, name) in types.iter().enumerate() {
        if taken(&file, name) {
            return Err(format!("`{name}` already exists and is not the type of `{}`", rest[index]));
        }
        let field = match types.get(index + 1) {
            Some(next) => format!("pub {}: {next},", rest[index + 1]),
            None => format!("pub {key}: String,"),
        };
        added.push_str(&format!("\n\n#[derive(Clone, Debug, Default, {deserialize}{others})]\npub struct {name} {{\n    {field}\n}}"));
    }
    let ty = types.first().map_or("String", String::as_str);
    let field = format!("pub {wanted}: {ty}");

    let syn::Fields::Named(fields) = &holder.fields else {
        return Err(format!("`{}` has no named fields", holder.ident));
    };
    let close = fields.brace_token.span.close().byte_range().start;
    let open = fields.brace_token.span.open().byte_range().start;
    let named: Vec<&syn::Field> = fields.named.iter().collect();
    let anchor = named
        .iter()
        .position(|found| found.ident.as_ref().is_some_and(|ident| before.contains(&ident.to_string())));
    let mut splices = Vec::new();
    match anchor.map(|index| range(named[index])) {
        Some(found) => splices.push(match line_before(text, found.start, "//") {
            Some(at) => Splice::insert(at, format!("{}{field},\n", indent(text, found.start))),
            None => Splice::insert(found.start, format!("{field}, ")),
        }),
        None => {
            let outer = indent(text, range(&holder.struct_token).start);
            let one_line = line_start(text, open) == line_start(text, close);
            match named.last() {
                Some(last) => {
                    if fields.named.trailing_punct() {
                        match one_line {
                            true => splices.push(Splice::insert(close, format!(" {field} "))),
                            false => splices.push(Splice::insert(line_start(text, close), format!("{}{field},\n", indent(text, range(*last).start)))),
                        }
                    } else if one_line {
                        splices.push(Splice::insert(range(*last).end, format!(", {field}")));
                    } else {
                        splices.push(Splice::insert(range(*last).end, ","));
                        splices.push(Splice::insert(line_start(text, close), format!("{}{field},\n", indent(text, range(*last).start))));
                    }
                }
                None if one_line => splices.push(Splice::insert(close, format!("\n{outer}    {field},\n{outer}"))),
                None => splices.push(Splice::insert(line_start(text, close), format!("{outer}    {field},\n"))),
            }
        }
    }
    if !added.is_empty() {
        // After the structs of the field in front, so that structs stay in the order of the fields.
        let previous = anchor.unwrap_or(named.len()).checked_sub(1).map(|index| named[index]);
        let child = previous.and_then(|field| type_name(&field.ty)).and_then(|name| structs(&file, &name).first().copied());
        let end = child.map_or_else(|| range(holder).end, |child| subtree_end(&file, child, &mut Vec::new()));
        splices.push(Splice::insert(line_end(text, end), added));
    }
    Ok(splices)
}
