#!/usr/bin/env python3
"""Fails when a public error leaves a later variant or field a breaking change (DESIGN §10.2): a
public error enum or struct that is not `#[non_exhaustive]` and not listed as closed by design, a
struct variant of a public error enum that is not `#[non_exhaustive]`.

    python3 scripts/error_variants.py check nightly-2026-10-11
    python3 scripts/error_variants.py scan target/doc/ulo.json [more.json ..]
    python3 scripts/error_variants.py --self-test

The rule: a field added to a variant of a public error breaks no caller that destructures it, so
every struct variant of such an enum carries `#[non_exhaustive]`, and code outside the crate
writes `..` beside the fields it names and builds the variant through a constructor.

Which enums the rule covers: every public enum of the crate an error holds or hands out, reached
by any path from a public type that implements `std::error::Error`: the type of a public field or
of a variant's payload, and the argument and return types of a public inherent method, of the
error and of every type reached from it, through `Box`, `Arc`, `Vec`, `Option`, slices,
references, type aliases and any other generic argument, into the other crates scanned beside
it. `FailureReason`, held by `ConnectError`, is covered; so are `WiringError`, handed out by
`WiringErrors::iter`, an enum held by a value struct an error's field names, an enum a reached
type's method returns or takes, and an enum of one crate that an error of another holds.

The rule for a type: every public error is `#[non_exhaustive]`, so a variant or a field added
later breaks no caller, except an enumeration of one operation's outcomes that is closed by
design, which a caller matches in full and wants a compile error from when an outcome is added.
`ci/closed-errors.txt` is the one list of those and of the structs accepted without the attribute
(`allow <path>  # reason`); a listed type the scan does not find unmarked fails the run, so the
list holds no stale entry. A struct with a private field is closed the same way and needs no
line; a struct with none, a unit struct included, can be built and destructured from outside its
crate, so it carries the attribute or a line.

What is an error: a public type of the crate that implements `std::error::Error`, or that is the
`E` of a `Result<_, E>` named by a function's signature, an associated type or a type alias of
the crate (`type Result<T> = core::result::Result<T, E>` included), looking through a type alias
of the crate when `E` is one, wherever the `Result` sits in the signature (`Poll<Result<_, E>>`,
`impl Future<Output = Result<_, E>>`, an argument), and an `E` of another crate scanned beside it
is read as an error of that crate. It is not seen when the `E` is a type parameter, wrapped
(`Box<E>`, `Option<E>`), the argument or the default of a generic alias (`Out<E>`,
`type Res<T, E = X>`), `Self`, or named by a field's type, a bound, a constant or an associated
type that is not a `Result` (`TryFrom::Error`, `FromStr::Err`): a type that is reached only so,
and implements no `Error`, goes unchecked. Functions are read in every impl and trait of the
crate, whatever the impl's self type; an item rustdoc strips (private, or `#[doc(hidden)]`) is
not read. The struct variants of every such error are covered, whether or not it implements
`Error`.

`check` builds the rustdoc JSON of every publishable library crate of the workspace with the
nightly toolchain given, into `CARGO_TARGET_DIR` or `target`, and scans it; `scan` reads JSON
files already built. Both run the self-test first: a planted unmarked variant must be found on
each path of the walk, and a marked one and one held only by a private field must not; an unmarked
error struct must be found in each shape without a private field, and a marked one, one with a
private field and a struct that is no error must not; an unmarked error enum must be found by its
`Error` impl and by each place a `Result`'s `E` is read, and a marked one, a listed one and one
named only as a `Result`'s `T` must not; a stale list line must fail; the exit status of a
planted violation is 1 and of its repair 0; and the struct variant of an error read from a `Result`
alone, and an `E` another crate's signature names, must be found.

Exit status 1 on a finding, 0 on none, 2 on a usage error. Standard library only.
"""

import json
import os
import pathlib
import subprocess
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from public_reach import body, hidden, kind_of, types_in  # noqa: E402

ERROR_TRAIT = (["core", "error", "Error"], ["std", "error", "Error"])
ALLOWED = "ci/closed-errors.txt"
RESULT = ["core", "result", "Result"]


def marked(item):
    return any("non_exhaustive" in str(a) for a in item.get("attrs", []))


def has_private_field(item):
    shape = body(item)["kind"]
    if not isinstance(shape, dict):
        return False
    if "plain" in shape:
        return shape["plain"]["has_stripped_fields"]
    return None in shape["tuple"]


class Crate:
    def __init__(self, doc):
        self.index = doc["index"]
        self.paths = doc["paths"]
        self.name = self.index[str(doc["root"])]["name"]
        self.crates = {str(k): v["name"] for k, v in doc.get("external_crates", {}).items()}
        self.outside = set()
        self.lent = set()
        self.borrowed = frozenset()
        self.errors = None

    def item(self, ident):
        item = self.index.get(str(ident))
        if item is None or item.get("crate_id") != 0 or hidden(item):
            return None
        return item

    def is_error(self, item):
        for impl in body(item).get("impls", []):
            inner = body(self.index.get(str(impl)) or {"inner": {"impl": {}}})
            trait = inner.get("trait") if isinstance(inner, dict) else None
            if trait and (self.paths.get(str(trait["id"])) or {}).get("path") in ERROR_TRAIT:
                return True
        return False

    def path(self, ident):
        place = self.paths.get(str(ident)) or {}
        return "::".join(place.get("path") or [self.name, self.index[str(ident)]["name"]])

    def results_in(self, node, found):
        """Adds to `found` the id of every type that is the `E` of a `Result<_, E>` named anywhere
        in the JSON `node`, a type alias of the crate looked through."""
        if isinstance(node, list):
            for child in node:
                self.results_in(child, found)
        elif isinstance(node, dict):
            path = node.get("resolved_path")
            if path and (self.paths.get(str(path["id"])) or {}).get("path") == RESULT:
                args = [a["type"] for a in ((path.get("args") or {}).get("angle_bracketed") or {}).get("args", [])
                        if isinstance(a, dict) and "type" in a]
                if len(args) == 2 and "resolved_path" in args[1]:
                    ident = args[1]["resolved_path"]["id"]
                    while kind_of(self.index.get(str(ident)) or {"inner": "none"}) == "type_alias":
                        target = body(self.index[str(ident)])["type"]
                        if "resolved_path" not in target:
                            break
                        ident = target["resolved_path"]["id"]
                    found.add(str(ident))
            for child in node.values():
                self.results_in(child, found)

    def error_types(self):
        """The ids of the public enums and structs of the crate that are errors: implementors of
        `Error`, every `E` of a `Result` the crate's signatures, associated types and type aliases
        name, and every type of the crate in `borrowed`, the `(crate, path)` of the `E`s other
        crates' signatures name. The `E`s of other crates this crate names are left in `lent`."""
        if self.errors is not None:
            return self.errors
        found = set()
        for ident, item in self.index.items():
            if item.get("crate_id") != 0 or hidden(item):
                continue
            kind = kind_of(item)
            if kind in ("enum", "struct") and self.is_error(item):
                found.add(str(ident))
            elif kind == "function":
                self.results_in(body(item)["sig"], found)
            elif kind in ("assoc_type", "type_alias"):
                self.results_in(body(item).get("type"), found)
        for ident in found:
            place = self.paths.get(ident) or {}
            if self.item(ident) is None and place.get("crate_id", 0) != 0:
                self.lent.add((self.crates.get(str(place["crate_id"])), tuple(place["path"])))
        found |= {ident for ident, place in self.paths.items()
                  if place.get("crate_id") == 0 and (self.name, tuple(place["path"])) in self.borrowed}
        self.errors = {i for i in found if (item := self.item(i)) is not None and item.get("visibility") == "public"
                       and kind_of(item) in ("enum", "struct")}
        return self.errors

    def open_structs(self):
        """Every public error struct of the crate with no private field and no
        `#[non_exhaustive]`."""
        return [self.path(ident) for ident in sorted(self.error_types(), key=int)
                if kind_of(self.index[ident]) == "struct" and not has_private_field(self.index[ident])
                and not marked(self.index[ident])]

    def open_enums(self):
        """Every public error enum of the crate without `#[non_exhaustive]`."""
        return [self.path(ident) for ident in sorted(self.error_types(), key=int)
                if kind_of(self.index[ident]) == "enum" and not marked(self.index[ident])]

    def held(self, item):
        """The ids of every type `item`'s public fields and variant payloads name, and its public
        inherent methods' argument and return types."""
        inner, found, ids = body(item), [], []
        if kind_of(item) == "type_alias":
            return types_in(inner["type"])
        shape = inner.get("kind")
        if isinstance(shape, dict) and "plain" in shape:
            ids = shape["plain"]["fields"]
        elif isinstance(shape, dict) and "tuple" in shape:
            ids = [i for i in shape["tuple"] if i is not None]
        for variant in inner.get("variants", []):
            vk = body(self.index[str(variant)])["kind"]
            if isinstance(vk, dict) and "tuple" in vk:
                ids += [i for i in vk["tuple"] if i is not None]
            elif isinstance(vk, dict) and "struct" in vk:
                ids += vk["struct"]["fields"]
        for ident in ids:
            field = self.index[str(ident)]
            if field.get("visibility") == "public" or inner.get("variants") is not None:
                found += types_in(body(field))
        for impl in inner.get("impls", []):
            impl = self.index.get(str(impl))
            if impl is None or hidden(impl) or body(impl).get("trait") or body(impl).get("blanket_impl") is not None:
                continue
            for member in body(impl).get("items", []):
                method = self.index[str(member)]
                if kind_of(method) == "function" and method.get("visibility") == "public" and not hidden(method):
                    sig = body(method)["sig"]
                    found += [i for _, ty in sig.get("inputs", []) for i in types_in(ty)]
                    found += types_in(sig["output"]) if sig.get("output") else []
        return found

    def covered(self, seeds=frozenset()):
        """Every covered enum, by id: reached from this crate's errors, or from `seeds`, the
        `(crate, path)` of types other crates' errors reach. What this crate's walk reaches in
        another crate is left in `outside`."""
        queue = sorted(self.error_types(), key=int)
        queue += [ident for ident, place in self.paths.items()
                  if place.get("crate_id") == 0 and (self.name, tuple(place["path"])) in seeds and self.item(ident) is not None]
        seen, enums = set(queue), set()
        while queue:
            ident = queue.pop()
            item = self.index[str(ident)]
            if kind_of(item) == "enum":
                enums.add(str(ident))
            for named in self.held(item):
                local = self.item(named)
                if local is None:
                    place = self.paths.get(str(named)) or {}
                    if place.get("crate_id", 0) != 0 and place.get("kind") in ("enum", "struct", "type_alias"):
                        self.outside.add((self.crates.get(str(place["crate_id"])), tuple(place["path"])))
                    continue
                if str(named) in seen:
                    continue
                if kind_of(local) in ("enum", "struct", "type_alias"):
                    seen.add(str(named))
                    queue.append(str(named))
        return enums

    def findings(self, seeds=frozenset()):
        out = []
        for ident in sorted(self.covered(seeds), key=int):
            item = self.index[ident]
            path = self.path(ident)
            for variant in body(item)["variants"]:
                v = self.index[str(variant)]
                shape = body(v)["kind"]
                if isinstance(shape, dict) and "struct" in shape and not marked(v):
                    out.append(f"{path}::{v['name']}")
        return out


def scan(files):
    """The crates read from the rustdoc JSON `files`."""
    return [Crate(json.loads(pathlib.Path(file).read_text(encoding="utf-8"))) for file in files]


def lend(crates):
    """Hands each crate the `E`s the others' signatures name in it, so `error_types` reads them."""
    for crate in crates:
        crate.error_types()
    lent = frozenset().union(*(crate.lent for crate in crates))
    for crate in crates:
        crate.borrowed, crate.errors = lent, None


def variants(crates):
    """The unmarked variants of every crate, each walk seeded with what the others' walks reach in
    it, until no walk reaches anything new."""
    lend(crates)
    seeds = set()
    while True:
        for crate in crates:
            crate.covered(seeds)
        reached = set().union(*(crate.outside for crate in crates))
        if reached <= seeds:
            return [finding for crate in crates for finding in crate.findings(seeds)]
        seeds |= reached


def publishable_libraries(root):
    meta = json.loads(subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
        cwd=root, check=True, capture_output=True, text=True).stdout)
    out = []
    for package in meta["packages"]:
        if package.get("publish") == []:
            continue
        if any("lib" in target["kind"] for target in package["targets"]):
            out.append(package["name"])
    return sorted(out)


def allowances(text):
    """`{path: line number}` of the `allow <path>  # reason` lines of `text`."""
    allowed = {}
    for number, line in enumerate(text.splitlines(), 1):
        words = line.split("#", 1)[0].split()
        if not words:
            continue
        if words[0] != "allow" or len(words) != 2 or "#" not in line or not line.split("#", 1)[1].strip():
            sys.exit(f"{ALLOWED}:{number}: not `allow <path>  # reason`")
        allowed[words[1]] = number
    return allowed


def judge(crates, allowed):
    """A line for every unmarked variant, every open error struct `allowed` does not name, and
    every allowance for a scanned crate that no struct needs."""
    out = [f"{finding}: a struct variant of a public error enum without `#[non_exhaustive]`"
           for finding in variants(crates)]
    enums = [path for crate in crates for path in crate.open_enums()]
    structs = [path for crate in crates for path in crate.open_structs()]
    found = enums + structs
    out += [f"{path}: a public error enum without `#[non_exhaustive]`; mark it, or list it in {ALLOWED} when it "
            f"enumerates the outcomes of one operation and is closed by design"
            for path in sorted(enums) if path not in allowed]
    out += [f"{path}: a public error struct with no private field and without `#[non_exhaustive]`"
            for path in sorted(structs) if path not in allowed]
    scanned = {crate.name for crate in crates}
    out += [f"{ALLOWED}:{number}: allows `{path}`, which the scan does not find; delete the line"
            for path, number in sorted(allowed.items(), key=lambda entry: entry[1])
            if path.split("::")[0] in scanned and path not in found]
    return out


def check(root, toolchain, skip):
    target = pathlib.Path(os.environ.get("CARGO_TARGET_DIR") or root / "target")
    files = []
    for package in publishable_libraries(root):
        if package in skip:
            continue
        subprocess.run(
            ["cargo", f"+{toolchain}", "rustdoc", "-p", package, "--lib", "--locked", "--all-features", "--",
             "-Z", "unstable-options", "--output-format", "json"],
            cwd=root, check=True,
        )
        files.append(target / "doc" / f"{package.replace('-', '_')}.json")
    return report(root, scan(files))


def status(findings):
    return 1 if findings else 0


def report(root, crates):
    findings = judge(crates, allowances((root / ALLOWED).read_text(encoding="utf-8")))
    for finding in findings:
        print(finding)
    return status(findings)


def sample():
    """`Boom` implements `Error` and holds `Why` in a variant; `Value` is reached only through the
    public field of the struct `Holder`, which `Boom::holder` returns, `Other` only through
    `Why::other`, a method of an enum that is no error, and `Arg` only as the argument of
    `Boom::feed`, inside an `Option`, `Aliased` only through the alias `Alias` in `Boom::Closed`,
    `far::Far` only through `Boom::Closed` in the other crate `far`, and `Loose` only through a
    private field of `Holder`, which the walk does not follow. Each has one unmarked struct
    variant, and `Boom` a marked one too."""
    def enum(ident, name, variants, impls=()):
        return {"id": ident, "crate_id": 0, "name": name, "attrs": [], "visibility": "public",
                "inner": {"enum": {"variants": variants, "impls": list(impls)}}}

    def variant(ident, name, fields, marked=False):
        attrs = ["#[non_exhaustive]"] if marked else []
        return {"id": ident, "crate_id": 0, "name": name, "attrs": attrs, "visibility": "default",
                "inner": {"variant": {"kind": {"struct": {"fields": fields, "has_stripped_fields": False}}}}}

    def field(ident, ty):
        return {"id": ident, "crate_id": 0, "name": f"f{ident}", "attrs": [], "visibility": "default",
                "inner": {"struct_field": ty}}

    def path(ident):
        return {"resolved_path": {"path": "x", "id": ident, "args": None}}

    index = {
        "0": {"id": 0, "crate_id": 0, "name": "top", "attrs": [], "visibility": "public", "inner": {"module": {"items": [1, 20, 30, 40, 60, 70, 80, 81]}}},
        "1": enum(1, "Boom", [2, 3], impls=[10, 11]),
        "2": variant(2, "Open", [4]),
        "3": variant(3, "Closed", [5, 6, 7], marked=True),
        "4": field(4, path(20)),
        "5": field(5, {"primitive": "u32"}),
        "6": field(6, path(80)),
        "7": field(7, path(97)),
        "80": {"id": 80, "crate_id": 0, "name": "Alias", "attrs": [], "visibility": "public",
               "inner": {"type_alias": {"type": path(81), "generics": {"params": [], "where_predicates": []}}}},
        "81": enum(81, "Aliased", [82]),
        "82": variant(82, "Bare", [83]),
        "83": field(83, {"primitive": "i16"}),
        "10": {"id": 10, "crate_id": 0, "name": None, "attrs": [], "visibility": "default",
               "inner": {"impl": {"trait": {"path": "Error", "id": 99, "args": None}, "items": [], "blanket_impl": None}}},
        "11": {"id": 11, "crate_id": 0, "name": None, "attrs": [], "visibility": "default",
               "inner": {"impl": {"trait": None, "items": [12, 13], "blanket_impl": None}}},
        "13": {"id": 13, "crate_id": 0, "name": "feed", "attrs": [], "visibility": "public",
               "inner": {"function": {"sig": {"inputs": [["arg", {"resolved_path": {"path": "Option", "id": 98, "args": {"angle_bracketed": {"args": [{"type": path(60)}], "constraints": []}}}}]], "output": None}}}},
        "60": enum(60, "Arg", [61]),
        "61": variant(61, "Flag", [62]),
        "62": field(62, {"primitive": "bool"}),
        "12": {"id": 12, "crate_id": 0, "name": "holder", "attrs": [], "visibility": "public",
               "inner": {"function": {"sig": {"inputs": [], "output": path(30)}}}},
        "20": enum(20, "Why", [21], impls=[23]),
        "23": {"id": 23, "crate_id": 0, "name": None, "attrs": [], "visibility": "default",
               "inner": {"impl": {"trait": None, "items": [24], "blanket_impl": None}}},
        "24": {"id": 24, "crate_id": 0, "name": "other", "attrs": [], "visibility": "public",
               "inner": {"function": {"sig": {"inputs": [], "output": path(50)}}}},
        "50": enum(50, "Other", [51]),
        "51": variant(51, "Spare", [52]),
        "52": field(52, {"primitive": "u16"}),
        "21": variant(21, "Late", [22]),
        "22": field(22, {"primitive": "u64"}),
        "30": {"id": 30, "crate_id": 0, "name": "Holder", "attrs": [], "visibility": "public",
               "inner": {"struct": {"kind": {"plain": {"fields": [31, 32], "has_stripped_fields": False}}, "impls": []}}},
        "31": {"id": 31, "crate_id": 0, "name": "value", "attrs": [], "visibility": "public", "inner": {"struct_field": path(40)}},
        "32": field(32, path(70)),
        "40": enum(40, "Value", [41]),
        "41": variant(41, "Pair", [42]),
        "42": field(42, {"primitive": "u8"}),
        "70": enum(70, "Loose", [71]),
        "71": variant(71, "Kept", [72]),
        "72": field(72, {"primitive": "i8"}),
    }
    paths = {"1": {"crate_id": 0, "path": ["top", "Boom"], "kind": "enum"},
             "20": {"crate_id": 0, "path": ["top", "Why"], "kind": "enum"},
             "30": {"crate_id": 0, "path": ["top", "Holder"], "kind": "struct"},
             "40": {"crate_id": 0, "path": ["top", "Value"], "kind": "enum"},
             "50": {"crate_id": 0, "path": ["top", "Other"], "kind": "enum"},
             "60": {"crate_id": 0, "path": ["top", "Arg"], "kind": "enum"},
             "70": {"crate_id": 0, "path": ["top", "Loose"], "kind": "enum"},
             "80": {"crate_id": 0, "path": ["top", "Alias"], "kind": "type_alias"},
             "81": {"crate_id": 0, "path": ["top", "Aliased"], "kind": "enum"},
             "97": {"crate_id": 2, "path": ["far", "Far"], "kind": "enum"},
             "98": {"crate_id": 1, "path": ["core", "option", "Option"], "kind": "enum"},
             "99": {"crate_id": 1, "path": ["core", "error", "Error"], "kind": "trait"}}
    return {"root": 0, "index": index, "paths": paths, "external_crates": {"1": {"name": "core"}, "2": {"name": "far"}}}


def sample_far():
    """The crate `far`: `Far`, with one unmarked struct variant, which no error of `far` holds."""
    return {"root": 0, "external_crates": {},
            "index": {"0": {"id": 0, "crate_id": 0, "name": "far", "attrs": [], "visibility": "public", "inner": {"module": {"items": [1]}}},
                      "1": {"id": 1, "crate_id": 0, "name": "Far", "attrs": [], "visibility": "public", "inner": {"enum": {"variants": [2], "impls": []}}},
                      "2": {"id": 2, "crate_id": 0, "name": "Spread", "attrs": [], "visibility": "default",
                            "inner": {"variant": {"kind": {"struct": {"fields": [3], "has_stripped_fields": False}}}}},
                      "3": {"id": 3, "crate_id": 0, "name": "f3", "attrs": [], "visibility": "default", "inner": {"struct_field": {"primitive": "u8"}}}},
            "paths": {"1": {"crate_id": 0, "path": ["far", "Far"], "kind": "enum"}}}


def sample_structs():
    """The crate `shapes`: the error structs `Named`, `Tuple` and `Unit` with no private field, the
    error structs `Marked`, `Hidden` (a private named field) and `Wrapped` (a private tuple field),
    and `Plain`, all fields public and no error."""
    index = {"0": {"id": 0, "crate_id": 0, "name": "shapes", "attrs": [], "visibility": "public",
                   "inner": {"module": {"items": []}}},
             "1": {"id": 1, "crate_id": 0, "name": None, "attrs": [], "visibility": "default",
                   "inner": {"impl": {"trait": {"path": "Error", "id": 99, "args": None}, "items": [], "blanket_impl": None}}}}

    def struct(ident, name, kind, error=True, attrs=()):
        index[str(ident)] = {"id": ident, "crate_id": 0, "name": name, "attrs": list(attrs), "visibility": "public",
                             "inner": {"struct": {"kind": kind, "impls": [1] if error else []}}}

    def plain(stripped):
        return {"plain": {"fields": [], "has_stripped_fields": stripped}}

    index["50"] = {"id": 50, "crate_id": 0, "name": "0", "attrs": [], "visibility": "public",
                   "inner": {"struct_field": {"primitive": "u8"}}}
    struct(10, "Named", plain(False))
    struct(11, "Tuple", {"tuple": [50]})
    struct(12, "Unit", "unit")
    struct(13, "Marked", plain(False), attrs=["non_exhaustive"])
    struct(14, "Hidden", plain(True))
    struct(15, "Wrapped", {"tuple": [50, None]})
    struct(16, "Plain", plain(False), error=False)
    paths = {"99": {"crate_id": 1, "path": ["core", "error", "Error"], "kind": "trait"}}
    return {"root": 0, "index": index, "paths": paths, "external_crates": {"1": {"name": "core"}}}


def sample_kinds():
    """The crate `kinds`: the unmarked enums `ByImpl` (implements `Error`), `ByReturn` (the `E` of a
    function's `Result`), `ByAlias` (the `E` of a type alias's `Result`), `ByAssoc` (the `E` of an
    associated type's `Result`), `Through` (an alias `Hop` stands for the `E`) and `Listed` (implements
    `Error`, and the self-test lists it), and the enums that are no finding: `Marked`, `OkOnly` (the
    `T` of a `Result`) and `Plain`."""
    index = {"0": {"id": 0, "crate_id": 0, "name": "kinds", "attrs": [], "visibility": "public",
                   "inner": {"module": {"items": []}}},
             "1": {"id": 1, "crate_id": 0, "name": None, "attrs": [], "visibility": "default",
                   "inner": {"impl": {"trait": {"path": "Error", "id": 99, "args": None}, "items": [], "blanket_impl": None}}}}

    def enum(ident, name, impls=(), attrs=()):
        index[str(ident)] = {"id": ident, "crate_id": 0, "name": name, "attrs": list(attrs), "visibility": "public",
                             "inner": {"enum": {"variants": [], "impls": list(impls)}}}

    def path(ident, args=()):
        found = {"angle_bracketed": {"args": [{"type": a} for a in args], "constraints": []}} if args else None
        return {"resolved_path": {"path": "x", "id": ident, "args": found}}

    def result(ok, err):
        return path(98, [ok, err])

    def item(ident, name, inner):
        index[str(ident)] = {"id": ident, "crate_id": 0, "name": name, "attrs": [], "visibility": "public", "inner": inner}

    def function(ident, name, output):
        item(ident, name, {"function": {"sig": {"inputs": [], "output": output}}})

    enum(10, "ByImpl", impls=[1])
    enum(11, "ByReturn")
    enum(12, "ByAlias")
    enum(13, "ByAssoc")
    enum(14, "Through")
    enum(15, "Listed", impls=[1])
    enum(16, "Marked", impls=[1], attrs=["#[non_exhaustive]"])
    enum(17, "OkOnly")
    enum(18, "Plain")
    unit = {"primitive": "u8"}
    function(20, "run", result(unit, path(11)))
    item(21, "Outcome", {"type_alias": {"type": result({"generic": "T"}, path(12)), "generics": {"params": [], "where_predicates": []}}})
    item(22, "Output", {"assoc_type": {"type": result(unit, path(13)), "bounds": [], "generics": {"params": [], "where_predicates": []}}})
    item(23, "Hop", {"type_alias": {"type": path(14), "generics": {"params": [], "where_predicates": []}}})
    function(24, "hop", result(unit, path(23)))
    function(25, "fine", result(path(17), unit))
    paths = {"98": {"crate_id": 1, "path": ["core", "result", "Result"], "kind": "enum"},
             "99": {"crate_id": 1, "path": ["core", "error", "Error"], "kind": "trait"}}
    paths |= {str(i): {"crate_id": 0, "path": ["kinds", index[str(i)]["name"]], "kind": "enum"} for i in range(10, 19)}
    return {"root": 0, "index": index, "paths": paths, "external_crates": {"1": {"name": "core"}}}


def sample_reach():
    """The crates `near` and `yonder`, no `Error` impl in either: `near::Shaped`, marked, the `E`
    of `near::shape` and holding the unmarked struct variant `Wide`; and `yonder::Lent`, unmarked,
    which `yonder` names nowhere and `near::lend` returns as its `E`."""
    def path(ident, args=()):
        found = {"angle_bracketed": {"args": [{"type": a} for a in args], "constraints": []}} if args else None
        return {"resolved_path": {"path": "x", "id": ident, "args": found}}

    def result(err):
        return path(98, [{"primitive": "u8"}, err])

    def function(ident, name, output):
        return {"id": ident, "crate_id": 0, "name": name, "attrs": [], "visibility": "public",
                "inner": {"function": {"sig": {"inputs": [], "output": output}}}}

    near = {"0": {"id": 0, "crate_id": 0, "name": "near", "attrs": [], "visibility": "public", "inner": {"module": {"items": []}}},
            "10": {"id": 10, "crate_id": 0, "name": "Shaped", "attrs": ["#[non_exhaustive]"], "visibility": "public",
                   "inner": {"enum": {"variants": [11], "impls": []}}},
            "11": {"id": 11, "crate_id": 0, "name": "Wide", "attrs": [], "visibility": "default",
                   "inner": {"variant": {"kind": {"struct": {"fields": [12], "has_stripped_fields": False}}}}},
            "12": {"id": 12, "crate_id": 0, "name": "f12", "attrs": [], "visibility": "default", "inner": {"struct_field": {"primitive": "u8"}}},
            "20": function(20, "shape", result(path(10))),
            "21": function(21, "lend", result(path(97)))}
    yonder = {"0": {"id": 0, "crate_id": 0, "name": "yonder", "attrs": [], "visibility": "public", "inner": {"module": {"items": [1]}}},
              "1": {"id": 1, "crate_id": 0, "name": "Lent", "attrs": [], "visibility": "public", "inner": {"enum": {"variants": [], "impls": []}}}}
    return [{"root": 0, "index": near, "external_crates": {"1": {"name": "core"}, "2": {"name": "yonder"}},
             "paths": {"10": {"crate_id": 0, "path": ["near", "Shaped"], "kind": "enum"},
                       "97": {"crate_id": 2, "path": ["yonder", "Lent"], "kind": "enum"},
                       "98": {"crate_id": 1, "path": ["core", "result", "Result"], "kind": "enum"}}},
            {"root": 0, "index": yonder, "external_crates": {},
             "paths": {"1": {"crate_id": 0, "path": ["yonder", "Lent"], "kind": "enum"}}}]


def self_test():
    found = variants([Crate(sample()), Crate(sample_far())])
    want = ["far::Far::Spread", "top::Aliased::Bare", "top::Arg::Flag", "top::Boom::Open", "top::Other::Spare",
            "top::Value::Pair", "top::Why::Late"]
    if sorted(found) != want:
        print(f"self-test: expected {want}, found {sorted(found)}", file=sys.stderr)
        return False
    shapes = Crate(sample_structs())
    found, want = sorted(shapes.open_structs()), ["shapes::Named", "shapes::Tuple", "shapes::Unit"]
    if found != want:
        print(f"self-test: expected the open structs {want}, found {found}", file=sys.stderr)
        return False
    allowed = allowances("# a comment\nallow shapes::Unit  # a marker\nallow shapes::Gone  # stale\nallow other::Gone  # not scanned\n")
    judged = [line.split(": ")[0] for line in judge([shapes], allowed)]
    want = ["shapes::Named", "shapes::Tuple", f"{ALLOWED}:3"]
    if judged != want:
        print(f"self-test: expected findings at {want}, found {judged}", file=sys.stderr)
        return False
    kinds = Crate(sample_kinds())
    found, want = sorted(kinds.open_enums()), sorted(f"kinds::{n}" for n in ("ByImpl", "ByReturn", "ByAlias", "ByAssoc", "Through", "Listed"))
    if found != want:
        print(f"self-test: expected the open enums {want}, found {found}", file=sys.stderr)
        return False
    lines = "".join(f"allow {path}  # a reason\n" for path in want)
    plants = [("every unmarked error enum listed", lines, 0, []),
              ("an unlisted unmarked error enum seen as the E of an associated type", lines.replace("allow kinds::ByAssoc", "# "), 1, ["kinds::ByAssoc"]),
              ("one seen as the E of a function", lines.replace("allow kinds::ByReturn", "# "), 1, ["kinds::ByReturn"]),
              ("one seen as the E of an alias", lines.replace("allow kinds::ByAlias", "# "), 1, ["kinds::ByAlias"]),
              ("one seen through an alias standing for the E", lines.replace("allow kinds::Through", "# "), 1, ["kinds::Through"]),
              ("one seen by its Error impl", lines.replace("allow kinds::ByImpl", "# "), 1, ["kinds::ByImpl"]),
              ("a stale list line", lines + "allow kinds::Gone  # stale\n", 1, [f"{ALLOWED}:7"]),
              ("a list line naming a marked enum", lines + "allow kinds::Marked  # stale\n", 1, [f"{ALLOWED}:7"])]
    for name, text, code, at in plants:
        judged = judge([kinds], allowances(text))
        if status(judged) != code or [line.split(": ")[0] for line in judged] != at:
            print(f"self-test: {name}: expected status {code} at {at}, found {status(judged)} at {judged}", file=sys.stderr)
            return False
    judged = [line.split(": ")[0] for line in judge([Crate(doc) for doc in sample_reach()], {})]
    want = ["near::Shaped::Wide", "yonder::Lent"]
    if judged != want:
        print(f"self-test: expected the struct variant of an error read from a `Result` and an `E` lent by another "
              f"crate at {want}, found {judged}", file=sys.stderr)
        return False
    return True


def main(argv):
    if not self_test():
        return 1
    if argv == ["--self-test"]:
        print("self-test passed")
        return 0
    root = pathlib.Path(__file__).resolve().parent.parent
    if len(argv) >= 2 and argv[0] == "check":
        skip = set(argv[argv.index("--skip") + 1:]) if "--skip" in argv else set()
        return check(root, argv[1], skip)
    if len(argv) >= 2 and argv[0] == "scan":
        return report(root, scan(argv[1:]))
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
