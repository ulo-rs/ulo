#!/usr/bin/env python3
"""Fails when a published crate's package is missing what the license requires of it.

A published crate is a workspace member under `crates/` with no `publish = false`. Each one's
package holds `LICENSE`, byte for byte the root one, which the MIT license requires of every copy.
Cargo packages only what a crate's own directory holds, so each directory carries a copy.

    check_crate_pages.py [ROOT]
    check_crate_pages.py --self-test

Standard library only. Exit status 1 on a finding, 0 on none.
"""

import json
import pathlib
import subprocess
import sys


def license_holds(files, text, root_text):
    """Whether a package listing `files`, whose `LICENSE` reads `text`, carries the root license."""
    return "LICENSE" in files and text == root_text


def cargo(root, *args):
    return subprocess.run(["cargo", *args], cwd=root, check=True, capture_output=True, text=True).stdout


def check(root):
    metadata = json.loads(cargo(root, "metadata", "--no-deps", "--format-version", "1"))
    crates = [p for p in metadata["packages"] if "/crates/" in p["manifest_path"] and p["publish"] != []]
    if not crates:
        sys.exit("check_crate_pages.py: `cargo metadata` lists no published crate")
    root_text = (root / "LICENSE").read_bytes()
    problems = []
    for p in sorted(crates, key=lambda p: p["name"]):
        name, directory = p["name"], pathlib.Path(p["manifest_path"]).parent
        files = set(cargo(root, "package", "--list", "--allow-dirty", "-p", name).splitlines())
        source = directory / "LICENSE"
        if not license_holds(files, source.read_bytes() if source.is_file() else None, root_text):
            problems.append((name, "its package holds no copy of the root LICENSE; copy it into the crate's directory"))
    return len(crates), problems


def self_test():
    if not license_holds({"LICENSE"}, b"MIT", b"MIT"):
        sys.exit("check_crate_pages.py: self-test: a copy of the license was refused")
    for label, (files, text) in {"unpackaged": (set(), b"MIT"), "absent": ({"LICENSE"}, None),
                                 "other text": ({"LICENSE"}, b"BSD")}.items():
        if license_holds(files, text, b"MIT"):
            sys.exit(f"check_crate_pages.py: self-test: the {label} license was not refused")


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
