# Changelog

Notable changes to the ulo crates, which release together at one version. The format is
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Every version so far is a pre-release, and
any of them may break the one before.

## [Unreleased]

## [0.1.0-alpha.6] - 2026-12-29

### Added

- `ulo-cli`: `ulo generate feature users --grpc` adds gRPC methods to a feature, with
  `proto/users.proto` in the package `users.v1`, and five methods with `--crud`. A project that
  serves gRPC gets them without the flag. It writes nothing where the build script would not compile
  the new file, and prints the line to add. ([#575])
- `ulo-cli`: in a terminal, `ulo new shop` with nothing named asks what the project answers, its
  message system and direction, and its database and library, then confirms; `ulo add` with nothing
  named asks what to add. `ulo add` shows its changes and asks before writing them. Each prints the
  command that does the same without questions. `--yes` asks nothing, and a run without a terminal
  asks nothing. ([#574])
- `ulo-cli`: `ulo add nats postgres` adds to a project what `ulo new` takes by name. It adds the
  dependencies, settings and the server or client, or writes nothing and prints the lines, and writes
  a sample handler while the starter feature is unchanged. `--dry-run` shows the changes and `--list`
  the capabilities. `ulo generate feature` names the `ulo add` command for a transport the project
  does not serve. ([#573])
- `ulo-cli`: `ulo new shop http postgres nats` writes one project holding everything named: several
  servers, GraphQL, an RPC client, a SQL store, MongoDB and Redis. It prints what it chose and what
  to start first, and `--dry-run` prints every file and writes nothing. `--transport` and `--db`
  write what they wrote. It refuses to write when the installed `rustc` is older than the project
  needs. ([#572])
- `ulo-cli`: `ulo generate feature users` (or `resource`) adds a feature folder to a project, with
  handlers for the HTTP, RPC and WebSocket transports it serves and, with `--crud`, five operations
  over a list in memory. It adds the `mod` line, the import in the root module and the dependencies,
  or writes nothing. `provider`, `controller`, `gateway` and `resolver` accept `<feature>/<name>`,
  and `ulo g` is short for `ulo generate`. ([#570])

### Changed

- The crates are licensed MIT or Apache-2.0, at your option. Versions already published stay MIT.
  ([#571])
- `ulo-cli`: the code that `ulo new`, `ulo add` and `ulo generate` write into a project is yours to
  use under any license, with no attribution to ulo. ([#577])
- `ulo-cli`: `ulo generate module users` writes `src/users.rs`, where it wrote `src/users_module.rs`.
  ([#570])
- Every published crate has a README on its crates.io page. ([#567])
- `ulo-cli`: `ulo new` lays a project out by feature. The sample is `src/greetings.rs` with
  `src/greetings/`, a global module in `src/infra.rs` holds the settings and the database client that
  every feature can inject, and `src/database.rs` is gone. `config/app.toml` has one section per
  server or store, so a new project reads `APP_HTTP__ADDRESS` where an earlier one reads
  `APP_SERVER__ADDRESS`. A gRPC project compiles every `.proto` under `proto/`, and a new project is
  `rustfmt`-clean. Existing projects are unaffected. ([#566])
- The crates that come with others, such as `ulo-macros` and `ulo-server-hyper`, say in their
  crates.io description that applications do not, or seldom, list them. ([#564])
- `ulo-cli`: `ulo new` writes `127.0.0.1:4100` as the address of an RPC TCP project. It wrote port
  7000, which macOS AirPlay Receiver listens on. ([#561])

### Fixed

- `cargo install --locked ulo-cli` builds with no yanked dependency. ([#569])
- `ulo-rpc-nats`, `ulo-otel-otlp`: no deprecation warnings on rustls 0.23.49. ([#569])
- Every published crate's package contains the MIT license text. ([#565])
- The docs.rs pages of `ulo-db-sqlx`, `ulo-db-diesel`, `ulo-db-seaorm`, `ulo-config`,
  `ulo-transport`, `ulo-otel-otlp`, `ulo-conformance-support`, `ulo-http-conformance`,
  `ulo-rpc-conformance` and `ulo-db-conformance` list the items behind their features. ([#565])
- `ulo-ws`: a `cancel` sent right behind its message cancels it. It was dropped. ([#561])
- `ulo-grpc`: a client endpoint with no scheme or no host fails `wire()`. It started, and every call
  failed. ([#561])

## [0.1.0-alpha.5] - 2026-12-27

### Fixed

- `ulo-cli`: RPC projects written by `ulo new` start again. In alpha.4 they stopped with "the link has no
  tokio runtime". ([#559])
- `ulo-rpc-*` (tokio links), `ulo-ws-redis`: a link built outside a tokio runtime, with no handle given,
  uses the runtime running at its first use. ([#559])

## [0.1.0-alpha.4] - 2026-12-26

This section lists breaking changes and security fixes only.

### Changed

- **Breaking:** `ulo-http`, `ulo-grpc`, `ulo-ws`: `WithHttpStatus`, `WithGrpcCode` and `WithCloseCode` are sealed and gain a read-back method (`http_status`, `grpc_code`, `close_code`). ([#558])
- **Breaking:** `ulo`, `ulo-transport`, `ulo-config`, `ulo-rpc`, `ulo-grpc`, `ulo-ws`, `ulo-net`: struct variants of public error enums, and error structs (`Refused`, `NoDestination`, `NoTimer`, `Misconfigured`, `FrameTooLarge`, `NameTooLong`, `FrameUnencodable`, `NoIoDriver`, `ZeroInterval`, `Closed`), are `#[non_exhaustive]`. Code outside the crate builds them through constructors and matches with `..`. `ActivationError::NotListening` gains `endpoint`. ([#558])
- **Breaking:** `ulo`: `StartupError::Connect` and `LoadError::Connect` are `Connect { error, teardown }`, with `error` boxed; `StartupError` no longer converts from `ConnectError`. `LookupError::Construct` and `ShutdownFailure::Hook` hold a boxed `reason`. `Redacted::into_inner` is gone; `Redacted::original` borrows. `Meta` no longer requires `Default`. `ControllerHandle` is no longer `RefUnwindSafe`. ([#558])
- **Breaking:** `ulo-transport`: `ExtractError` variants are `#[non_exhaustive]`. ([#558])
- **Breaking:** `ulo-rpc`: every struct variant of `Frame` is `#[non_exhaustive]`; a link builds one through `Frame::req`, `evt`, `res`, `err`, `item` and `end`. ([#558])
- **Breaking:** `ulo-handler-codegen`: `Param` gains `gates`. ([#558])
- **Breaking:** `ulo-runtime-conformance`: `Harness::workers` is a required method. ([#558])
- **Breaking:** `App::listen` refuses every controller no queued server serves, and a WebSocket gateway on the HTTP server's port in an application importing no `WsModule` is `WiringError::NotImported`. ([#558])
- **Breaking:** A route segment beginning with `:` or `*` is a compile error on a route literal and a `Configure` entry for a joined pattern. ([#558])
- **Breaking:** A field set from `Default` is marked `#[construct(default)]`; `#[injectable(default)]` and `#[controller(default)]` on a field are compile errors naming it. ([#558])
- **Breaking:** `#[controller]` writes `impl Controller` under the type's own bounds, so a controller with no `#[handlers]` impl compiles and is refused at `wire()`. ([#558])
- **Breaking:** `ModuleDef::meta::<T>()` requires `T: Meta + Default`; `ModuleDef::meta_with(init)` takes a type with no `Default`. ([#558])
- **Breaking:** `HealthGrpc` imported from several modules is one bridge; two imports with different intervals fail `wire()` with `WiringError::DifferingSettings`. ([#558])
- **Breaking:** `ulo-health-http` mounts the three probes as handlers of one controller, `Probes`. ([#558])
- **Breaking:** `Spawn::spawn_blocking` is a required method. ([#558])
- **Breaking:** `TestServer::start_on` and the tokio and smol `testing::start` take `impl Into<TestApp>`. `TestApp::override_value` and its siblings drop the replaced binding's readiness check and lifecycle hooks. ([#558])
- **Breaking:** `Scalar::Integer` holds an `i128`. The unit `Defaults` is no longer a `Source`; use `Defaults::of::<T>()`. `Values::set` on a path holding `[` or `]` fails the source. ([#558])
- **Breaking:** `AppBuilder::runtime` after `.timer` keeps the timer as the app clock. ([#558])
- **Breaking:** `ulo-runtime-smol`: `Smol::block_on` returns `io::Result`. `ulo-runtime-tokio`: a failure to start the signal thread is `RunError::Signals`. ([#558])
- **Breaking:** `ulo-graphql-http`: `subscriptions` and `connection_init_timeout` are behind the default `subscriptions` feature. ([#558])
- **Breaking:** `ulo-http-rocket` requires rocket 0.5.4 and rustc 1.89. ([#558])
- **Breaking:** `ulo-net`: `into_std` and `Activation::take` answer `(TcpListener, Hold)`. `ClientTls` is added; `ulo-rpc-tcp`, `ulo-rpc-tcp-smol` and `ulo-rpc-tcp-core` take it where they took an `Arc<rustls::ClientConfig>` (`ClientTls::from_config`). ([#558])
- **Breaking:** `ulo-http`: `LastEventId`'s field is `String`; the bare extractor fails `Missing` without the header. ([#558])
- **Breaking:** `FromCall` gains `from_call_optional`. `Option<Bytes>` and `Option<BodyStream>` are `None` for an empty body. `Json` and `Form` decide an empty body before the media type. ([#558])
- **Breaking:** `ulo-db-conformance`: `Reader` is public. ([#558])
- **Breaking:** A method no route declares answers 501 `Unimplemented` where it answered 405. ([#558])
- **Breaking:** A preflight's `Access-Control-Allow-Methods` lists the methods the matched route declares. ([#558])
- **Breaking:** A repeated key in `Query<HashMap<String, String>>` fails naming the key. ([#558])
- **Breaking:** A 1xx, 204, 205 or 304 response reaches the host with an empty body; a final 1xx from a handler is a 500. ([#558])
- **Breaking:** An HTTP/1.1 request with no `Host`, two `Host` lines, `Content-Length` beside `Transfer-Encoding`, or a `websocket` upgrade carrying `Transfer-Encoding`, is answered 400 with `Connection: close`. ([#558])
- **Breaking:** `MaxBody` bounds every read of the body, including a guard's, a middleware's and an upgrade handler's. ([#558])
- **Breaking:** A path parameter that is not UTF-8 once decoded fails with `Malformed` (400). ([#558])
- **Breaking:** A TLS connection is served the protocol its ALPN settled. ([#558])
- **Breaking:** `ulo-http-rocket`: a response holding a non-UTF-8 header value, or a known-length body that fails while collected, is answered with the app's 500. ([#558])
- **Breaking:** A handshake whose `Origin` is not the server's own is refused 403. An empty `origins([])` fails `prepare`. ([#558])
- **Breaking:** A close by kind on 3000, 3003 or 3008 carries the kind ahead of its reason. ([#558])
- **Breaking:** A JSON `data` that does not decode as `T` is `Mismatched`, `Unprocessable`. ([#558])
- **Breaking:** A message without an `id` to a streaming handler is refused `bad_request`. ([#558])
- **Breaking:** `Overflow::DropOldest` never drops a single answer, an error envelope or a stream's last frame. ([#558])
- **Breaking:** `pong_timeout` bounds a write. ([#558])
- **Breaking:** A table dropped without `close` aborts its connections. ([#558])
- **Breaking:** Conformance: four handshake scenarios and `close_ends_the_stream_with_an_end_of_file` fail a server that admits a bad head or ends a connection after a close without `close_notify`. ([#558])
- **Breaking:** `Payload<T>` and an `Inbound<T>` item that parse and do not fit `T` fail as `Mismatched`, answered `unprocessable`. `undecodable_payload_is_bad_request` is `undecodable_payload_is_refused`. ([#558])
- **Breaking:** A call whose `deadline-ms` is zero is answered `timeout` before admission. `deadline-ms` is matched without regard to case. ([#558])
- **Breaking:** A call on an `RpcClient` after its close fails `Unavailable` with `client_closed`. ([#558])
- **Breaking:** A link whose inbound stream ends outside the drain answers every call in flight `unavailable`. ([#558])
- **Breaking:** An over-limit frame is dropped and the connection is kept; a peer not reading its answers stops being read; an idle connection is closed after 60 s. ([#558])
- **Breaking:** A `Bytes` request or reply on a link with no binary payload fails `BadRequest` with `binary_unsupported`. ([#558])
- **Breaking:** Conformance: `a_reply_to_a_caller_its_link_lost_cancels_disconnected` fails a link that delivers `cancel` with no reply path for a lost caller and answers a later reply send with a string error or `Ok`. `a_parked_request_ends_too_large_when_its_server_s_link_refuses_an_item` and `two_instances_answering_requests` are added. ([#558])
- **Breaking:** A host name and port (`billing:7000`) is resolved for TCP, TCP-smol and UDP. ([#558])
- **Breaking:** A url that does not parse is refused by `usable` on NATS, MQTT and Redis, so `RpcClient::new` answers `UnusableLink`. ([#558])
- **Breaking:** Redis, MQTT and Kafka end a connect at `connect_within` (30 s unset) as `ConnectTimedOut`. ([#558])
- **Breaking:** RabbitMQ declares queues and exchanges durable and publishes persistent, so `listen` is refused where the broker holds a non-durable one; a url naming an IPv6 host dials it. ([#558])
- **Breaking:** NATS sends the url's user and password or token, and adds `NatsAuth` and `Nats::auth`. ([#558])
- **Breaking:** MQTT percent-decodes a url's user and password. ([#558])
- **Breaking:** Kafka refuses a broker entry holding `@` or not of the form `[scheme://]host:port`, and a server pattern that is not a valid topic, at `prepare`. A client's reply consumer reads every partition of the reply topic outside any group. ([#558])
- **Breaking:** UDP drops a request datagram repeated while its call is in flight. ([#558])
- **Breaking:** `gzip` requests are decompressed and `grpc-accept-encoding` is written on every response; `.accept_encodings([])` keeps the refusal. ([#558])
- **Breaking:** A message past 4 MiB is `RESOURCE_EXHAUSTED`. A client stream the caller resets ends with `CANCELLED`. ([#558])
- **Breaking:** A status's message and details pass through the app's redaction. ([#558])
- **Breaking:** `bind` writes `SERVING` only to a service health has no status for. ([#558])
- **Breaking:** `ErrorKind` gains `Cancelled` (HTTP 499, gRPC `CANCELLED`, the envelopes' `cancelled`, a WebSocket refusal's 1001). ([#558])
- **Breaking:** Every transport sends an error's message and details through the app's redaction. A URL in an endpoint is reported without userinfo, query or fragment, `[unreadable]` where it does not read as a host. ([#558])
- **Breaking:** `Debug` of `UpgradeHead`, `RequestHead`, `Header`, `GrpcMetadata`, `CallHeaders`, `ConnectionInit`, `GqlRequest`, `OtelOptions` and `TrySendError` prints names and keys, no values. ([#558])
- **Breaking:** `Json`, `Form`, `Query`, `Path` and `Payload` decode failures name no value the caller sent. ([#558])
- **Breaking:** `Permanent`'s `Display` writes the label `permanent failure` and none of the wrapped error. ([#558])
- **Breaking:** `GraphqlModule` and both GraphQL engines answer a request fault before the context is resolved. ([#558])
- **Breaking:** `ulo-db-diesel` refuses a Postgres url that does not name `sslmode=disable` (an unset `sslmode` and `prefer` included), a MySQL url with `require_ssl=true`, and a `wait_timeout_secs` of 0. ([#558])
- **Breaking:** `ulo-db-seaorm` waits 5 s for a pooled connection where it waited 30 s. ([#558])
- **Breaking:** `ulo-config`: `deny_unread` over an unprefixed `Env::process()` is refused at `wire()`. ([#558])
- **Breaking:** A failed `connect` or `listen()` runs the `OnModuleDestroy` hooks of what had initialized. ([#558])
- **Breaking:** A per-execution build that fails is kept for its execution. ([#558])
- **Breaking:** `ulo-health`: a check still running when the runtime has shut down is down with `ulo::RuntimeShutDown`. ([#558])

### Removed

- **Breaking:** `ulo-http`: the `tokio-io` feature is removed; `Upgraded::from_tokio` is `Upgraded::from_futures(io.compat())`; `HttpCx::take_upgrade` yields a connection only after an `UpgradeHandler` has run. `Upgraded` implements `futures-io`'s `AsyncRead` and `AsyncWrite` alone. ([#558])
- **Breaking:** `ulo-rpc-tcp-core`: `Core::client_addr` is gone; `Core::prepare` takes the runtime a host name resolves on and is `async`; `CUT_GRACE` is `ulo_transport::CUT_GRACE`. ([#558])
- **Breaking:** `ulo-grpc`: `GrpcHealth::delegate_overall` and `GrpcHealth::set` are removed. `ulo_grpc::ClientTls` is `ulo_net::ClientTls` re-exported, and `GrpcEndpoint` and `GrpcClientModule` are no longer `UnwindSafe` or `RefUnwindSafe`. ([#558])

### Security

- `ulo-graphql-http`: a GET whose operation type cannot be read is refused with 405. Before, a
  cross-site GET could run a mutation for a user signed in by cookie. ([#557])

## [0.1.0-alpha.3] - 2026-11-17

This section lists breaking changes only.

### Changed

- **Breaking:** `ulo`: `WiringError` gains `DuplicateSetting` and `ScopeViolation` carries `controller`. `Controller` has no methods; a hand-written controller moves `mount` into `impl Handlers`, which `ModuleDef::controller` requires. ([#438])
- **Breaking:** `ulo-http`, `ulo-rpc`: the ability flags of `BackendLimits`, `EmbedLimits` and `Capabilities` are private, read through `bool` accessors and declared absent with `without_<ability>(reason)`. `Embed::STRIPS_PREFIX` is the `strips_prefix` ability. ([#438])
- **Breaking:** `body_limit`, `BodyLimit`, `message_limit` and `Core::limit` are `max_body`, `MaxBody`, `max_message` and `Core::max_frame`. The `#[ulo_ws::gateway]` key is `max_message`. ([#438])
- **Breaking:** `ulo-transport`: `CallError::with_grpc_code` and `grpc_code` move to `ulo_grpc::WithGrpcCode`. ([#438])
- **Breaking:** `ulo-handler-codegen`: `protocol::outside_routes` is `outside_handlers`. ([#438])
- **Breaking:** `ulo-ws`, `ulo-ws-hyper`: the `conformance-probe` test support is doc-hidden. ([#438])
- **Breaking:** `#[routes]` is `#[handlers]`; the impl's type must be a `#[controller]`. ([#438])
- **Breaking:** A framework marker under a qualifier other than `ulo` is a compile error. Under a renamed dependency, write `#[ulo::guards]`. ([#438])
- **Breaking:** `ulo-ws`: `ConnectRefused::code` and `close_code` use `CloseCode`; `Connection::close` returns `Result<(), CloseCodeError>`. ([#438])
- **Breaking:** `ulo-ws`: a refusal before the upgrade answers the status and headers HTTP answers its error with, with the server's `challenge` and `Retry-After`. Close reasons of kinds sharing a code are prefixed with the kind. ([#438])
- **Breaking:** `ulo-rpc`: `Link::listen` takes `&[Subscription]`. `Capabilities::new` holds `every_instance`; a link whose caller addresses one server declares `without_every_instance(reason)`. `NameTooLong` is a new link error, answered `BadRequest` with reason `name_too_long`. `Link::subscribable` is a defaulted method; a wrapper link forwards it. ([#438])
- **Breaking:** `ulo-rpc-rabbitmq`: events publish to the fanout exchange `ulo.rpc.event.<pattern>`. A server of an earlier release does not bind to it, so events between mixed releases are dropped. A pattern over 241 bytes (208 for `every_instance`) fails the start. ([#438])
- **Breaking:** `ulo-rpc-tcp-core`: a frame over `max_frame` whose first 4 KiB name its call is answered `payload_too_large`. ([#438])
- **Breaking:** `ulo-rpc`: a streamed call's queue holds 4 MiB of unread items (`Server::max_queued_bytes`). ([#438])
- **Breaking:** `ulo-rpc-kafka`: `listen` fails `Bind` with `ConnectTimedOut` after `connect_within`, 30 s unset. ([#438])
- **Breaking:** `ulo-grpc`: a rejected metadata entry fails the reply; `into_grpc_reply` and its siblings answer `Result<_, IntoReplyError>`. ([#438])
- **Breaking:** `ulo-ws-redis`: `Redis::settings` reports `username`; two imports differing in ACL user are refused, and a host's ASCII case is folded. ([#438])
- **Breaking:** `ulo-graphql-ws`: `InitTimeout` has a private field; build one with `InitTimeout::new`. ([#438])
- **Breaking:** RPC transports: a panic in a link task ends the server as `ServeEnd::Panicked`. ([#438])

## [0.1.0-alpha.2] - 2026-11-03

No notes were written for this release.

## [0.1.0-alpha.1] - 2026-10-17

The first pre-release of the rebuilt framework.

[Unreleased]: https://github.com/ulo-rs/ulo/compare/v0.1.0-alpha.6...HEAD
[0.1.0-alpha.6]: https://github.com/ulo-rs/ulo/compare/v0.1.0-alpha.5...v0.1.0-alpha.6
[0.1.0-alpha.5]: https://github.com/ulo-rs/ulo/compare/v0.1.0-alpha.4...v0.1.0-alpha.5
[0.1.0-alpha.4]: https://github.com/ulo-rs/ulo/compare/v0.1.0-alpha.3...v0.1.0-alpha.4
[0.1.0-alpha.3]: https://github.com/ulo-rs/ulo/compare/v0.1.0-alpha.2...v0.1.0-alpha.3
[0.1.0-alpha.2]: https://github.com/ulo-rs/ulo/compare/v0.1.0-alpha.1...v0.1.0-alpha.2
[0.1.0-alpha.1]: https://github.com/ulo-rs/ulo/releases/tag/v0.1.0-alpha.1
[#438]: https://github.com/ulo-rs/ulo/pull/438
[#557]: https://github.com/ulo-rs/ulo/pull/557
[#558]: https://github.com/ulo-rs/ulo/pull/558
[#559]: https://github.com/ulo-rs/ulo/pull/559
[#561]: https://github.com/ulo-rs/ulo/pull/561
[#564]: https://github.com/ulo-rs/ulo/pull/564
[#565]: https://github.com/ulo-rs/ulo/pull/565
[#566]: https://github.com/ulo-rs/ulo/pull/566
[#567]: https://github.com/ulo-rs/ulo/pull/567
[#569]: https://github.com/ulo-rs/ulo/pull/569
[#570]: https://github.com/ulo-rs/ulo/pull/570
[#571]: https://github.com/ulo-rs/ulo/pull/571
[#572]: https://github.com/ulo-rs/ulo/pull/572
[#573]: https://github.com/ulo-rs/ulo/pull/573
[#574]: https://github.com/ulo-rs/ulo/pull/574
[#575]: https://github.com/ulo-rs/ulo/pull/575
[#577]: https://github.com/ulo-rs/ulo/pull/577
