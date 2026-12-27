# ulo-cli

`ulo` creates projects for the `ulo` framework, adds features and files to them, and runs a project,
rebuilding it when its source changes.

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

## Add a feature

```bash
ulo generate feature <name> [--http] [--rpc] [--ws] [--crud] [--entity <Name>] [--no-edit] [--dry-run]
```

```bash
ulo generate feature users
# Entity: User
#   src/users.rs          new
#   src/users/dto.rs      new
#   src/users/service.rs  new
#   src/users/http.rs     new
#   src/main.rs           + mod users;
#   src/app.rs            + m.import(crate::users::UsersModule);
#
# Created the users feature.
cargo run
curl http://127.0.0.1:3000/users
# [{"id":1,"name":"example"}]
```

`resource` is another word for `feature`, and `ulo g` for `ulo generate`. The feature is written for
the transports named by `--http`, `--rpc` and `--ws`, or else for every one the project serves:

| Transport | Served when the code under `src/` names | Handlers |
| --- | --- | --- |
| HTTP | `ulo_http_hyper::Server`, or the project depends on a host such as `ulo-http-axum` | `GET /users` |
| RPC | `ulo_rpc::Server` | `users.list` |
| WebSocket | `ulo_ws::WsModule`, with HTTP served | `list`, on a gateway at `/ws/users` |

A transport the project does not serve is refused with the lines that add it, since an application
does not start with handlers no server answers. `generate feature` does not write gRPC handlers.

With `--crud` the feature creates, finds, updates and deletes as well, over a list in memory, and has
an `error.rs` whose `UsersError` answers as not found on every transport, which adds `thiserror`:

| HTTP | RPC, prefixed `users.`, and WebSocket |
| --- | --- |
| `GET /users`, `GET /users/{id}` | `list`, `find` |
| `POST /users` | `create` |
| `PATCH /users/{id}` | `update` |
| `DELETE /users/{id}` | `delete` |

The type of one of them is named by dropping the `s`: `users` holds `User`. A name with no final `s`,
or ending in `ss`, `us`, `is`, `ws`, `ies` or `ses`, such as `status` or `billing`, is asked for, and
without a terminal needs `--entity`. Dropping the `s` is not right for every other plural (`boxes`
gives `Boxe`, `lens` gives `Len`), so pass `--entity` where the plan shows the wrong name.

A feature's routes, patterns and gateway path are not compared with what the project already answers.
`ulo generate controller users` and `ulo generate feature users` both register `GET /users`, which
compiles and fails when the application starts.

It edits three files, each only by inserting: `mod users;` in `src/main.rs`, or `src/lib.rs` in a
project whose modules are a library's, the import in the root
module's `register` or `#[module(..)]`, and the dependencies `Cargo.toml` lacks. Where it cannot
place one, it writes nothing and prints them. `--no-edit` writes the new files and prints the lines,
and `--dry-run` prints the plan alone. `--no-edit` also writes a transport the
command finds no server for, for a project that names its server in a way the table above misses. It refuses when `src/users.rs` or `src/users/` exists, and
when the project's `ulo` requirement is not the CLI's version. New files are formatted by the
project's `rustfmt` when there is one.

## Generate a file

```bash
ulo generate <module|provider|controller|gateway|resolver> <name> [--transport <http|rpc>]
```

Each of these kinds writes one new file under `src/` and prints the lines that register it, and edits
no existing file. It refuses to overwrite a file and refuses a name that is not a Rust identifier.

| Kind | File | Item |
| --- | --- | --- |
| `module` | `src/<name>.rs` | `<Name>Module` |
| `provider` | `src/<name>.rs` | `<Name>` |
| `controller` | `src/<name>_controller.rs` | `<Name>Controller`; `--transport rpc` for RPC handlers, HTTP otherwise |
| `gateway` | `src/<name>_gateway.rs` | `<Name>Gateway` |
| `resolver` | `src/<name>_resolver.rs` | `<Name>Resolver`, an `async-graphql` root object |

Every kind but `module` also takes `<feature>/<name>`, which adds to a feature that exists: the file
is `src/<feature>/<name>.rs`, and the printed lines go in `src/<feature>.rs`.

```bash
ulo generate provider users/pricing
# Created src/users/pricing.rs
#
# Declare it in src/users.rs:
#     mod pricing;
#
# Register it in the module in src/users.rs:
#     pricing::Pricing, in `providers` of #[module(..)]
```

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

Run either form from any directory inside the project: it writes into the `src` directory of the
nearest enclosing directory that holds a `Cargo.toml` beside one. A kind that needs a crate prints the
`Cargo.toml` line for it unless the manifest already declares that crate. A file of every kind but
`module` carries a test; the `provider` and `resolver` tests and the `--transport rpc` controller's test use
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
