# ulo-conformance-support

The harness pieces Ulo's conformance suites share: the runtime a scenario runs on, how long it may
wait, and how startup failures are reported. It is for someone writing a suite of their own.

Someone testing a runtime, a link, a host or a store depends on a suite instead:
[`ulo-runtime-conformance`](https://crates.io/crates/ulo-runtime-conformance), [`ulo-rpc-conformance`](https://crates.io/crates/ulo-rpc-conformance), [`ulo-http-conformance`](https://crates.io/crates/ulo-http-conformance),
[`ulo-ws-conformance`](https://crates.io/crates/ulo-ws-conformance) or [`ulo-db-conformance`](https://crates.io/crates/ulo-db-conformance).

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-conformance-support = { version = "=0.1.0-alpha.6", features = ["tokio"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## Will it work for me

- **Rust 1.88** or later.
- `tokio`: `OnTokio`, the harness for a tokio runtime. `smol`: `OnSmol`.

## Where to go next

- [API docs](https://docs.rs/ulo-conformance-support): `Harness`, `Budget`, `Slots` and the relay.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
