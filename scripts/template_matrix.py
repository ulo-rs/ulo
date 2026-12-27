#!/usr/bin/env python3
"""Every project `ulo new` can write, built and tested as a user would.

    python3 scripts/template_matrix.py --list                 # the matrix, one name per line
    python3 scripts/template_matrix.py http grpc rpc-tcp      # the named projects
    python3 scripts/template_matrix.py all                    # every project in the matrix
    python3 scripts/template_matrix.py generate               # `ulo generate` on a fresh http project
    python3 scripts/template_matrix.py grpc-client            # the grpc project generating its client
    python3 scripts/template_matrix.py feature feature-crud   # `ulo generate feature`, then as any project
    python3 scripts/template_matrix.py --self-test            # the checks, run against planted output

The matrix is every transport with no database (`http`, `ws`, `grpc`, `rpc-tcp`, `rpc-udp`,
`rpc-nats`, `rpc-redis`, `rpc-rabbitmq`, `rpc-mqtt`, `rpc-kafka`) and every database on `http`
(`http+sqlx-postgres` and the ten after it), plus `generate`, `grpc-client`, `feature` and `feature-crud`. A database touches `src/infra.rs`,
the manifest and `config/app.toml` only, so the full cross of 120 adds nothing the eleven do not. The names are the `ValueEnum`s of `crates/ulo-cli/src/commands/new.rs`, and `--list`
is checked against the CLI's own `--help` before anything runs.

For each project, in a fresh temporary directory:

 1. `ulo new tm-<name> --transport <t> [--db <d>]`, with the binary built from this workspace.
 2. A `[patch.crates-io]` section appended to the generated `Cargo.toml`, pointing every `ulo-*`
    workspace crate at its directory. The generated manifest pins each one exactly (`=<version>`)
    and none is on crates.io, so the patch is what lets the exact pins resolve to this tree.
 3. `cargo generate-lockfile`. The generated project ships no lockfile, so `--locked` has nothing to
    hold the next two commands to until one exists; generating it once makes `cargo test` and
    `cargo clippy` resolve identically, and the third-party versions are the newest the manifest's
    requirements admit, which is what a user's first build gets.
 4. `cargo test --locked`. The project fails when the output has no `test <name> ... ok` line,
    whatever the exit status: `running 0 tests` exits 0. "Ran a test" is `ran_a_test.py`'s
    definition, the one `unsafe_allowed.py miri` counts with. No `--quiet`: it prints dots in place
    of the lines being counted.
 5. `cargo clippy --all-targets --locked -- -D warnings`.
 6. `cargo fmt --check`: a user's first `cargo fmt` changes nothing `ulo new` wrote.
 7. The built binary is started, since `cargo test` builds the application inside its own runtime and
    never runs `main`. A project that needs no server must write a `listening` line, its `host:port`
    overridden to port 0. A broker transport or a server database, with nothing to reach, must end
    on the error that says so: the server's `failed to bind` or the store's `readiness check of`,
    which come after the wiring and, for a broker, after the link's `prepare`. One that finds a
    server on this machine must listen instead, or, a broker's writing no address, keep running.
    `generate` is not started: it registers controllers for transports its project does not serve,
    which the app refuses. Nor is `grpc-client`, whose `main` is `grpc`'s.
 8. With a database, a provider holding the client `ulo new` says to inject is added to the
    `greetings` feature and `cargo test` run again: the feature sees it through `Infra`'s re-export
    or the wiring test fails.

Steps 6 and 8 are not run on `generate` and `grpc-client`, whose files are edited first.

`generate` writes an http project, runs each of the five kinds of `ulo generate` (controller on both
transports), declares each file with the `mod ..;` line the CLI prints in `src/main.rs`, registers
it with the lines the CLI prints at the end of `AppModule::register`, adds the `Cargo.toml` lines
the CLI says the file needs, then runs steps 3 to 5. The `resolver` kind registers nothing (it is
merged into a query root the project does not have), so its file is dead code and that project's
clippy runs `-D warnings -A dead_code`.

`grpc-client` writes the grpc project, drops `.build_client(false)` from its `build.rs`, the one edit
a user makes to call a service, then runs steps 3 to 5. The template generates no client, and every
other crate that generates one builds against the workspace's lockfile, so this project is where a
client is generated against the newest tonic-build the requirements admit: a tonic-build release
whose client code `ulo-build` cannot bind to `ulo_grpc::tonic` fails here, in a project whose
manifest names no `tonic`, before a user's build script meets it.

`feature` and `feature-crud` write an `http`, a `ws` and an `rpc-tcp` project and run `ulo generate
feature` in each, the second with `--crud`: a `users` feature on the transports the project serves,
which covers HTTP and WebSocket together on `ws`, and there an `orders` feature with `--ws` alone.
Each project then runs steps 3 to 7.

All projects share one target directory (`--target-dir`, `target/template-matrix` by default), so
the framework compiles once per run. Standard library only, and Python 3.9.
"""

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from ran_a_test import count_ran  # noqa: E402  the definition `unsafe_allowed.py` shares

ROOT = Path(__file__).resolve().parent.parent

TRANSPORTS = [
    "http", "ws", "grpc", "rpc-tcp", "rpc-udp", "rpc-nats", "rpc-redis", "rpc-rabbitmq", "rpc-mqtt", "rpc-kafka",
]
DATABASES = [
    "sqlx-postgres", "sqlx-mysql", "sqlx-sqlite", "seaorm-postgres", "seaorm-mysql", "seaorm-sqlite",
    "diesel-postgres", "diesel-mysql", "diesel-sqlite", "mongodb", "redis",
]
GENERATE = "generate"
GRPC_CLIENT = "grpc-client"
FEATURE = "feature"
FEATURE_CRUD = "feature-crud"
# The projects a feature leg writes, and the `ulo generate feature` arguments run in each.
FEATURE_PROJECTS = [
    ("http", [["users"]]),
    ("ws", [["users"], ["orders", "--ws"]]),
    ("rpc-tcp", [["users"]]),
]
# The call in the grpc template's `build.rs` that `grpc-client` removes.
NO_CLIENT = ".build_client(false)"

# What `ulo generate` is run for, as `(kind, name, extra arguments)`; `controller` is run on both
# of its transports.
GENERATED = [
    ("module", "billing", []),
    ("provider", "mailer", []),
    ("controller", "orders", ["--transport", "http"]),
    ("controller", "jobs", ["--transport", "rpc"]),
    ("gateway", "chat", []),
    ("resolver", "catalog", []),
]

COMMAND_TIMEOUT = 3600

# How long a started project has to write `listening`, or to end on the server it cannot reach. Kafka's
# `connect_within` and a store's readiness bound are 30 seconds each, and nothing is written before.
START_WAIT = 60
# The line `run` writes for each address. A link's warning may use the word alone.
LISTENING = re.compile(r"\blistening .*\baddress=")
BROKERS = ["rpc-nats", "rpc-redis", "rpc-rabbitmq", "rpc-mqtt", "rpc-kafka"]


def matrix():
    """Every project name in the matrix."""
    return TRANSPORTS + [f"http+{db}" for db in DATABASES] + [GENERATE, GRPC_CLIENT, FEATURE, FEATURE_CRUD]


def arguments(name):
    """The `ulo new` arguments for the matrix name of a transport, with or without a database."""
    if "+" in name:
        transport, db = name.split("+", 1)
        return ["--transport", transport, "--db", db]
    return ["--transport", name]


def project_name(name):
    return "tm-" + name.replace("+", "-")


class Failure(Exception):
    """A project that did not hold, with what it was doing."""


def run(command, cwd, env, log):
    """Runs `command`, appending its output to `log`, and returns the output and exit status."""
    log.write(f"$ {' '.join(map(str, command))}\n")
    log.flush()
    try:
        done = subprocess.run(
            command, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
            errors="replace", timeout=COMMAND_TIMEOUT,
        )
    except subprocess.TimeoutExpired as expired:
        out = expired.stdout.decode("utf-8", "replace") if isinstance(expired.stdout, bytes) else (expired.stdout or "")
        log.write(out + f"\ntimed out after {COMMAND_TIMEOUT}s\n")
        raise Failure(f"`{' '.join(map(str, command))}` timed out after {COMMAND_TIMEOUT}s")
    log.write(done.stdout + f"\nexit {done.returncode}\n")
    log.flush()
    return done.stdout, done.returncode


def must(command, cwd, env, log):
    out, code = run(command, cwd, env, log)
    if code != 0:
        raise Failure(f"`{' '.join(map(str, command))}` exited {code}")
    return out


def workspace_crates():
    """The `ulo-*` workspace crates and their directories, read from `cargo metadata`."""
    import json

    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
        cwd=ROOT, check=True, capture_output=True, text=True,
    ).stdout
    crates = {}
    for package in json.loads(out)["packages"]:
        if package["name"] == "ulo" or package["name"].startswith("ulo-"):
            crates[package["name"]] = Path(package["manifest_path"]).parent
    return crates


def patch_section(crates):
    lines = ["", "[patch.crates-io]"]
    for name in sorted(crates):
        lines.append(f'{name} = {{ path = "{crates[name]}" }}')
    return "\n".join(lines) + "\n"


def build_cli(env, log):
    """The `ulo` binary, built without `ulo dev`'s watchexec tree: scaffolding is all that is run."""
    must(["cargo", "build", "-p", "ulo-cli", "--no-default-features", "--locked"], ROOT, env, log)
    target = Path(env.get("CARGO_TARGET_DIR") or ROOT / "target")
    binary = target / "debug" / "ulo"
    if not binary.is_file():
        raise Failure(f"the CLI was built but {binary} is no file")
    return binary


def check_test_output(out):
    """The finding for a `cargo test` output that ran no test, `None` when one ran."""
    ran = count_ran(out.splitlines())
    if ran == 0:
        return "`cargo test` ran no test: no `test <name> ... ok` line in its output"
    return None


def needs_server(name):
    """Whether the project named has a broker or database server to reach before it listens."""
    return name in BROKERS or ("+" in name and not name.endswith("sqlite"))


def start_finding(name, output, exited):
    """The finding for a started project's output, `None` when it holds. `exited` is its exit status,
    `None` while it still runs."""
    if "panicked at" in output:
        return "the started application panicked"
    if "configuration failed" in output:
        return "the started application reports a configuration failure"
    if exited is None and (name in BROKERS or LISTENING.search(output)):
        return None
    if needs_server(name) and exited == 1:
        unreached = "failed to bind" if name in BROKERS else "readiness check of"
        if unreached in output:
            return None
    state = "still running" if exited is None else f"exited {exited}"
    if needs_server(name):
        return f"the started application neither listened nor reported its server unreachable ({state})"
    return f"the started application wrote no `listening` line or did not stay up ({state})"


def free_ports(config, env):
    """`env` with each loopback `host:port` of the project's configuration moved to port 0, so a
    port already taken on this machine is not a finding."""
    env = dict(env)
    section = []
    for line in config.splitlines():
        header = re.match(r"^\[([\w.]+)\]$", line)
        key = re.match(r'^(\w+) = "127\.0\.0\.1:\d+"$', line)
        if header:
            section = header.group(1).split(".")
        elif key and section:
            env["APP_" + "__".join([*section, key.group(1)]).upper()] = "127.0.0.1:0"
    return env


def start_project(name, directory, env, log):
    """Step 7 in `directory`; raises `Failure` on a start that does not hold."""
    server = needs_server(name)
    must(["cargo", "build", "--locked"], directory, env, log)
    if not server:
        env = free_ports((directory / "config" / "app.toml").read_text(), env)
    binary = Path(env["CARGO_TARGET_DIR"]).resolve() / "debug" / project_name(name)
    captured = directory / "start.log"
    with open(captured, "w") as out:
        process = subprocess.Popen([str(binary)], cwd=directory, env=env, stdout=out, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + START_WAIT
            while time.monotonic() < deadline and process.poll() is None:
                if LISTENING.search(captured.read_text(errors="replace")):
                    break
                time.sleep(0.2)
            exited = process.poll()
        finally:
            process.kill()
            process.wait()
    output = captured.read_text(errors="replace")
    log.write(f"$ {binary}\n{output}\n")
    finding = start_finding(name, output, exited)
    if finding:
        raise Failure(finding)


def check_project(directory, env, log, clippy_args):
    """Steps 3 to 5 in `directory`; raises `Failure` on the first that does not hold."""
    must(["cargo", "generate-lockfile"], directory, env, log)
    out = must(["cargo", "test", "--locked"], directory, env, log)
    finding = check_test_output(out)
    if finding:
        raise Failure(finding)
    ran = count_ran(out.splitlines())
    must(["cargo", "clippy", "--all-targets", "--locked", "--", *clippy_args], directory, env, log)
    return ran


def new_project(ulo, name, base, env, log, patch):
    """The project's directory and what `ulo new` printed."""
    printed = must([str(ulo), "new", project_name(name), *arguments(name)], base, env, log)
    directory = base / project_name(name)
    with open(directory / "Cargo.toml", "a") as manifest:
        manifest.write(patch)
    return directory, printed


# `ulo new`'s line naming the client a service injects.
INJECT = re.compile(r"Inject the database client in a service as `(\w+): Dep<([\w:]+)>`")


def printed_client(out):
    """`(field, type)` from what `ulo new --db` printed."""
    found = INJECT.search(out)
    if not found:
        raise Failure("`ulo new` named no database client to inject")
    return found.group(1), found.group(2)


def client_holder(field, ty):
    """A provider whose only field is the database client."""
    return (
        "use ulo::{Dep, injectable};\n\n"
        "#[injectable]\npub struct HoldsClient {\n"
        f"    #[allow(dead_code)]\n    {field}: Dep<{ty}>,\n}}\n"
    )


def add_to_feature(greetings_rs):
    """`src/greetings.rs` with `HoldsClient` declared and provided."""
    for old, new in [
        ("mod service;", "mod holds_client;\nmod service;"),
        ("providers = [GreetingsService]", "providers = [GreetingsService, holds_client::HoldsClient]"),
    ]:
        if greetings_rs.count(old) != 1:
            raise Failure(f"src/greetings.rs has no single `{old}` to add beside")
        greetings_rs = greetings_rs.replace(old, new)
    return greetings_rs


def inject_client(directory, printed, env, log):
    """Step 8 in `directory`."""
    (directory / "src" / "greetings" / "holds_client.rs").write_text(client_holder(*printed_client(printed)))
    greetings = directory / "src" / "greetings.rs"
    greetings.write_text(add_to_feature(greetings.read_text()))
    out = must(["cargo", "test", "--locked"], directory, env, log)
    finding = check_test_output(out)
    if finding:
        raise Failure(finding)


# `ulo generate`'s output, in the sections `generate.rs` prints.
DECLARE = "Declare it where the project's modules are"
REGISTER = "Register it in the module that serves it:"
REQUIRES = "It needs these in Cargo.toml:"


def parse_generated(out):
    """`(mod lines, registration lines, Cargo.toml lines)` from what `ulo generate` printed."""
    section = None
    found = {"declare": [], "register": [], "requires": []}
    for raw in out.splitlines():
        if raw.startswith(DECLARE):
            section = "declare"
        elif raw.startswith(REGISTER):
            section = "register"
        elif raw.startswith(REQUIRES):
            section = "requires"
        elif raw.startswith("    ") and section:
            found[section].append(raw.strip())
        elif not raw.strip():
            continue
        elif not raw.startswith("    "):
            section = None
    return found["declare"], found["register"], found["requires"]


def declare_module(main_rs, lines):
    """`main_rs` with each `mod ..;` line added after the last `mod` declaration it holds."""
    existing = main_rs.split("\n")
    at = max((i for i, line in enumerate(existing) if re.match(r"^mod \w+;$", line)), default=None)
    if at is None:
        raise Failure("src/main.rs declares no module to add after")
    return "\n".join(existing[: at + 1] + lines + existing[at + 1 :])


def register_lines(app_rs, lines):
    """`app_rs` with each registration line added before the closing brace of `register`."""
    start = app_rs.find("fn register(")
    if start == -1:
        raise Failure("src/app.rs has no `fn register`")
    # The method is indented one level in an `impl`, so its closing brace is the next `\n    }`.
    end = app_rs.find("\n    }\n", start)
    if end == -1:
        raise Failure("src/app.rs: no closing brace found for `register`")
    body = "".join(f"\n        {line}" for line in lines)
    return app_rs[:end] + body + app_rs[end:]


def add_dependencies(manifest, lines):
    """`manifest` with each line added at the end of its `[dependencies]` table."""
    head, sep, tail = manifest.partition("\n[dependencies]\n")
    if not sep:
        raise Failure("Cargo.toml has no [dependencies] table")
    # The table ends at the next section header, or at the end of the file.
    m = re.search(r"^\[", tail, re.MULTILINE)
    cut = m.start() if m else len(tail)
    body = tail[:cut].rstrip("\n") + "\n" + "\n".join(lines) + "\n"
    rest = tail[cut:]
    return head + sep + body + ("\n" + rest if rest else "")


def generate_clients(build_rs):
    """`build_rs` with the call that turns client generation off removed."""
    if build_rs.count(NO_CLIENT) != 1:
        raise Failure(f"the grpc template's build.rs has no single `{NO_CLIENT}` to remove")
    return build_rs.replace(NO_CLIENT, "")


def run_grpc_client(ulo, base, env, log, patch):
    directory, _ = new_project(ulo, "grpc", base, env, log, patch)
    build_rs = directory / "build.rs"
    build_rs.write_text(generate_clients(build_rs.read_text()))
    return directory


def run_generate(ulo, base, env, log, patch):
    directory, _ = new_project(ulo, "http", base, env, log, patch)
    dead_code = False
    for kind, name, extra in GENERATED:
        out = must([str(ulo), "generate", kind, name, *extra], directory, env, log)
        declare, register, requires = parse_generated(out)
        if len(declare) != 1 or not declare[0].startswith("mod "):
            raise Failure(f"`ulo generate {kind}` printed no single `mod` line: {declare}")
        main_rs = directory / "src" / "main.rs"
        main_rs.write_text(declare_module(main_rs.read_text(), declare))
        # A line starting `//` is the CLI telling a person what to do, which nothing here can do.
        code = [line for line in register if not line.startswith("//")]
        if len(code) != len(register):
            dead_code = True
        app_rs = directory / "src" / "app.rs"
        app_rs.write_text(register_lines(app_rs.read_text(), code))
        if requires:
            manifest = directory / "Cargo.toml"
            text = manifest.read_text()
            # The patch section was appended last; the dependency lines go above it.
            text = add_dependencies(text, [line for line in requires if line not in text])
            manifest.write_text(text)
    return directory, dead_code


def feature_commands(name, commands):
    """The `ulo` arguments for each feature a feature leg writes into one project."""
    crud = ["--crud"] if name == FEATURE_CRUD else []
    return [["generate", "feature", *command, *crud] for command in commands]


def run_feature(name, ulo, base, env, log, patch):
    """Both kinds of feature leg: every project written, then checked and started."""
    ran = 0
    for transport, commands in FEATURE_PROJECTS:
        directory, _ = new_project(ulo, transport, base, env, log, patch)
        for command in feature_commands(name, commands):
            must([str(ulo), *command], directory, env, log)
        ran += check_project(directory, env, log, ["-D", "warnings"])
        must(["cargo", "fmt", "--check"], directory, env, log)
        start_project(transport, directory, env, log)
    return f"{ran} tests ran, formatted, started"


def run_written(name, ulo, base, env, log, patch):
    """Every other leg: one project, written and checked."""
    if name == GENERATE:
        directory, dead_code = run_generate(ulo, base, env, log, patch)
        clippy = ["-D", "warnings", "-A", "dead_code"] if dead_code else ["-D", "warnings"]
    elif name == GRPC_CLIENT:
        directory = run_grpc_client(ulo, base, env, log, patch)
        clippy = ["-D", "warnings"]
    else:
        directory, printed = new_project(ulo, name, base, env, log, patch)
        clippy = ["-D", "warnings"]
    ran = check_project(directory, env, log, clippy)
    detail = f"{ran} tests ran"
    if name not in (GENERATE, GRPC_CLIENT):
        must(["cargo", "fmt", "--check"], directory, env, log)
        start_project(name, directory, env, log)
        detail += ", formatted, started"
        if "+" in name:
            inject_client(directory, printed, env, log)
            detail += ", client injected"
    return detail


def one(name, ulo, base, env, patch, logdir, verbose):
    """Runs one project; returns `(ok, seconds, detail)`."""
    began = time.monotonic()
    logpath = logdir / f"{project_name(name)}.log"
    with open(logpath, "w") as log:
        try:
            if name in (FEATURE, FEATURE_CRUD):
                detail = run_feature(name, ulo, base, env, log, patch)
            else:
                detail = run_written(name, ulo, base, env, log, patch)
            ok = True
        except Failure as failure:
            detail, ok = str(failure), False
    seconds = time.monotonic() - began
    if not ok or verbose:
        print(f"::group::{name} log" if os.environ.get("GITHUB_ACTIONS") else f"--- {name}: {logpath}")
        print(logpath.read_text())
        if os.environ.get("GITHUB_ACTIONS"):
            print("::endgroup::")
    return ok, seconds, detail


def cli_names(ulo, env):
    """The values `--transport` and `--db` accept, read from the CLI's `--help`."""
    help_text = subprocess.run([str(ulo), "new", "--help"], capture_output=True, text=True, env=env).stdout
    found = {}
    # One block per option, each starting at its `--flag` line; a block lists its values either as
    # `- name: description` lines or as `[possible values: a, b]`.
    for block in re.split(r"(?m)^      (?=--)", help_text)[1:]:
        flag = re.match(r"--([a-z-]+)", block).group(1)
        listed = re.search(r"\[possible values: ([^\]]*)\]", block)
        found[flag] = (
            [v.strip() for v in listed.group(1).split(",")] if listed else re.findall(r"(?m)^\s*- ([a-z0-9-]+):", block)
        )
    return found


def self_test():
    """The checks run against output known to violate them and output known to satisfy them."""
    failures = []

    def expect(label, got, want):
        if got != want:
            failures.append(f"{label}: got {got!r}, wanted {want!r}")

    valid = "running 2 tests\ntest greetings::service::tests::greets_by_name ... ok\ntest app::tests::wires ... ok\n\ntest result: ok. 2 passed"
    expect("a run with ok lines", check_test_output(valid), None)
    expect("a should_panic test", check_test_output("test a::b - should panic ... ok\n"), None)
    for label, output in [
        ("no tests", "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored"),
        ("only ignored tests", "running 1 test\ntest a::b ... ignored\n\ntest result: ok. 0 passed; 0 failed; 1 ignored"),
        ("quiet dots", "running 2 tests\n..\ntest result: ok. 2 passed"),
        ("empty", ""),
    ]:
        finding = check_test_output(output)
        expect(f"{label} is refused", finding is not None and "ran no test" in finding, True)

    printed = (
        "Created src/jobs_controller.rs\n\n"
        "Declare it where the project's modules are, usually src/main.rs:\n    mod jobs_controller;\n\n"
        "Register it in the module that serves it:\n    m.controller::<crate::jobs_controller::JobsController>();\n\n"
        "It needs these in Cargo.toml:\n    ulo-rpc = \"=0.1.0\"\n"
    )
    expect("parse_generated", parse_generated(printed), (
        ["mod jobs_controller;"],
        ["m.controller::<crate::jobs_controller::JobsController>();"],
        ['ulo-rpc = "=0.1.0"'],
    ))
    expect("declare_module", declare_module("mod app;\nmod greeter;\n\nfn main() {}\n", ["mod x;"]),
           "mod app;\nmod greeter;\nmod x;\n\nfn main() {}\n")
    app = "impl Module for A {\n    fn register(&self, m: &mut ModuleDef<'_>) {\n        m.a();\n    }\n}\n"
    expect("register_lines", register_lines(app, ["m.b();"]),
           "impl Module for A {\n    fn register(&self, m: &mut ModuleDef<'_>) {\n        m.a();\n        m.b();\n    }\n}\n")
    manifest = '[package]\nname = "p"\n\n[dependencies]\nserde = "1"\n\n[build-dependencies]\nb = "1"\n'
    expect("add_dependencies", add_dependencies(manifest, ['ulo-rpc = "=1"']),
           '[package]\nname = "p"\n\n[dependencies]\nserde = "1"\nulo-rpc = "=1"\n\n[build-dependencies]\nb = "1"\n')
    expect("project_name", project_name("http+sqlx-sqlite"), "tm-http-sqlx-sqlite")
    build_rs = "fn main() {\n    ulo_build::configure().build_client(false).compile(&protos, &includes).unwrap();\n}\n"
    expect("generate_clients", generate_clients(build_rs),
           "fn main() {\n    ulo_build::configure().compile(&protos, &includes).unwrap();\n}\n")
    try:
        generate_clients(build_rs.replace(NO_CLIENT, ""))
        failures.append("generate_clients: a build.rs with no `.build_client(false)` was accepted")
    except Failure:
        pass
    line = "Inject the database client in a service as `pool: Dep<ulo_db_sqlx::sqlx::PgPool>`."
    expect("printed_client", printed_client(line), ("pool", "ulo_db_sqlx::sqlx::PgPool"))
    expect("client_holder", "    pool: Dep<a::B>,\n" in client_holder("pool", "a::B"), True)
    feature = "mod service;\n\n#[module(\n    providers = [GreetingsService],\n)]\n"
    expect("add_to_feature", add_to_feature(feature),
           "mod holds_client;\nmod service;\n\n#[module(\n    providers = [GreetingsService, holds_client::HoldsClient],\n)]\n")
    for label, check, text in [
        ("a `new` that names no client", printed_client, "Created project 'x'."),
        ("a feature with no service", add_to_feature, "mod http;\n"),
    ]:
        try:
            check(text)
            failures.append(f"{label} was accepted")
        except Failure:
            pass
    expect("matrix size", len(matrix()), 10 + 11 + 4)
    expect("feature_commands", feature_commands(FEATURE, [["users"]]), [["generate", "feature", "users"]])
    expect("feature_commands with --crud", feature_commands(FEATURE_CRUD, [["users"], ["orders", "--ws"]]),
           [["generate", "feature", "users", "--crud"], ["generate", "feature", "orders", "--ws", "--crud"]])
    listening = 'INFO ulo_runtime_tokio: listening ulo.transport="Rpc" address=127.0.0.1:1'
    refused = "Error: error: configuration failed with 1 error\n  the TCP link has no tokio runtime"
    unbound = "Error: transport `Rpc` failed to bind: Connection refused (os error 61)"
    unready = "Error: readiness check of `Pool<Postgres>` failed after 5 attempts: timed out after 30s"
    for label, name, output, exited in [
        ("a listening start", "rpc-tcp", listening, None),
        ("an unreachable broker", "rpc-nats", unbound, 1),
        ("a reachable broker", "rpc-nats", "", None),
        ("an unreachable database", "http+sqlx-postgres", unready, 1),
        ("a reachable database", "http+sqlx-postgres", listening, None),
    ]:
        expect(label, start_finding(name, output, exited), None)
    for label, name, output, exited in [
        ("a refused start", "rpc-tcp", refused, 1),
        ("a refused broker start", "rpc-nats", refused, 1),
        ("a silent start", "rpc-tcp", "", None),
        ("a start that ends after listening", "rpc-tcp", listening, 1),
        ("a panicking start", "rpc-nats", "thread 'main' panicked at src/main.rs", 101),
        ("a broker project that ends in silence", "rpc-nats", "", 0),
        ("a broker project that does not wire", "rpc-nats", "Error: error: wiring failed with 1 error", 1),
        ("a warning that says listening", "http+redis", "WARN every server instance listening on its pattern", None),
        ("a database project that says nothing", "http+sqlx-postgres", "", None),
    ]:
        expect(f"{label} is refused", start_finding(name, output, exited) is not None, True)
    expect("needs_server", [needs_server(n) for n in ["rpc-tcp", "rpc-nats", "http+sqlx-sqlite", "http+redis"]],
           [False, True, False, True])
    sections = (
        '[http]\naddress = "127.0.0.1:3000"\n[rpc.tcp]\naddress = "127.0.0.1:4100"\n'
        '[rpc.nats]\nurl = "nats://127.0.0.1:4222"\n'
    )
    expect("free_ports", free_ports(sections, {}),
           {"APP_HTTP__ADDRESS": "127.0.0.1:0", "APP_RPC__TCP__ADDRESS": "127.0.0.1:0"})

    if failures:
        for failure in failures:
            print("self-test:", failure)
        return 1
    print("self-test: 15 violating inputs refused, 7 valid outputs accepted, the project edits exact")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("projects", nargs="*", help="matrix names, or `all`")
    parser.add_argument("--list", action="store_true", help="print the matrix and exit")
    parser.add_argument("--self-test", action="store_true", help="run the checks against planted output and exit")
    parser.add_argument("--ulo", help="a built `ulo` binary; built from this workspace when unset")
    parser.add_argument("--target-dir", default=str(ROOT / "target" / "template-matrix"))
    parser.add_argument("--keep", action="store_true", help="keep the temporary directory")
    parser.add_argument("--verbose", action="store_true", help="print every project's log, not only a failure's")
    args = parser.parse_args()

    if args.self_test:
        return self_test()
    if args.list:
        print("\n".join(matrix()))
        return 0
    selected = matrix() if args.projects == ["all"] else args.projects
    unknown = [name for name in selected if name not in matrix()]
    if not selected or unknown:
        print(f"unknown or no project: {unknown or 'none named'}; `--list` shows the matrix", file=sys.stderr)
        return 2

    base = Path(tempfile.mkdtemp(prefix="template-matrix-"))
    logdir = base / "logs"
    logdir.mkdir()
    # NO_COLOR: the CLI colours its output, and the lines parsed here are plain text.
    env = dict(os.environ, CARGO_TARGET_DIR=args.target_dir, NO_COLOR="1", CARGO_TERM_COLOR="never")
    try:
        with open(logdir / "setup.log", "w") as log:
            ulo = Path(args.ulo).resolve() if args.ulo else build_cli(dict(env, CARGO_TARGET_DIR=os.environ.get("CARGO_TARGET_DIR", str(ROOT / "target"))), log)
            patch = patch_section(workspace_crates())
        names = cli_names(ulo, env)
        if names.get("transport") != TRANSPORTS or names.get("db") != DATABASES:
            print(f"the CLI's names differ from the matrix: {names}", file=sys.stderr)
            return 2
        results = []
        for name in selected:
            workdir = base / project_name(name)
            workdir.mkdir()
            ok, seconds, detail = one(name, ulo, workdir, env, patch, logdir, args.verbose)
            results.append((name, ok, seconds, detail))
            print(f"{'ok  ' if ok else 'FAIL'} {name:<28} {seconds:7.1f}s  {detail}", flush=True)
        failed = [name for name, ok, _, _ in results if not ok]
        print(f"{len(results) - len(failed)} of {len(results)} projects held" + (f"; failed: {', '.join(failed)}" if failed else ""))
        return 1 if failed else 0
    finally:
        if args.keep:
            print(f"kept {base}")
        else:
            shutil.rmtree(base, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
