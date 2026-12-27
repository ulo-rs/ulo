"""Fails when a published crate's crates.io page or package is missing what its reader needs.

A published crate is a workspace member under `crates/` with no `publish = false`. For each:

- the package holds `LICENSE-MIT` and `LICENSE-APACHE`, byte for byte the root ones, which each
  license requires of every copy, and the crate's own `README.md`, which is its page on crates.io;
- its manifest states the workspace's `license`;
- the README opens with `# <name>`, says `Rust <rust-version> or later`, links
  `https://docs.rs/<name>` if it has a library, and has a `## License` section linking the
  repository's two license files; `ulo`'s gives the floors of every crate instead, as below;
- it names, in backticks, every Cargo feature an application may enable: all of the manifest's but
  `default` and those in `TEST_FEATURES`;
- it has a `## Install` section exactly when `crates/ulo-cli/catalog.toml` gives the crate the
  audience `app` or `extension-author`; a `transitive` crate's names the crate to depend on instead;
- every link is absolute or a `#fragment`, and one into this repository names a path it holds;
- no `rust` block holds a line starting with `# `: rustdoc hides it and crates.io prints it.

The root README is held to the last two rules, and it and `crates/ulo/README.md` name every crate
whose floor is above the workspace's, with that floor.

    python3 scripts/check_crate_pages.py [ROOT]
    python3 scripts/check_crate_pages.py --self-test

Standard library only. Exit status 1 on a finding, 0 on none.
"""

import json
import pathlib
import re
import subprocess
import sys

TEST_FEATURES = {"integration", "conformance-probe", "conformance-http2"}
LICENSE_FILES = ("LICENSE-MIT", "LICENSE-APACHE")
LICENSE_URLS = tuple(f"https://github.com/ulo-rs/ulo/blob/master/{f}" for f in LICENSE_FILES)
FENCE = re.compile(r"^```([^\n]*)\n(.*?)^```\s*$", re.M | re.S)
LINK = re.compile(r"\]\(([^)\s]+)\)")
REPOSITORY = re.compile(r"https://github\.com/ulo-rs/ulo/(?:blob|tree)/master/([^#?]+)")


def outside_fences(text):
    return FENCE.sub("", text)


def shared(text, absolute=True):
    """What every README is held to."""
    found = []
    for info, body in FENCE.findall(text):
        tags = [t for t in re.split(r"[,\s]+", info.strip()) if t]
        if not tags or tags[0] in ("rust", "no_run"):
            for line in body.splitlines():
                if re.match(r"\s*#( |$)", line):
                    found.append(f"a `rust` block prints the hidden line `{line}` on crates.io")
    if absolute:
        for target in LINK.findall(outside_fences(text)):
            if not re.match(r"https://|#", target):
                found.append(f"the link `{target}` is relative; write the whole URL")
    return found


def dead_links(text, exists):
    """Each link to a path of this repository that `exists` denies."""
    paths = [m.group(1) for m in map(REPOSITORY.match, LINK.findall(outside_fences(text))) if m]
    return [f"links `{path}`, which the repository does not hold" for path in paths if not exists(path)]


def page(name, rust, features, audience, text, library=True):
    """Every problem with one published crate's README."""
    found = shared(text)
    prose = outside_fences(text)
    if not text.startswith(f"# {name}\n"):
        found.append(f"does not open with `# {name}`")
    if name != "ulo" and f"Rust {rust} or later" not in re.sub(r"\*\*|\s+", lambda m: "" if m.group() == "**" else " ", prose):
        found.append(f"does not say `Rust {rust} or later`, the manifest's `rust-version`")
    if library and not re.search(rf"https://docs\.rs/{re.escape(name)}(?![\w-])", text):
        found.append(f"links no `https://docs.rs/{name}`")
    section = text.split("\n## License\n")[-1] if "\n## License\n" in text else ""
    for url in LICENSE_URLS:
        if f"({url})" not in section:
            found.append(f"has no `## License` section linking {url}")
    for feature in sorted(set(features) - TEST_FEATURES - {"default"}):
        if f"`{feature}`" not in prose:
            found.append(f"does not name the Cargo feature `{feature}`")
    install = re.search(r"^## Install\s*$", text, re.M) is not None
    if audience == "transitive" and install:
        found.append("has an Install section, and the catalog calls the crate transitive: name the crate to add instead")
    if audience == "transitive" and not re.search(rf"https://crates\.io/crates/(?!{re.escape(name)}\))", prose):
        found.append("links no other crate, and the catalog calls the crate transitive: name the crate to add")
    if audience != "transitive" and not install:
        found.append(f"has no `## Install` section, and the catalog calls the crate `{audience}`")
    return found


def floors(text, workspace, crates):
    """Each crate above the workspace's floor that a front README does not name with its own."""
    prose = re.sub(r"\s+", " ", outside_fences(text))
    bullet = re.search(r"- \*\*Rust [\d.]+\*\*.*?(?= - \*\*|$)", prose)
    said = bullet.group() if bullet else ""
    found = [] if f"**Rust {workspace}**" in said else [f"does not give the workspace's floor, {workspace}"]
    for name, rust in sorted(crates.items()):
        # A version covers every crate listed before it since the last version.
        after = re.search(rf"`{re.escape(name)}`(.*)", said)
        version = re.search(r"\d+\.\d+", after.group(1)) if after else None
        if rust != workspace and (version is None or version.group() != rust):
            found.append(f"does not name `{name}` with its floor, {rust}")
    return found


def audiences(root):
    text = (root / "crates/ulo-cli/catalog.toml").read_text(encoding="utf-8")
    pairs = {}
    for table in re.split(r"^\[\[", text, flags=re.M)[1:]:
        if table.startswith("crate]]"):
            pairs[re.search(r'^name = "([^"]+)"', table, re.M).group(1)] = re.search(r'^audience = "([^"]+)"', table, re.M).group(1)
    return pairs


def cargo(root, *args):
    return subprocess.run(["cargo", *args], cwd=root, check=True, capture_output=True, text=True).stdout


def packaged(root, name):
    return set(cargo(root, "package", "--list", "--allow-dirty", "-p", name).splitlines())


def check(root):
    metadata = json.loads(cargo(root, "metadata", "--no-deps", "--format-version", "1"))
    crates = [p for p in metadata["packages"] if "/crates/" in p["manifest_path"] and p["publish"] != []]
    if not crates:
        sys.exit("check_crate_pages.py: `cargo metadata` lists no published crate")
    audience = audiences(root)
    texts = {f: (root / f).read_bytes() for f in LICENSE_FILES}
    expression = re.search(r'^license = "([^"]+)"', (root / "Cargo.toml").read_text(), re.M).group(1)
    problems = []
    for p in sorted(crates, key=lambda p: p["name"]):
        name, directory = p["name"], pathlib.Path(p["manifest_path"]).parent
        files = packaged(root, name)
        for f, text in texts.items():
            source = directory / f
            if f not in files or not source.is_file() or source.read_bytes() != text:
                problems.append((name, f"its package holds no copy of the root {f}; copy it into the crate's directory"))
        if "LICENSE" in files:
            problems.append((name, "its package holds a `LICENSE` beside the two license files; delete it"))
        if p["license"] != expression:
            problems.append((name, f"its manifest states `{p['license']}`, the workspace `{expression}`"))
        if "README.md" not in files or p["readme"] != "README.md":
            problems.append((name, "its package names no README.md of its own, so its crates.io page is empty"))
            continue
        if name not in audience:
            problems.append((name, "crates/ulo-cli/catalog.toml gives it no audience"))
            continue
        text = (directory / "README.md").read_text(encoding="utf-8")
        library = any({"lib", "proc-macro"} & set(t["kind"]) for t in p["targets"])
        problems += [(name, m) for m in page(name, p["rust_version"], p["features"], audience[name], text, library)]
        problems += [(name, m) for m in dead_links(text, lambda path: (root / path).exists())]
    workspace = re.search(r'^rust-version = "([^"]+)"', (root / "Cargo.toml").read_text(), re.M).group(1)
    above = {p["name"]: p["rust_version"] for p in crates}
    front = (root / "README.md").read_text(encoding="utf-8")
    problems += [("README.md", m) for m in shared(front, absolute=False) + floors(front, workspace, above)]
    ulo = root / "crates/ulo/README.md"
    problems += [("ulo", m) for m in floors(ulo.read_text(encoding="utf-8"), workspace, above)]
    return len(crates), problems


GOOD = f"""# x

What x is, with [its docs](https://docs.rs/x).

## Install

```toml
# a TOML comment is no hidden line
x = "1"
```

## First use

```rust,no_run
#[derive(Debug)]
struct A;
fn main() {{}}
```

## Will it work for me

- **Rust 1.90** or later.
- `tls`: TLS.

## License

MIT or Apache-2.0: [MIT]({LICENSE_URLS[0]}), [Apache]({LICENSE_URLS[1]}).
"""
# Each must be refused.
BAD = {
    "title": GOOD.replace("# x\n", "# y\n", 1),
    "floor": GOOD.replace("1.90", "1.88"),
    "docs link": GOOD.replace("docs.rs/x", "docs.rs/xy"),
    "mit link": GOOD.replace(f"[MIT]({LICENSE_URLS[0]}), ", ""),
    "apache link": GOOD.replace(f", [Apache]({LICENSE_URLS[1]})", ""),
    "feature": GOOD.replace("`tls`", "tls"),
    "install": GOOD.replace("## Install", "## Setup"),
    "relative link": GOOD.replace("https://docs.rs/x)", "https://docs.rs/x) and [more](docs/more.md)"),
    "indented hidden line": GOOD.replace("#[derive(Debug)]", "    # use a::b;"),
    "hidden line": GOOD.replace("#[derive(Debug)]", "# use a::b;"),
}
FLOORS = "- **Rust 1.88** is the floor. `a` 1.92, `b` and `c` 1.89.\n- **Runtimes:** two.\n"


def self_test():
    args = ("x", "1.90", ["default", "integration", "tls"], "app")
    if page(*args, GOOD):
        sys.exit(f"check_crate_pages.py: self-test: the good README gave {page(*args, GOOD)}")
    for label, text in BAD.items():
        if text == GOOD or not page(*args, text):
            sys.exit(f"check_crate_pages.py: self-test: the {label} violation was not refused")
    linked = "[a](https://github.com/ulo-rs/ulo/tree/master/examples/a)"
    if dead_links(linked, lambda path: path == "examples/a") or not dead_links(linked, lambda path: False):
        sys.exit("check_crate_pages.py: self-test: a link into the repository was judged wrongly")
    lone = GOOD.replace("## Install", "## Setup")
    if not page("x", "1.90", ["tls"], "transitive", lone):
        sys.exit("check_crate_pages.py: self-test: a transitive crate naming no other was not refused")
    if page("x", "1.90", ["tls"], "transitive", lone + "\n[`y`](https://crates.io/crates/y)\n"):
        sys.exit("check_crate_pages.py: self-test: a transitive crate naming another was refused")
    if not page("x", "1.90", ["tls"], "transitive", GOOD):
        sys.exit("check_crate_pages.py: self-test: an Install section on a transitive crate was not refused")
    crates = {"a": "1.92", "b": "1.89", "c": "1.89", "d": "1.88"}
    if floors(FLOORS, "1.88", crates):
        sys.exit(f"check_crate_pages.py: self-test: the right floors gave {floors(FLOORS, '1.88', crates)}")
    for label, wrong in {"moved": {**crates, "b": "1.90"}, "unnamed": {**crates, "d": "1.89"}}.items():
        if not floors(FLOORS, "1.88", wrong):
            sys.exit(f"check_crate_pages.py: self-test: the {label} floor was not refused")


def main(argv):
    self_test()
    if argv == ["--self-test"]:
        print("check_crate_pages.py: self-test passed")
        return 0
    root = pathlib.Path(argv[0]) if argv else pathlib.Path(__file__).resolve().parent.parent
    count, problems = check(root)
    for name, message in problems:
        print(f"{name}: {message}", file=sys.stderr)
    print(f"{count} published crates read, {len(problems)} findings")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
