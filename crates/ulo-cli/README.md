# ulo-cli

`ulo` creates projects for the `ulo` framework, adds servers, databases, features and files to them,
and runs a project, rebuilding it when its source changes.

## Install

```bash
cargo install ulo-cli --version 0.1.0-alpha.6
```

Rust 1.88 or later. The `dev` feature, on by default, is `ulo dev`; `--no-default-features` leaves
it out. [API docs](https://docs.rs/ulo-cli).

## Create a project

```bash
ulo new my-app http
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
ulo new <name> [WHAT..] [--transport <transport>] [--db <module>-<backend>] [--dry-run] [--yes]
```

With nothing named, in a terminal, the command asks what the project holds, shows the crates it
takes and asks whether to create it:

```text
$ ulo new shop
What will shop answer?  (space to select, Enter to accept): HTTP requests, Messages (NATS, Kafka, RabbitMQ, ...)
Which message system?: NATS
Will shop receive messages, send them, or both?: Receive
Database?: PostgreSQL
Which library?: SQLx (recommended)

shop will use 10 ulo crates and needs Rust 1.94:
  ..
Create it? yes

Created project 'shop'.
..
Next time: ulo new shop http nats postgres
```

The last line is the command that writes the same project without the questions. Esc or Ctrl-C at a
question, or a no at the end, writes nothing and exits with a failure. The questions offer one
message system and one database; name more on the command line, or add them with `ulo add`.

Nothing is asked when a word, `--transport` or `--db` is given, with `--yes`, when stdin or
stdout is not a terminal, or when `CI` is set. A script that gives the command a terminal, as
`docker run -t` does, needs a word or `--yes`; `ulo add` there needs `--yes`.

Name everything the project should have. The order does not matter.

```bash
ulo new shop http postgres nats
# Created project 'shop'.
#
# shop uses 10 ulo crates and needs Rust 1.94:
#   http                 ulo-http, ulo-http-hyper, ulo-health, ulo-health-http
#   rpc-nats             ulo-rpc, ulo-rpc-nats
#   sqlx-postgres        ulo-db-sqlx
#   every project        ulo, ulo-runtime-tokio, ulo-config, serde, tracing-subscriber
#
# Start these first:
#   NATS
#     docker run --rm -p 4222:4222 nats:2
#   PostgreSQL
#     docker run --rm -p 5432:5432 -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=app postgres:17
```

| `WHAT` | Also written as | The project gets | Health |
| --- | --- | --- | --- |
| `http` | | HTTP/1.1 on hyper | `/health/live`, `/health/ready`, `/health/started` |
| `ws` | | a WebSocket gateway on the HTTP server's port | the same HTTP probes |
| `grpc` | | gRPC from `proto/greetings.proto` | `grpc.health.v1` |
| `graphql` | | an async-graphql schema at `/graphql` | the HTTP probes |
| `rpc-tcp`, `rpc-udp` | `tcp`, `udp` | RPC over TCP or UDP | none |
| `rpc-nats`, `rpc-redis`, `rpc-rabbitmq`, `rpc-mqtt`, `rpc-kafka` | `nats`, `rabbitmq`, `mqtt`, `kafka` | RPC over a broker | none |
| `rpc-<link>-client` | `<link>-client` | an `RpcClient` over that link, to call another service | none |
| `sqlx-postgres`, `sqlx-mysql`, `sqlx-sqlite` | `postgres`, `mysql`, `sqlite` | a SQLx pool | |
| `seaorm-…`, `diesel-…` | | SeaORM or Diesel over the same three | |
| `mongodb` | `mongo` | a MongoDB client | |
| `redis-store` | | a Redis connection, to keep data in | |

With nothing named and nobody to ask, the project is `http`. `ws` and `graphql` run on the HTTP server, so naming one
adds `http`, without its sample handler. Naming only databases and clients adds `http` with its
sample. A project takes one SQL store, one RPC server and one RPC client; a second of any is
refused.

`redis` alone is refused, since it can mean `redis-store`, `rpc-redis`, `redis-client` or a
WebSocket broadcast. What `ulo new` does not write, such as `axum`, `smol`, `juniper` or `otel`, is
answered with the example that shows it.

`--transport` and `--db` name the same things: `--transport` takes `http`, `ws`, `grpc` and the
seven `rpc-*` links, and `--db` the names below. `--dry-run` prints every file the command would
write, and writes nothing.

`rpc-kafka` builds librdkafka and needs a C toolchain and `make`; `diesel-sqlite` links the system
SQLite. A broker link connects to the broker named in `config/app.toml` when the project starts, and
a client on its first call.

A database is a store module imported in `src/infra.rs`, its client re-exported there, and a section
in `config/app.toml`, `[database]` for SQL, `[mongodb]` or `[redis]`. Every feature can inject the
client, as it can the `RpcClient`, and the command prints the field to declare.

| `--db` | Client | Rust |
| --- | --- | --- |
| `sqlx-postgres`, `sqlx-mysql`, `sqlx-sqlite` | `sqlx::PgPool`, `MySqlPool`, `SqlitePool` | 1.94 |
| `seaorm-postgres`, `seaorm-mysql`, `seaorm-sqlite` | `sea_orm::DatabaseConnection` | 1.94 |
| `diesel-postgres`, `diesel-mysql`, `diesel-sqlite` | a deadpool `Pool` of diesel-async connections | 1.89 |
| `mongodb` | `mongodb::Client` | 1.88 |
| `redis` | `redis::aio::ConnectionManager` | 1.88 |

The generated manifest states the Rust version the combination needs, 1.89 with `graphql`, and the
command refuses to write when the installed `rustc` is older. Migrations are not generated: each
store module takes them through `.migrate(..)`.

### What a project holds

```text
config/app.toml           a section per server, client and database: its address or URL
src/main.rs               loads the configuration, wires the application, serves until SIGINT or SIGTERM
src/app.rs                the root module: Infra, health probes, one import per feature
src/infra.rs              AppConfig, and the global module every feature injects from
src/greetings.rs          one feature, as a module
src/greetings/service.rs  its logic
src/greetings/http.rs     its handlers, one file per server: ws.rs, grpc.rs, rpc.rs, graphql.rs
src/graphql.rs            with graphql: the schema, and the module that binds its engine
build.rs, proto/          with grpc; every .proto under proto/ is compiled
```

A feature sees its own providers and what `Infra` re-exports. The service and the handlers carry
tests, and `src/app.rs` wires the whole application, with the values in `config/app.toml`, in one.

`config/app.toml` has one section per server, client or store: `[http]`, `[grpc]`, `[rpc.nats]`,
`[rpc.nats_client]`, `[database]`. Environment variables override it, named `APP_` and then the section and key joined by
`__`: `APP_HTTP__ADDRESS`, `APP_RPC__NATS__URL`, `APP_DATABASE__URL`.

Created below a Cargo workspace, the project is added to the nearest workspace root's `members` as
`cargo new` does (a line says so), unless they already match it or its `exclude` covers it; a root
that cannot be parsed or edited leaves the project with an empty `[workspace]` table of its own.

## Add to a project

```bash
ulo add [WHAT..] [--dry-run] [--yes]
ulo add --list
```

`ulo add` takes the words `ulo new` does, in a project `ulo new` wrote or one laid out like it, from
any directory inside it.

In a terminal it prints the changes and asks `Apply?` before writing them; Esc, Ctrl-C or a no
writes nothing and exits with a failure. With no `WHAT` it first asks what to add, offering what the
project does not hold and can take beside what it does, and ends with the command that adds the same.
`--yes` writes without asking. Without a terminal, or with `--yes`, `WHAT` is required and the
changes are written as they are printed.

```bash
ulo add nats
#   Cargo.toml            + ulo-rpc = "=0.1.0-alpha.6"
#   Cargo.toml            + ulo-rpc-nats = "=0.1.0-alpha.6"
#   config/app.toml       + [rpc.nats] url = "nats://127.0.0.1:4222"
#   src/infra.rs          + the setting `url: String` at `rpc.nats` in `AppConfig`
#   src/main.rs           + the server ulo_rpc::Server::new(ulo_rpc_nats::Nats::url(settings.rpc.nats.url))
#   src/greetings.rs      + mod rpc;
#   src/greetings.rs      + m.controller::<rpc::GreetingsRpc>();
#   src/greetings/rpc.rs  new
#
# Start these first:
#   NATS
#     docker run --rm -p 4222:4222 nats:2
# Run `cargo check`: `ulo add` does not build what it edits.
```

On a new project, `ulo new shop postgres` followed by `ulo add nats` writes what
`ulo new shop postgres nats` does, except that the `http` added for a project of databases and
clients alone stays.

The dependencies, settings and the server or client are added together or not at all. Where a line
has nowhere to go, nothing is written, the command prints every line to add by hand and exits with a
failure. It only inserts into existing files, `rust-version` in `Cargo.toml` being the one value it
replaces.

The sample handler is written while the starter feature is as `ulo new` left it:
`src/greetings/service.rs` unchanged, `src/greetings.rs` declaring, re-exporting and exporting it
and imported by the root module, and no handler file of that name. Otherwise the server is added without a handler, the
command exits successfully and names the command that writes one. `graphql` then gets a
`src/graphql.rs` with a query of its own, `{ ping }`.

A capability is already added when `Cargo.toml` lists its crates, and adding it again changes
nothing. When no code under `src/` names its server or module, as after `cargo add ulo-ws`, the
command writes nothing and prints the lines that are missing. An HTTP host such as `ulo-http-axum` counts as `http`. A link's server and
client share their crates and are told apart by `[rpc.<link>]` and `[rpc.<link>_client]` in
`config/app.toml`.

It refuses, writing nothing: a second SQL store, RPC server or RPC client; a project whose `ulo`
requirement is not the CLI's version; one that takes `ulo` by path, git or workspace, for which it
prints the lines; a smol project; a read-only file; a settings struct that code under `src/` or
`tests/` writes out field by field; and an installed `rustc` older than the project
would need.

## Add a feature

```bash
ulo generate feature <name> [--http] [--rpc] [--ws] [--grpc] [--crud] [--entity <Name>] [--no-edit] [--dry-run]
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
the transports named by `--http`, `--rpc`, `--ws` and `--grpc`, or else for every one the project
serves:

| Transport | Served when the code under `src/` names | Handlers |
| --- | --- | --- |
| HTTP | `ulo_http_hyper::Server`, or the project depends on a host such as `ulo-http-axum` | `GET /users` |
| RPC | `ulo_rpc::Server` | `users.list` |
| WebSocket | `ulo_ws::WsModule`, with HTTP served | `list`, on a gateway at `/ws/users` |
| gRPC | `ulo_grpc::Server` | `users.v1.Users/List`, declared in `proto/users.proto` |

A transport the project does not serve is refused, since an application does not start with handlers
no server answers. The refusal names the `ulo add` command that adds it, or prints the lines where
`Cargo.toml` already lists its crates.

A gRPC feature has a `.proto` of its own, `proto/<name>.proto` in the package `<name>.v1`, with a
service named after the feature. The build script `ulo new` and `ulo add` write compiles every
`.proto` under `proto/` and takes no edit, and a project with no build script is given that one. The
command also takes a script that gives `compile` a list naming `proto/<name>.proto`. It refuses any
other script, and one that sets `out_dir`, writing nothing and printing the line to add, since the handlers would include code
nothing generates. It also refuses where a `.proto` of the project already declares the package
`<name>` or `<name>.v1`, a name that is not words with one `_` between them, and one the `.proto`
gives a message, such as `list_request`.

With `--crud` the feature creates, finds, updates and deletes as well, over a list in memory, and has
an `error.rs` whose `UsersError` answers as not found on every transport, which adds `thiserror`:

| HTTP | RPC, prefixed `users.`, and WebSocket | gRPC, on `users.v1.Users` |
| --- | --- | --- |
| `GET /users`, `GET /users/{id}` | `list`, `find` | `List`, `Find` |
| `POST /users` | `create` | `Create` |
| `PATCH /users/{id}` | `update` | `Update` |
| `DELETE /users/{id}` | `delete` | `Delete` |

The type of one of them is named by dropping the `s`: `users` holds `User`. A name with no final `s`,
or ending in `ss`, `us`, `is`, `ws`, `ies` or `ses`, such as `status` or `billing`, is asked for, and
without a terminal needs `--entity`. Dropping the `s` is not right for every other plural (`boxes`
gives `Boxe`, `lens` gives `Len`), so pass `--entity` where the plan shows the wrong name.

A feature's routes, patterns and gateway path are not compared with what the project already answers.
`ulo generate controller users` and `ulo generate feature users` both register `GET /users`, which
compiles and fails when the application starts.

It edits three existing files, each only by inserting: `mod users;` in `src/main.rs`, or `src/lib.rs` in a
project whose modules are a library's, the import in the root
module's `register` or `#[module(..)]`, and the dependencies `Cargo.toml` lacks, `ulo-build` among the build
dependencies for gRPC. It never edits a build script. Where it cannot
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

The code that `ulo new`, `ulo add` and `ulo generate` write into a project is yours. Use it under
any license, with no attribution to ulo.
