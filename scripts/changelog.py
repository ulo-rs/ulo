#!/usr/bin/env python3
"""Keeps CHANGELOG.md.

    changelog.py check                     the file's shape and, on a pull request, its entry
    changelog.py release VERSION DATE      date the Unreleased section
    changelog.py notes VERSION             one section, for a GitHub release
    changelog.py --self-test

On a pull request `check` reads PR_TITLE and PR_BODY, and compares the checkout, which is the merge
commit, with its first parent, so it needs a fetch depth of 2.
"""

import datetime
import os
import re
import subprocess
import sys
from pathlib import Path

FILE = "CHANGELOG.md"
BREAKS = "ci/semver-breaks.txt"
REPOSITORY = "https://github.com/ulo-rs/ulo"
GROUPS = ("Added", "Changed", "Deprecated", "Removed", "Fixed", "Security")
# Title types whose changes to a crate's sources reach no user, unless the title carries `!`.
QUIET = ("docs", "test", "ci", "chore", "refactor")

HEADING = re.compile(r"^## \[(?P<name>[^\]]+)\](?: - (?P<date>\S+))?$")
LINK = re.compile(r"^\[(?P<name>[^\]]+)\]: \S+$")
OPT_OUT = re.compile(r"^Changelog: none, \S", re.MULTILINE)
# A line that begins a block of its own, so it continues no line above it.
BLOCK = re.compile(r"\s*([-*+] |\d+\. |#{1,6} |```|\||>)")


def sections(text):
    """`[(name, date, body)]` in file order, the link definitions left out."""
    found = []
    for line in text.splitlines():
        heading = HEADING.match(line)
        if heading:
            found.append((heading["name"], heading["date"], []))
        elif found and not LINK.match(line):
            found[-1][2].append(line)
    return [(name, date, "\n".join(body).strip()) for name, date, body in found]


def links(text):
    return {m["name"]: m.string for m in map(LINK.match, text.splitlines()) if m}


def unreleased(text):
    return next((body for name, _, body in sections(text) if name == "Unreleased"), "")


def shape(text, version):
    """What is wrong with the file, read alone."""
    problems = []
    found = sections(text)
    defined = links(text)
    for line in text.splitlines():
        if line.startswith("## ") and not HEADING.match(line):
            problems.append(f"`{line}` is not `## [Unreleased]` or `## [version] - date`")
        if line.startswith("### ") and line[4:] not in GROUPS:
            problems.append(f"`{line}` is not one of {', '.join(GROUPS)}")
    if not found or found[0][0] != "Unreleased":
        problems.append("the first section is not `## [Unreleased]`")
    for name, date, _ in found:
        if name != "Unreleased":
            try:
                datetime.date.fromisoformat(date or "")
            except ValueError:
                problems.append(f"`{name}` has no ISO date")
        if name not in defined:
            problems.append(f"`{name}` has no link definition")
    for number in sorted(set(re.findall(r"\[(#\d+)\](?!:)", text))):
        if number not in defined:
            problems.append(f"`{number}` has no link definition")
    if version not in [name for name, _, _ in found]:
        problems.append(f"the workspace is at {version}, which has no section")
    return problems


def entry(title, body, changed, added_breaks, published, before, after):
    """What is wrong with a pull request's entry: nothing, or one finding."""
    if unreleased(before) != unreleased(after):
        return []
    if added_breaks:
        return [f"the pull request adds a `break` line to {BREAKS} and no entry under `## [Unreleased]` in {FILE}"]
    kind = re.match(r"(\w+)(\([^)]*\))?(!)?:", title)
    if kind and kind[1] in QUIET and not kind[3]:
        return []
    if OPT_OUT.search(body):
        return []
    touched = sorted(
        path for path in changed
        for crate in published
        if path.startswith(f"crates/{crate}/src/") or path == f"crates/{crate}/Cargo.toml"
    )
    if not touched:
        return []
    return [
        f"{touched[0]} changed with no entry under `## [Unreleased]` in {FILE}. "
        "Add one, or write `Changelog: none, <reason>` in the pull request body."
    ]


def release(text, version, date):
    datetime.date.fromisoformat(date)
    if not unreleased(text):
        raise SystemExit("`## [Unreleased]` is empty")
    if version in [name for name, _, _ in sections(text)]:
        raise SystemExit(f"{version} already has a section")
    previous = re.search(rf"^\[Unreleased\]: {re.escape(REPOSITORY)}/compare/v(\S+)\.\.\.HEAD$", text, re.MULTILINE)
    if not previous:
        raise SystemExit("`[Unreleased]` does not link to a comparison with the last tag")
    text = text.replace("## [Unreleased]\n", f"## [Unreleased]\n\n## [{version}] - {date}\n", 1)
    return text.replace(
        previous[0],
        f"[Unreleased]: {REPOSITORY}/compare/v{version}...HEAD\n"
        f"[{version}]: {REPOSITORY}/compare/v{previous[1]}...v{version}",
    )


def unwrap(body):
    """`body` with each wrapped paragraph and list item on one line.

    A GitHub release renders a newline inside one as a line break.
    """
    lines, fenced, open_block = [], False, False
    for line in body.splitlines():
        fence = line.lstrip().startswith("```")
        if open_block and line.strip() and not BLOCK.match(line):
            lines[-1] += " " + line.strip()
            continue
        lines.append(line)
        fenced ^= fence
        open_block = bool(line.strip()) and not fenced and not fence and not re.match(r"#{1,6} |\s*\|", line)
    return "\n".join(lines)


def notes(text, version):
    body = next((body for name, _, body in sections(text) if name == version), None)
    if body is None:
        raise SystemExit(f"{version} has no section")
    used = set(re.findall(r"\[(#\d+)\]", body))
    return "\n".join([unwrap(body), ""] + [line for name, line in links(text).items() if name in used]).rstrip() + "\n"


def git(*args):
    done = subprocess.run(("git", *args), capture_output=True, text=True)
    return done.stdout if done.returncode == 0 else None


def workspace_version():
    manifest = Path("Cargo.toml").read_text()
    table = manifest.split("[workspace.package]", 1)[1]
    return re.search(r'^version = "([^"]+)"', table, re.MULTILINE)[1]


def published_crates():
    return [
        manifest.parent.name
        for manifest in Path("crates").glob("*/Cargo.toml")
        if not re.search(r"^publish = false", manifest.read_text(), re.MULTILINE)
    ]


def check():
    text = Path(FILE).read_text()
    problems = shape(text, workspace_version())
    title = os.environ.get("PR_TITLE")
    if title:
        changed = git("diff", "--name-only", "HEAD^1", "HEAD")
        if changed is None:
            raise SystemExit("HEAD has no first parent to compare with: check out with a fetch depth of 2")
        added = (git("diff", "-U0", "HEAD^1", "HEAD", "--", BREAKS) or "").splitlines()
        problems += entry(
            title,
            os.environ.get("PR_BODY", ""),
            changed.splitlines(),
            [line for line in added if line.startswith("+break ")],
            published_crates(),
            git("show", f"HEAD^1:{FILE}") or "",
            text,
        )
    for problem in problems:
        print(f"changelog: {problem}", file=sys.stderr)
    return 1 if problems else 0


def release_command(version, date):
    path = Path(FILE)
    text = release(path.read_text(), version, date)
    path.write_text(text)
    # A pull request opened before a release and merged after it puts its entry in the released
    # section, and git reports no conflict.
    for name, _, body in sections(text):
        tagged = git("show", f"v{name}:{FILE}")
        if tagged is None:
            continue
        then = next((b for n, _, b in sections(tagged) if n == name), None)
        if then is not None and then != body:
            print(f"changelog: the {name} section differs from the one at v{name}", file=sys.stderr)
    return 0


def self_test():
    good = (
        "# Changelog\n\n## [Unreleased]\n\n## [1.0.0] - 2000-01-02\n\n### Fixed\n\n- x ([#1])\n\n"
        f"[Unreleased]: {REPOSITORY}/compare/v1.0.0...HEAD\n[1.0.0]: {REPOSITORY}/releases/tag/v1.0.0\n"
        f"[#1]: {REPOSITORY}/pull/1\n"
    )
    failures = []

    def expect(what, got, wanted):
        if got != wanted:
            failures.append(f"{what}: {got!r}, not {wanted!r}")

    expect("a good file", shape(good, "1.0.0"), [])
    for what, broken, version in (
        ("an unknown group", good.replace("### Fixed", "### Fixes"), "1.0.0"),
        ("a bad date", good.replace("2000-01-02", "02/01/2000"), "1.0.0"),
        ("a bad heading", good.replace("## [1.0.0] - ", "## 1.0.0 - "), "1.0.0"),
        ("no Unreleased", good.replace("## [Unreleased]\n\n", ""), "1.0.0"),
        ("no version link", good.replace("[1.0.0]: ", "[x]: "), "1.0.0"),
        ("no pull request link", good.replace("[#1]: ", "[#2]: "), "1.0.0"),
        ("a version with no section", good, "1.0.1"),
    ):
        expect(f"{what} is refused", bool(shape(broken, version)), True)

    with_entry = good.replace("## [Unreleased]\n", "## [Unreleased]\n\n### Added\n\n- y\n")
    src = ["crates/a/src/lib.rs"]
    for what, args, refused in (
        ("a feature with no entry", ("feat: y", "", src, [], ["a"], good, good), True),
        ("a manifest change with no entry", ("fix: y", "", ["crates/a/Cargo.toml"], [], ["a"], good, good), True),
        ("a breaking refactor", ("refactor!: y", "", src, [], ["a"], good, good), True),
        ("a break line with an opt-out", ("refactor: y", "Changelog: none, x", [], ["+break a b"], ["a"], good, good), True),
        ("an entry", ("feat: y", "", src, ["+break a b"], ["a"], good, with_entry), False),
        ("a quiet title", ("docs(a): y", "", src, [], ["a"], good, good), False),
        ("an opt-out", ("fix: y", "text\nChangelog: none, internal", src, [], ["a"], good, good), False),
        ("an opt-out with no reason", ("fix: y", "Changelog: none, ", src, [], ["a"], good, good), True),
        ("an unpublished crate", ("fix: y", "", src, [], ["b"], good, good), False),
        ("a crate's tests", ("fix: y", "", ["crates/a/tests/t.rs"], [], ["a"], good, good), False),
    ):
        expect(what, bool(entry(*args)), refused)

    released = release(with_entry, "1.1.0", "2000-02-03")
    expect("a release leaves the file whole", shape(released, "1.1.0"), [])
    expect("a release empties Unreleased", unreleased(released), "")
    expect("a release's notes", notes(released, "1.1.0"), "### Added\n\n- y\n")
    expect("notes carry their links", "[#1]: " in notes(released, "1.0.0"), True)
    for what, wrapped, joined in (
        ("a list item", "- a\n  b\n  (c)\n- d", "- a b (c)\n- d"),
        ("a paragraph", "a\nb\n\nc", "a b\n\nc"),
        ("a nested list", "- a\n  - b\n    c", "- a\n  - b c"),
        ("a heading", "### Fixed\na", "### Fixed\na"),
        ("a code block", "a\n```sh\nb\nc\n```\nd\ne", "a\n```sh\nb\nc\n```\nd e"),
        ("a table", "| a |\n| b |", "| a |\n| b |"),
    ):
        expect(f"unwrapping {what}", unwrap(wrapped), joined)

    try:
        release(good, "1.1.0", "2000-02-03")
        failures.append("a release with nothing to say was allowed")
    except SystemExit:
        pass

    for failure in failures:
        print(f"self-test: {failure}", file=sys.stderr)
    return 1 if failures else 0


def main(argv):
    if argv == ["--self-test"]:
        return self_test()
    if argv == ["check"]:
        return self_test() or check()
    if len(argv) == 3 and argv[0] == "release":
        return release_command(argv[1], argv[2])
    if len(argv) == 2 and argv[0] == "notes":
        print(notes(Path(FILE).read_text(), argv[1]), end="")
        return 0
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
