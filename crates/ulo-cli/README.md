# ulo-cli

`ulo` creates projects and files for the `ulo` framework and runs a project, rebuilding it when its
source changes.

## Install

```bash
cargo install ulo-cli --version 0.1.0-alpha.5
```

Rust 1.88 or later. The `dev` feature, on by default, is `ulo dev`; `--no-default-features` leaves
it out. [API docs](https://docs.rs/ulo-cli).

## Create a project

```bash
ulo new my-app
cd my-app
cargo test
cargo run
```

```bash
curl http://127.0.0.1:3000/greetings/Ada
# {"message":"Hello, Ada!"}
```

`ulo new` writes a project from templates compiled into the binary and fetches nothing. The project
depends on `ulo = "=<the CLI's version>"`, and on every other `ulo-*` crate at the same exact
version, so a later release of the framework never meets templates written for an earlier one. Its
tests run offline, with no server and no database.

```bash
ulo new <name> [--transport <transport>] [--db <module>-<backend>]
```

`--transport` defaults to `http`.

| Transport | Serves | Health |
| --- | --- | --- |
| `http` | HTTP/1.1 on hyper | `/health/live`, `/health/ready`, `/health/started` |
| `ws` | WebSocket gateway on the HTTP server's port | the same HTTP probes |
| `grpc` | gRPC from `proto/greetings.proto` | `grpc.health.v1` |
| `rpc-tcp`, `rpc-udp` | RPC over TCP or UDP | none |
| `rpc-nats`, `rpc-redis`, `rpc-rabbitmq`, `rpc-mqtt`, `rpc-kafka` | RPC over a broker | none |

`rpc-kafka` builds librdkafka and needs a C toolchain. A broker transport connects to the broker
named in `config/app.toml` when the project starts.

`--db` adds a database: the store module imported in `src/infra.rs`, its client re-exported there,
and a section in `config/app.toml`, `[database]` for SQL, `[mongodb]` or `[redis]`. Every feature can
inject the client, and the command prints the field to declare.

| `--db` | Client | Rust |
| --- | --- | --- |
| `sqlx-postgres`, `sqlx-mysql`, `sqlx-sqlite` | `sqlx::PgPool`, `MySqlPool`, `SqlitePool` | 1.94 |
| `seaorm-postgres`, `seaorm-mysql`, `seaorm-sqlite` | `sea_orm::DatabaseConnection` | 1.94 |
| `diesel-postgres`, `diesel-mysql`, `diesel-sqlite` | a deadpool `Pool` of diesel-async connections | 1.89 |
| `mongodb` | `mongodb::Client` | 1.88 |
| `redis` | `redis::aio::ConnectionManager` | 1.88 |

The generated manifest states the Rust version the combination needs. Migrations are not
generated: each store module takes them through `.migrate(..)`.

### What a project holds

```text
config/app.toml           the address or broker the server uses, and the database URL with --db
src/main.rs               loads the configuration, wires the application, serves until SIGINT or SIGTERM
src/app.rs                the root module: Infra, health probes, one import per feature
src/infra.rs              AppConfig, and the global module every feature injects from
src/greetings.rs          one feature, as a module
src/greetings/service.rs  its logic
src/greetings/http.rs     its handlers: ws.rs, grpc.rs or rpc.rs for the other transports
build.rs, proto/          with grpc; every .proto under proto/ is compiled
```

A feature sees its own providers and what `Infra` re-exports. The service and the handlers carry
tests, and `src/app.rs` wires the whole application, with the values in `config/app.toml`, in one.

`config/app.toml` has one section per server or store: `[http]`, `[grpc]`, `[rpc.nats]`,
`[database]`. Environment variables override it, named `APP_` and then the section and key joined by
`__`: `APP_HTTP__ADDRESS`, `APP_RPC__NATS__URL`, `APP_DATABASE__URL`.

Created below a Cargo workspace, the project is added to the nearest workspace root's `members` as
`cargo new` does (a line says so), unless they already match it or its `exclude` covers it; a root
that cannot be parsed or edited leaves the project with an empty `[workspace]` table of its own.

## Generate a file

```bash
ulo generate <module|provider|controller|gateway|resolver> <name> [--transport <http|rpc>]
```

`ulo generate` writes one new file under `src/` and prints the lines that register it. It edits no
existing source, since rewriting a file loses its formatting and comments. It refuses to overwrite a
file and refuses a name that is not a Rust identifier.

| Kind | File | Item |
| --- | --- | --- |
| `module` | `src/<name>_module.rs` | `<Name>Module` |
| `provider` | `src/<name>.rs` | `<Name>` |
| `controller` | `src/<name>_controller.rs` | `<Name>Controller`; `--transport rpc` for RPC handlers, HTTP otherwise |
| `gateway` | `src/<name>_gateway.rs` | `<Name>Gateway` |
| `resolver` | `src/<name>_resolver.rs` | `<Name>Resolver`, an `async-graphql` root object |

```bash
ulo generate controller user_profile
# Created src/user_profile_controller.rs
#
# Declare it where the project's modules are, usually src/main.rs:
#     mod user_profile_controller;
#
# Register it in the module that serves it:
#     m.controller::<crate::user_profile_controller::UserProfileController>();
```

Run it from any directory inside the project: it writes into the `src` directory of the nearest
enclosing directory that holds a `Cargo.toml` beside one. A kind that needs a crate prints the
`Cargo.toml` line for it unless the manifest already declares that crate. A generated file carries a
test; the `provider` and `resolver` tests and the `--transport rpc` controller's test use
`tokio`'s test macro, which a `ulo new` project already depends on.

## Run with rebuild

`ulo dev` runs the project and restarts it when a `.rs`, `.toml` or `.proto` file changes.

```bash
ulo dev
ulo dev --release -p my-app
ulo dev --listen 127.0.0.1:3000
```

`--listen` holds the socket across rebuilds and hands it to the child as file descriptor 3 through
`LISTEN_FDS` (Unix only); the application adopts the inherited socket.

## Changelog

[What each release changes](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).

Some code was contributed under the MIT license alone. Keep `LICENSE-MIT` with copies of it,
whichever license you choose.
