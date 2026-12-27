#!/usr/bin/env python3
"""Every project `ulo new` can write, built and tested as a user would.

    python3 scripts/template_matrix.py --list                 # the matrix, one name per line
    python3 scripts/template_matrix.py http grpc rpc-tcp      # the named projects
    python3 scripts/template_matrix.py all                    # every project in the matrix
    python3 scripts/template_matrix.py generate               # `ulo generate` on a fresh http project
    python3 scripts/template_matrix.py grpc-client            # the grpc project generating its client
    python3 scripts/template_matrix.py feature feature-crud   # `ulo generate feature`, then as any project
    python3 scripts/template_matrix.py compose-all compose-live   # several capabilities in one `ulo new`
    python3 scripts/template_matrix.py add-live add-deleted   # projects `ulo add` edited
    python3 scripts/template_matrix.py --self-test            # the checks, run against planted output

The matrix is every transport with no database (`http`, `ws`, `grpc`, `rpc-tcp`, `rpc-udp`,
`rpc-nats`, `rpc-redis`, `rpc-rabbitmq`, `rpc-mqtt`, `rpc-kafka`) and every database on `http`
(`http+sqlx-postgres` and the ten after it), plus `generate`, `grpc-client`, `feature`, `feature-crud`, `compose-all`, `compose-live`, `add-live` and `add-deleted`. A database touches `src/infra.rs`,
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

`feature` and `feature-crud` write an `http`, a `ws`, an `rpc-tcp`, a `grpc` and a project holding
HTTP, WebSocket, gRPC and TCP RPC together, and run `ulo generate feature` in each, the second with
`--crud`: a `users` feature on the transports the project serves, on `ws` an `orders` feature with
`--ws` alone, and on `grpc` an `orders` feature beside `users`, so that two `.proto`s are compiled.
Each project then runs steps 3 to 7, and one serving gRPC is started on a free port and each
feature's service is called.

`compose-all` is one project holding everything `ulo new` can put in one: every server but a second
RPC link, GraphQL, an RPC client, a SQL store, MongoDB and Redis. It runs steps 3 to 7, where the
start must end on whichever server is not there or listen, and step 8 with every client it was told
to inject. A pair of capabilities is not built on its own: a pair can fail by colliding text, which
the CLI's unit tests see, or by crates that do not resolve together, which this leg sees.

`compose-live` is every server, GraphQL, an RPC client and SQLite, which need nothing running. It
runs steps 3 to 8, then adds a route that calls the RPC handler through the injected client, starts
the binary on free ports and calls it: HTTP, GraphQL, a WebSocket message, a gRPC call, a TCP RPC
frame and the relaying route.

`add-live` writes the `http` project and runs `ulo add` with the rest of `compose-live`'s words, then
everything `compose-live` does: CI compiles, starts and calls a project that was edited in place.
`add-deleted` removes the starter `greetings` feature before `ulo add`, which then writes no handler;
the project runs steps 3 to 7.

All projects share one target directory (`--target-dir`, `target/template-matrix` by default), so
the framework compiles once per run. Standard library only, and Python 3.9.
"""

import argparse
import base64
import json
import os
import re
import shutil
import socket
import struct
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
    ("grpc", [["users"], ["orders"]]),
    ("feature-mixed", [["users"]]),
]
# The feature projects `ulo new` is given words for.
FEATURE_WORDS = {"feature-mixed": ["http", "ws", "grpc", "tcp"]}
# The gRPC services each feature project's commands write, and the servers it then listens with.
FEATURE_SERVICES = {"grpc": (["users", "orders"], 1), "feature-mixed": (["users"], 3)}
# The capabilities a composed leg names to one `ulo new`.
COMPOSE_ALL = "compose-all"
COMPOSE_LIVE = "compose-live"
COMPOSED = {
    COMPOSE_ALL: ["http", "ws", "grpc", "graphql", "nats", "tcp-client", "postgres", "mongodb", "redis-store"],
    COMPOSE_LIVE: ["http", "ws", "grpc", "graphql", "tcp", "tcp-client", "sqlite"],
}
# The projects `ulo add` edits: what `ulo new` is given, then what `ulo add` is.
ADD_LIVE = "add-live"
ADD_DELETED = "add-deleted"
ADDED = {
    ADD_LIVE: (["http"], COMPOSED[COMPOSE_LIVE][1:]),
    ADD_DELETED: (["http"], ["ws", "grpc", "graphql", "tcp", "sqlite"]),
}
# The servers `compose-live` writes a `listening` line each for: HTTP, gRPC and TCP RPC.
LIVE_SERVERS = 3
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
    return TRANSPORTS + [f"http+{db}" for db in DATABASES] + [GENERATE, GRPC_CLIENT, FEATURE, FEATURE_CRUD, *COMPOSED, *ADDED]


def arguments(name):
    """The `ulo new` arguments for a matrix name: a composed leg's words, or a transport with or
    without a database."""
    if name in COMPOSED:
        return COMPOSED[name]
    if name in FEATURE_WORDS:
        return FEATURE_WORDS[name]
    if name in ADDED:
        return ADDED[name][0]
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
    return name in BROKERS or name == COMPOSE_ALL or ("+" in name and not name.endswith("sqlite"))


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
        unreached = ["failed to bind"] if name in BROKERS else ["readiness check of"]
        if name == COMPOSE_ALL:
            unreached = ["failed to bind", "readiness check of"]
        if any(line in output for line in unreached):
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
    # A composed project's ports are moved even where it has a server to reach, so that one taken
    # here is not read as that server missing.
    if not server or name in COMPOSED or name in ADDED:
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


# The route `compose-live` adds, which answers by calling the RPC handler through the client `Infra`
# re-exports.
RELAY = """use serde::{Deserialize, Serialize};
use ulo::{Dep, controller, handlers};
use ulo_http::{Json, Path};
use ulo_rpc::RpcClient;

#[derive(Serialize)]
struct Greet {
    name: String,
}

#[derive(Deserialize, Serialize)]
pub struct Greeting {
    message: String,
}

#[controller]
pub struct Relay {
    rpc: Dep<RpcClient>,
}

#[handlers]
impl Relay {
    #[ulo_http::get("/relay/{name}")]
    async fn relay(&self, name: Path<String>) -> Json<Greeting> {
        let request = Greet { name: name.0 };
        let reply = self.rpc.request::<_, Greeting>("greetings.greet", &request);
        Json(reply.await.expect("the RPC server answers"))
    }
}
"""


def add_relay(greetings_rs):
    """`src/greetings.rs` with the relaying controller declared and registered."""
    for old, new in [
        ("mod service;", "mod relay;\nmod service;"),
        ("    controllers = [\n", "    controllers = [\n        relay::Relay,\n"),
    ]:
        if greetings_rs.count(old) != 1:
            raise Failure(f"src/greetings.rs has no single `{old.strip()}` to add beside")
        greetings_rs = greetings_rs.replace(old, new)
    return greetings_rs


def free_port():
    with socket.socket() as found:
        found.bind(("127.0.0.1", 0))
        return found.getsockname()[1]


def exactly(stream, count):
    """`count` bytes of a socket."""
    data = b""
    while len(data) < count:
        more = stream.recv(count - len(data))
        if not more:
            raise Failure(f"the connection closed after {len(data)} of {count} bytes")
        data += more
    return data


def http(port, method, path, body=None):
    """The status line and body of one HTTP/1.1 exchange."""
    body = body or b""
    head = f"{method} {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n"
    head += f"content-type: application/json\r\ncontent-length: {len(body)}\r\n\r\n"
    with socket.create_connection(("127.0.0.1", port), timeout=10) as stream:
        stream.sendall(head.encode() + body)
        answer = b""
        while True:
            more = stream.recv(4096)
            if not more:
                break
            answer += more
    headers, _, answered = answer.partition(b"\r\n\r\n")
    return headers.split(b"\r\n")[0].decode(), answered.decode()


def websocket(port, path, message):
    """The first text message a gateway answers `message` with."""
    key = base64.b64encode(os.urandom(16)).decode()
    head = f"GET {path} HTTP/1.1\r\nhost: localhost\r\nupgrade: websocket\r\nconnection: Upgrade\r\n"
    head += f"sec-websocket-version: 13\r\nsec-websocket-key: {key}\r\n\r\n"
    with socket.create_connection(("127.0.0.1", port), timeout=10) as stream:
        stream.sendall(head.encode())
        answer = b""
        while not answer.endswith(b"\r\n\r\n"):
            answer += exactly(stream, 1)
        if b" 101 " not in answer.split(b"\r\n")[0]:
            raise Failure(f"no WebSocket upgrade: {answer!r}")
        payload = message.encode()
        mask = os.urandom(4)
        masked = bytes(byte ^ mask[i % 4] for i, byte in enumerate(payload))
        stream.sendall(bytes([0x81, 0x80 | len(payload)]) + mask + masked)
        first, length = exactly(stream, 2)
        if first != 0x81 or length > 125:
            raise Failure(f"the gateway answered no short text frame: {first:#x} {length}")
        return exactly(stream, length).decode()


def grpc(port, path, request):
    """The first message of a unary gRPC call over plaintext HTTP/2. `request` is its protobuf."""

    def frame(kind, flags, stream_id, payload):
        return len(payload).to_bytes(3, "big") + bytes([kind, flags]) + stream_id.to_bytes(4, "big") + payload

    def literal(prefix, value):
        return prefix + bytes([len(value)]) + value

    # HPACK: two entries of the static table, then literals the decoder does not index.
    headers = b"\x83\x86" + literal(b"\x04", path.encode()) + literal(b"\x01", b"localhost")
    headers += literal(b"\x0f\x10", b"application/grpc") + literal(literal(b"\x00", b"te"), b"trailers")
    body = b"\x00" + struct.pack(">I", len(request)) + request
    with socket.create_connection(("127.0.0.1", port), timeout=10) as stream:
        stream.sendall(
            b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n" + frame(4, 0, 0, b"") + frame(1, 4, 1, headers) + frame(0, 1, 1, body)
        )
        while True:
            head = exactly(stream, 9)
            payload = exactly(stream, int.from_bytes(head[:3], "big"))
            kind, flags, stream_id = head[3], head[4], int.from_bytes(head[5:], "big")
            if kind == 4 and not flags & 1:
                stream.sendall(frame(4, 1, 0, b""))
            elif kind == 0 and stream_id == 1:
                return payload[5:]
            elif kind in (3, 7) or (stream_id == 1 and flags & 1):
                raise Failure(f"the gRPC call ended with no message: frame type {kind}, {payload!r}")


def rpc(port, pattern, data):
    """The frame the TCP RPC link answers a request with."""
    request = json.dumps({"t": "req", "id": 1, "p": pattern, "h": {}, "d": data}).encode()
    with socket.create_connection(("127.0.0.1", port), timeout=10) as stream:
        stream.sendall(struct.pack(">I", len(request)) + request)
        length = struct.unpack(">I", exactly(stream, 4))[0]
        return json.loads(exactly(stream, length))


def expect_answer(what, got, want):
    if got != want:
        raise Failure(f"{what} answered {got!r}, wanted {want!r}")


def call_every_transport(ports, log):
    greeting = {"message": "Hello, Ada!"}
    status, body = http(ports["http"], "GET", "/greetings/Ada")
    expect_answer("HTTP", (status, json.loads(body)), ("HTTP/1.1 200 OK", greeting))
    query = json.dumps({"query": '{ greeting(name: "Ada") }'}).encode()
    status, body = http(ports["http"], "POST", "/graphql", query)
    expect_answer("GraphQL", (status, json.loads(body)), ("HTTP/1.1 200 OK", {"data": {"greeting": "Hello, Ada!"}}))
    message = json.dumps({"event": "greet", "id": 1, "data": {"name": "Ada"}})
    expect_answer("WebSocket", json.loads(websocket(ports["http"], "/ws", message)), {"id": 1, "data": greeting})
    # Field 1, a string of three bytes, in the request; field 1 of the reply holds the greeting.
    reply = grpc(ports["grpc"], "/greetings.v1.Greetings/Greet", b"\x0a\x03Ada")
    expect_answer("gRPC", reply, b"\x0a\x0bHello, Ada!")
    answer = rpc(ports["rpc"], "greetings.greet", {"name": "Ada"})
    expect_answer("TCP RPC", (answer.get("t"), answer.get("d")), ("res", greeting))
    status, body = http(ports["http"], "GET", "/relay/Ada")
    expect_answer("the RPC client", (status, json.loads(body)), ("HTTP/1.1 200 OK", greeting))
    log.write("answered on HTTP, GraphQL, WebSocket, gRPC, TCP RPC and through the RPC client\n")


def run_live(name, directory, env, log):
    """`compose-live`'s calls, on the project it has checked."""
    relay = directory / "src" / "greetings" / "relay.rs"
    relay.write_text(RELAY)
    greetings = directory / "src" / "greetings.rs"
    greetings.write_text(add_relay(greetings.read_text()))
    must(["cargo", "build", "--locked"], directory, env, log)
    ports = {"http": free_port(), "grpc": free_port(), "rpc": free_port()}
    env = dict(
        env,
        APP_HTTP__ADDRESS=f"127.0.0.1:{ports['http']}",
        APP_GRPC__ADDRESS=f"127.0.0.1:{ports['grpc']}",
        APP_RPC__TCP__ADDRESS=f"127.0.0.1:{ports['rpc']}",
        APP_RPC__TCP_CLIENT__ADDRESS=f"127.0.0.1:{ports['rpc']}",
    )
    binary = Path(env["CARGO_TARGET_DIR"]).resolve() / "debug" / project_name(name)
    captured = directory / "live.log"
    with open(captured, "w") as out:
        process = subprocess.Popen([str(binary)], cwd=directory, env=env, stdout=out, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + START_WAIT
            while len(LISTENING.findall(captured.read_text(errors="replace"))) < LIVE_SERVERS:
                if time.monotonic() > deadline or process.poll() is not None:
                    raise Failure(f"the composed application did not listen on {LIVE_SERVERS} addresses")
                time.sleep(0.2)
            call_every_transport(ports, log)
        except (OSError, ValueError) as error:
            raise Failure(f"a call to the composed application failed: {error!r}")
        finally:
            process.kill()
            process.wait()
            log.write(f"$ {binary}\n{captured.read_text(errors='replace')}\n")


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


# `ulo new`'s lines naming the clients a service injects.
INJECT = re.compile(r"Inject the (?:database|RPC) client in a service as `(\w+): Dep<([\w:]+)>`")


def printed_clients(out):
    """Each `(field, type)` `ulo new` printed."""
    found = INJECT.findall(out)
    if not found:
        raise Failure("`ulo new` named no client to inject")
    return found


def client_holder(clients):
    """A provider whose fields are the clients."""
    fields = "".join(f"    #[allow(dead_code)]\n    {field}: Dep<{ty}>,\n" for field, ty in clients)
    return f"use ulo::{{Dep, injectable}};\n\n#[injectable]\npub struct HoldsClient {{\n{fields}}}\n"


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
    (directory / "src" / "greetings" / "holds_client.rs").write_text(client_holder(printed_clients(printed)))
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


def feature_calls(crud):
    """What a generated gRPC service is asked, as `(method, request, reply)`, the messages in
    protobuf. A `reply` of `None` is a call that must end with an error."""
    # Field 1 is the id 1, field 2 the name; a list holds each as its field 1.
    def entry(name):
        return b"\x08\x01\x12" + bytes([len(name)]) + name

    def listed(name):
        return b"\x0a" + bytes([len(entry(name))]) + entry(name)

    if not crud:
        return [("List", b"", listed(b"example"))]
    one = b"\x08\x01"
    return [
        ("Create", b"\x0a\x03Ada", entry(b"Ada")),
        ("Update", one + b"\x12\x05Grace", entry(b"Grace")),
        ("Find", one, entry(b"Grace")),
        ("List", b"", listed(b"Grace")),
        ("Delete", one, entry(b"Grace")),
        ("List", b"", b""),
        ("Find", one, None),
    ]


def call_feature(port, feature, crud):
    service = f"/{feature}.v1.{feature.capitalize()}"
    for method, request, want in feature_calls(crud):
        path = f"{service}/{method}"
        try:
            got = grpc(port, path, request)
        except Failure as failure:
            if want is None and "ended with no message" in str(failure):
                continue
            raise
        expect_answer(f"gRPC {path}", got, want)


def call_features(transport, directory, crud, env, log):
    """Starts a feature project that serves gRPC and calls each of its features."""
    features, servers = FEATURE_SERVICES[transport]
    port = free_port()
    env = free_ports((directory / "config" / "app.toml").read_text(), env)
    env["APP_GRPC__ADDRESS"] = f"127.0.0.1:{port}"
    binary = Path(env["CARGO_TARGET_DIR"]).resolve() / "debug" / project_name(transport)
    captured = directory / "live.log"
    with open(captured, "w") as out:
        process = subprocess.Popen([str(binary)], cwd=directory, env=env, stdout=out, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + START_WAIT
            while len(LISTENING.findall(captured.read_text(errors="replace"))) < servers:
                if time.monotonic() > deadline or process.poll() is not None:
                    raise Failure(f"the {transport} feature project did not listen on {servers} addresses")
                time.sleep(0.2)
            for feature in features:
                call_feature(port, feature, crud)
            log.write(f"answered gRPC for {', '.join(features)}\n")
        except (OSError, ValueError) as error:
            raise Failure(f"a call to the {transport} feature project failed: {error!r}")
        finally:
            process.kill()
            process.wait()
            log.write(f"$ {binary}\n{captured.read_text(errors='replace')}\n")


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
        if transport in FEATURE_SERVICES:
            call_features(transport, directory, name == FEATURE_CRUD, env, log)
    return f"{ran} tests ran, formatted, started, gRPC answered"


def delete_starter(directory):
    """Removes the `greetings` feature and the two lines that reach it."""
    for file, line in [
        ("src/main.rs", "mod greetings;\n"),
        ("src/app.rs", "        m.import(crate::greetings::GreetingsModule);\n"),
    ]:
        path = directory / file
        text = path.read_text()
        if text.count(line) != 1:
            raise Failure(f"{file} has no single `{line.strip()}` to remove")
        path.write_text(text.replace(line, ""))
    shutil.rmtree(directory / "src" / "greetings")
    (directory / "src" / "greetings.rs").unlink()


def run_add(name, ulo, base, env, log, patch):
    """A project `ulo new` wrote and `ulo add` then edited, and what the two printed."""
    directory, printed = new_project(ulo, name, base, env, log, patch)
    if name == ADD_DELETED:
        delete_starter(directory)
    added = must([str(ulo), "add", *ADDED[name][1]], directory, env, log)
    skipped = "No handler was written" in added
    handler = (directory / "src" / "greetings" / "rpc.rs").is_file()
    if (skipped, handler) != ((True, False) if name == ADD_DELETED else (False, True)):
        raise Failure(f"`ulo add` wrote the sample handlers wrongly: skipped {skipped}, written {handler}")
    return directory, printed + added


def run_written(name, ulo, base, env, log, patch):
    """Every other leg: one project, written and checked."""
    if name == GENERATE:
        directory, dead_code = run_generate(ulo, base, env, log, patch)
        clippy = ["-D", "warnings", "-A", "dead_code"] if dead_code else ["-D", "warnings"]
    elif name == GRPC_CLIENT:
        directory = run_grpc_client(ulo, base, env, log, patch)
        clippy = ["-D", "warnings"]
    elif name in ADDED:
        directory, printed = run_add(name, ulo, base, env, log, patch)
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
        if "+" in name or name in COMPOSED or name == ADD_LIVE:
            inject_client(directory, printed, env, log)
            detail += ", clients injected"
        if name in (COMPOSE_LIVE, ADD_LIVE):
            run_live(name, directory, env, log)
            detail += ", answered on every transport"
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
    line = (
        "Inject the database client in a service as `pool: Dep<ulo_db_sqlx::sqlx::PgPool>`.\n"
        "Inject the RPC client in a service as `rpc: Dep<ulo_rpc::RpcClient>`."
    )
    expect("printed_clients", printed_clients(line), [("pool", "ulo_db_sqlx::sqlx::PgPool"), ("rpc", "ulo_rpc::RpcClient")])
    held = client_holder([("pool", "a::B"), ("rpc", "c::D")])
    expect("client_holder", "    pool: Dep<a::B>,\n" in held and "    rpc: Dep<c::D>,\n" in held, True)
    listed = "mod service;\n\n#[module(\n    controllers = [\n        http::H,\n    ],\n)]\n"
    expect("add_relay", add_relay(listed),
           "mod relay;\nmod service;\n\n#[module(\n    controllers = [\n        relay::Relay,\n        http::H,\n    ],\n)]\n")
    feature = "mod service;\n\n#[module(\n    providers = [GreetingsService],\n)]\n"
    expect("add_to_feature", add_to_feature(feature),
           "mod holds_client;\nmod service;\n\n#[module(\n    providers = [GreetingsService, holds_client::HoldsClient],\n)]\n")
    for label, check, text in [
        ("a `new` that names no client", printed_clients, "Created project 'x'."),
        ("a feature that registers no controller", add_relay, "mod service;\n"),
        ("a feature with no service", add_to_feature, "mod http;\n"),
    ]:
        try:
            check(text)
            failures.append(f"{label} was accepted")
        except Failure:
            pass
    expect("matrix size", len(matrix()), 10 + 11 + 8)
    expect("an edited leg's arguments", arguments(ADD_LIVE) + ADDED[ADD_LIVE][1], COMPOSED[COMPOSE_LIVE])
    expect("a composed leg's arguments", arguments(COMPOSE_LIVE)[-2:], ["tcp-client", "sqlite"])
    expect("feature_commands", feature_commands(FEATURE, [["users"]]), [["generate", "feature", "users"]])
    expect("feature_commands with --crud", feature_commands(FEATURE_CRUD, [["users"], ["orders", "--ws"]]),
           [["generate", "feature", "users", "--crud"], ["generate", "feature", "orders", "--ws", "--crud"]])
    expect("a feature project's words", arguments("feature-mixed"), ["http", "ws", "grpc", "tcp"])
    expect("feature_calls", feature_calls(False), [("List", b"", b"\x0a\x0b\x08\x01\x12\x07example")])
    expect("feature_calls with --crud ends on a missing one", feature_calls(True)[-1], ("Find", b"\x08\x01", None))
    expect("every service is one a command writes", [
        service for name, (services, _) in FEATURE_SERVICES.items() for service in services
        if [service] not in dict(FEATURE_PROJECTS)[name]
    ], [])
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
        ("a composed project with an unreachable database", "compose-all", unready, 1),
        ("a composed project with an unreachable broker", "compose-all", unbound, 1),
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
        ("a composed project that does not wire", "compose-all", "Error: error: wiring failed with 1 error", 1),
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
    print("self-test: 17 violating inputs refused, 9 valid outputs accepted, the project edits exact")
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
