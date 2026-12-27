//! Where an edit goes in `Cargo.toml` or a configuration file. `toml_edit` supplies the positions;
//! the text is inserted into the file as written, which a `toml_edit` round trip would not keep.

use std::ops::Range;

use toml_edit::{Document, Item, TableLike, Value};

use super::Table;
use super::text::{Splice, line_before, line_end};

type Doc<'a> = Document<&'a str>;

pub(super) fn parses(text: &str) -> Result<(), String> {
    Document::parse(text).map(drop).map_err(|error| error.to_string())
}

fn parse(text: &str) -> Result<Doc<'_>, String> {
    Document::parse(text).map_err(|error| format!("does not parse: {error}"))
}

/// Where the last value under `item` ends.
fn end_of(item: &Item) -> usize {
    match item {
        Item::Table(table) => table.iter().map(|(_, item)| end_of(item)).max().unwrap_or(0),
        _ => item.span().map_or(0, |span| span.end),
    }
}

/// The entries written under a `[table]` header, not those with a header of their own.
fn entries(table: &toml_edit::Table) -> Vec<(&str, Range<usize>)> {
    let mut found: Vec<(&str, Range<usize>)> = table
        .iter()
        .filter(|(_, item)| !matches!(item, Item::Table(table) if !table.is_dotted()) && !item.is_array_of_tables())
        .filter_map(|(name, item)| {
            let start = table.key(name)?.span()?.start;
            Some((name, start..end_of(item).max(start)))
        })
        .collect();
    found.sort_by_key(|(_, span)| span.start);
    found
}

/// The table at the dotted `path` that has a `[..]` header. `Ok(None)` when nothing is there.
fn section<'a>(document: &'a Doc<'_>, path: &str) -> Result<Option<&'a toml_edit::Table>, String> {
    let mut table = document.as_table();
    for segment in path.split('.') {
        match table.get(segment) {
            None => return Ok(None),
            Some(Item::Table(next)) if !next.is_dotted() => table = next,
            Some(_) => return Err(format!("`{path}` is not written as a `[{path}]` section")),
        }
    }
    Ok((!table.is_implicit()).then_some(table))
}

/// A line for the end of `table`'s own entries.
fn append(text: &str, table: &toml_edit::Table, line: &str) -> Splice {
    let header = table.span().map_or(0, |span| span.end);
    let last = entries(table).iter().map(|(_, span)| span.end).max().unwrap_or(header);
    Splice::insert(line_end(text, last), format!("\n{line}"))
}

/// A whole `[section]` block, in front of the header starting at `at`, or at the end.
fn block(text: &str, at: Option<usize>, block: &str) -> Splice {
    match at.map(|at| line_before(text, at, "#").unwrap_or(at)) {
        Some(at) => Splice::insert(at, format!("{block}\n\n")),
        None => {
            let gap = match text {
                "" => "",
                text if text.ends_with("\n\n") || text.ends_with("\n\r\n") => "",
                text if text.ends_with('\n') => "\n",
                _ => "\n\n",
            };
            Splice::insert(text.len(), format!("{gap}{block}\n"))
        }
    }
}

fn features(value: &Item) -> Vec<&str> {
    let features = value.as_table_like().and_then(|table| table.get("features")).and_then(Item::as_array);
    features.map(|array| array.iter().filter_map(Value::as_str).collect()).unwrap_or_default()
}

pub(super) fn dependency(text: &str, table: Table, line: &str) -> Result<Vec<Splice>, String> {
    let wanted = parse(line)?;
    let (name, spec) = wanted.iter().next().ok_or_else(|| format!("`{line}` names no crate"))?;
    let document = parse(text)?;
    let table = table.name();
    let whole = || -> Result<Vec<Splice>, String> {
        let dev = section(&document, "dev-dependencies")?.and_then(toml_edit::Table::span);
        Ok(vec![block(text, dev.map(|span| span.start), &format!("[{table}]\n{line}"))])
    };
    match document.as_table().get(table) {
        None => whole(),
        Some(Item::Table(found)) if !found.is_dotted() => {
            let package = |item: &Item| item.as_table_like().and_then(|spec| spec.get("package")).and_then(Item::as_str).map(str::to_owned);
            if let Some((alias, _)) = found.iter().find(|(alias, item)| *alias != name && package(item).as_deref() == Some(name)) {
                return Err(format!("`{name}` is already a dependency under the name `{alias}`"));
            }
            if let Some(existing) = found.get(name) {
                if package(existing).is_some_and(|package| package != name) {
                    return Err(format!("`{name}` is the name of another package here"));
                }
                if existing.as_table_like().and_then(|spec| spec.get("optional")).and_then(Item::as_bool) == Some(true) {
                    return Err(format!("`{name}` is an optional dependency here"));
                }
                let has = features(existing);
                let missing: Vec<&str> = features(spec).into_iter().filter(|feature| !has.contains(feature)).collect();
                return match missing.is_empty() {
                    true => Ok(Vec::new()),
                    false => Err(format!("`{name}` is a dependency without the feature `{}`", missing.join("`, `"))),
                };
            }
            // Only `[dependencies.x]` headers, and none of the table's own to put a line under.
            if found.is_implicit() {
                return whole();
            }
            let written = entries(found);
            let sorted = written.windows(2).all(|pair| pair[0].0 <= pair[1].0);
            let later = written.iter().find(|(other, _)| sorted && *other > name);
            Ok(vec![match later {
                Some((_, span)) => Splice::insert(line_before(text, span.start, "#").unwrap_or(span.start), format!("{line}\n")),
                None => append(text, found, line),
            }])
        }
        Some(_) => Err(format!("`{table}` is not written as a `[{table}]` section")),
    }
}

pub(super) fn rust_version(text: &str, version: &str) -> Result<Vec<Splice>, String> {
    let number = |version: &str| -> Option<Vec<u32>> {
        let mut parts = version.split('.').map(|part| part.parse().ok()).collect::<Option<Vec<u32>>>()?;
        parts.resize(3, 0);
        Some(parts)
    };
    let wanted = number(version).ok_or_else(|| format!("`{version}` is not a Rust version"))?;
    let document = parse(text)?;
    let package: Option<&dyn TableLike> = document.as_table().get("package").and_then(Item::as_table_like);
    let package = package.ok_or("there is no `[package]`")?;
    let Some(declared) = package.get("rust-version") else { return Ok(Vec::new()) };
    let found = declared.as_str().and_then(number).zip(declared.span());
    let (found, span) = found.ok_or("`rust-version` is not written as a version here")?;
    Ok(match found < wanted {
        true => vec![Splice { range: span, text: format!("\"{version}\"") }],
        false => Vec::new(),
    })
}

pub(super) fn setting(text: &str, path: &str, key: &str, value: &str, before: &[String]) -> Result<Vec<Splice>, String> {
    let document = parse(text)?;
    let line = format!("{key} = {}", Value::from(value).to_string().trim());
    if let Some(table) = section(&document, path)? {
        return Ok(match table.contains_key(key) {
            true => Vec::new(),
            false => vec![append(text, table, &line)],
        });
    }
    let mut later = Vec::new();
    for other in before {
        if let Ok(Some(table)) = section(&document, other) {
            later.extend(table.span().map(|span| span.start));
        }
    }
    Ok(vec![block(text, later.into_iter().min(), &format!("[{path}]\n{line}"))])
}
