# ulo-ws-conformance

The conformance suite every `ulo-ws` server runs. A server is what accepts the WebSocket
connections of an app's gateways: `ulo-ws-hyper`'s standalone server, the HTTP server whose port
the gateways share, a web framework an `Embed` adapter hosts the app in, or one written outside the
`ulo` repository. One macro stamps the suite's 47 scenarios as `#[test]`s against the server: the
upgrade handshake and each way it is refused, the Origin check, subprotocol and extension
negotiation, the message envelope, the protocol's own rules (masking, reserved opcodes, control
frames, fragments, the close echo), close codes by the kind of refusal, keep-alive pings and the lost
connection, the connect and disconnect hooks, connection and message limits, a stream reply's end,
and a drain. A server whose `tests/conformance.rs` passes keeps the same promises as the servers
`ulo` ships, each of which runs the suite in CI.

## Install

The suite is a dev-dependency of the server crate. The example below runs it against
`ulo-ws-hyper`'s standalone server, which stands in for yours:

```toml
[dev-dependencies]
ulo = "=0.1.0-alpha.5"
ulo-http = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
ulo-ws-conformance = "=0.1.0-alpha.5"
ulo-ws-hyper = "=0.1.0-alpha.5"
tokio = { version = "1", features = ["rt-multi-thread", "net", "time"] }
tokio-util = { version = "0.7", features = ["compat"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one. The suite names no runtime and brings none: the host below supplies tokio, and
a server on smol or another runtime supplies that instead.

## First run

`tests/conformance.rs`:

```rust
use std::future::Future;
use std::io;

use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncReadCompatExt;
use ulo::app::Connected;
use ulo::{App, BoundAddr};
use ulo_http::Upgraded;
use ulo_runtime_tokio::Tokio;
use ulo_ws_conformance::{Host, Port, ws_conformance_suite};
use ulo_ws_hyper::ReadCount;

struct Standalone {
    read_count: ReadCount,
}

impl Host for Standalone {
    type Runtime = Tokio;
    type Stream = Upgraded;

    const PORT: Port = Port::Own;
    // hyper's graceful shutdown closes a connection that is idle between requests.
    const CLOSES_IDLE_AT_DRAIN: bool = true;

    fn runtime() -> Tokio {
        Tokio::current()
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|error| ulo_ws_conformance::startup_failed!("a tokio runtime for the scenario: {error}"))
            .block_on(fut)
    }

    fn bind(app: App<Connected>) -> (App<Connected>, Self) {
        let server = ulo_ws_hyper::Server::new("127.0.0.1:0");
        let read_count = server.read_count();
        (app.bind(server), Standalone { read_count })
    }

    fn connections_read(&self) -> Option<usize> {
        Some(self.read_count.get())
    }

    async fn connect(addresses: &[BoundAddr]) -> io::Result<Upgraded> {
        TcpStream::connect(addresses[0].addr).await.map(|stream| Upgraded::from_futures(stream.compat()))
    }
}

ws_conformance_suite!(Standalone);
```

`cargo test --test conformance` runs every scenario as a test of its own, named after the scenario.

Your server takes `Standalone`'s place, as a type implementing `Host`:

- `bind(app)` binds the server under test to the suite's app, connected and not yet listening, on a
  port the OS chooses, and hands back the host value the scenario reads the server through. The
  suite then runs `listen()` and serves the app.
- `connect(addresses)` opens one connection to the address the server serves on: a TCP stream, or
  whatever the server's client end is, on `futures-io`'s traits.
- `runtime()` answers the app's runtime and `block_on` runs a scenario to its end from a plain
  `#[test]` thread, on an executor that runs the tasks the runtime spawns.
- `serve(app)` is defaulted to the addresses the app's servers bound and `App::serve` until a
  close. A server the app does not bind, such as a framework hosting the app on a listener of its
  own, overrides it to bind that listener and serve through its adapter.

## What a host declares

Four declarations say what the server does where servers differ. `PORT` and `connections_read`
have no default; `CLOSES_IDLE_AT_DRAIN` is `false` and `why_not_upgrades` is `None` unless declared.

- `PORT` is the gateways the server serves: `Port::Own` for a standalone server, `Port::Http` for
  one serving the HTTP server's port through the hand-off `WsModule` registers. The suite declares
  every gateway twice and serves the set `PORT` names.
- `CLOSES_IDLE_AT_DRAIN` is `false` unless declared. It says whether the server closes a connection
  that is idle between requests when its drain begins, as hyper's graceful shutdown does, rather
  than keeping it open and answering a request that arrives on it. `handshake_refuses_during_the_drain`
  holds the server to the value declared.
- `why_not_upgrades()` is `None` unless the server cannot hand a gateway on its port the connection
  a 101 upgrades. For a server declaring a reason, `handshake_upgrades_as_the_host_declares` requires
  `listen()` to refuse the suite's app, which serves gateways on the server's port, naming the
  reason; every other scenario is skipped, the reason written to standard error. A framework host
  answers what its adapter's `EmbedLimits::why_not_upgrades` says rather than writing it again.
- `connections_read()` answers how many connections the server has accepted and read from, each
  counted at its first read, or `None` from a server that cannot count. The drain scenario fails on
  `None`, naming the declaration; such a server declares that scenario not applicable.

`not_applicable { scenario: "reason" }` is for a scenario the server's own policy rules out, such as
a wire check its HTTP layer makes before the gateway sees the request:

```text
ws_conformance_suite!(Standalone; not_applicable {
    subprotocol_choice: "the server drops `Sec-WebSocket-Protocol` from the 101",
});
```

The test is stamped `#[ignore = "<reason>"]`, so the report counts it as ignored and prints the
reason, and a name that is no scenario fails to compile. `cargo test -- --ignored` runs it:
`handshake_refuses_during_the_drain` fails at once on a server that cannot count its connections,
and any other scenario passes or fails on what the server does.

## Scenarios

The scenarios are the functions of the [`cases`](https://docs.rs/ulo-ws-conformance/latest/ulo_ws_conformance/cases/)
modules, each generic over the host, so a server crate runs one alone to debug it. The suite's own
client writes the upgrade request and reads the answer as the server wrote it, then speaks
`async-tungstenite` over the same stream, so no server library's client sits between the suite and
the wire.

Four scenarios hold a server to refusing a handshake for its head: one with no `Host`
(RFC 6455 §4.2.1), with two `Host` lines (RFC 9112 §3.2), with `Transfer-Encoding`, whose body a
101 would hand to the connection unread, and with `Content-Length` beside `Transfer-Encoding`
(§6.3). Each wants one 400 and then the end of the connection, with a handshake pipelined behind it
left unanswered. `GatewayTable::handshake` refuses all four itself, with `Connection: close` on the
refusal. A server written over it hands it the header lines as the client sent them and closes the
connection once that refusal is written. These four hold every server: naming one in
`not_applicable` fails to compile. The scenarios speak HTTP/1.1 and say nothing of HTTP/1.0: a
refusal carries the request's version, so a hyper server closes an HTTP/1.0 `keep-alive`
connection after it, and a host that builds its response without that version, salvo and rocket,
keeps the connection and answers the request behind it. A request that is no handshake is the
server's own to frame: the table refuses it without `Connection: close`, so a server that frames a
body by `Content-Length` alone, as `community-ws` does, closes the connection after any request
carrying `Transfer-Encoding` rather than read what follows as the next request.

One scenario, `close_ends_the_stream_with_an_end_of_file`, holds a server to ending a connection it
has closed. After a close handshake the server began, the client's stream reads `Ok(0)`, a clean end
of stream. A stream read that fails with `UnexpectedEof`, which rustls reports for a TLS stream
whose peer sent no `close_notify`, fails the scenario with a message naming `close_notify` and
what the server must do: shut its transport down before dropping it. The check reaches
`close_notify` only on a host whose `connect` speaks TLS, since `Host` names no TLS of its own and
over plain TCP a dropped stream ends as a closed one does. Over plain TCP the scenario fails
beyond `no_data_after_the_server_s_close` only on a read that fails at the end, a reset. One host in
this repository runs the suite over TLS, `ulo-ws-hyper`'s `tests/conformance_tls.rs`, where this
scenario reads the server's `close_notify`; `tests/tls_close.rs` in `ulo-ws-hyper`, `ulo-ws`,
`ulo-http-axum`, `ulo-http-salvo` and `ulo-http-poem` hold it for those servers in tests of their
own. On rocket it is untested over TLS, and actix-web upgrades no gateway. `Switch::serve` does the
shutdown, so a server that passes it the upgraded I/O needs nothing else, provided the I/O's close
reaches its transport. The scenario cannot be named in `not_applicable`: it fails to compile.

[`community-ws`](https://github.com/ulo-rs/ulo/tree/master/crates/ulo-codegen-tests/fixtures/community-ws)
is a complete server written as a crate outside the workspace would write it, with its own accept
loop and HTTP/1.1 handshake handling over tokio, against the public API of `ulo-ws` alone, with its
`tests/conformance.rs` run in CI.

## Will it work for me

- **Rust 1.88** or later.
- **Runtimes:** the suite names none and its normal dependencies hold no tokio or smol. A scenario
  runs on the host's `runtime()`, and every wait is bounded by that runtime's `Timer`, five seconds.
- **Parallelism:** the scenarios run in parallel under libtest. A host short of memory sets
  `ULO_CONFORMANCE_PARALLEL` to a positive integer to bound how many run at once.
- **Startup failures** are written to a file before the test panics: under `$ULO_CONFORMANCE_FAILURES`
  when it is set, otherwise under `conformance-failures` in the target directory the test binary
  was built into.
- **Ports:** the host binds a port the OS chooses in `bind`, so no two scenarios contend for one.
- **Stability:** the scenarios, `Host` and `ws_conformance_suite!` are the contract a server is held
  to. While the version is a pre-release, every `ulo` crate releases at one version and a
  pre-release may change any of them. From `0.1.0` on, a release that adds or tightens a scenario
  or changes the contract is a minor release, `0.1` to `0.2`, since a server that passed the earlier
  suite can fail it.

## Where to go next

- The API docs on [docs.rs](https://docs.rs/ulo-ws-conformance), or `cargo doc --open`.
- The suites of the servers `ulo` ships:
  [the standalone server on tokio](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-ws-hyper/tests/conformance.rs)
  and [on smol](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-ws-hyper/tests/conformance_smol.rs),
  [the hand-off on the HTTP server's port](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-ws/tests/conformance.rs),
  and the frameworks:
  [axum](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-http-axum/tests/ws_conformance.rs),
  [actix-web](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-http-actix/tests/ws_conformance.rs),
  [poem](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-http-poem/tests/ws_conformance.rs),
  [rocket](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-http-rocket/tests/ws_conformance.rs)
  and [salvo](https://github.com/ulo-rs/ulo/blob/master/crates/ulo-http-salvo/tests/ws_conformance.rs).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
