# ulo-transport

The part of every Ulo transport that no wire format changes: extractors, replies, the error
model, validation and load shedding. An application seldom lists it, since [`ulo-http`](https://crates.io/crates/ulo-http),
[`ulo-rpc`](https://crates.io/crates/ulo-rpc), [`ulo-ws`](https://crates.io/crates/ulo-ws) and [`ulo-grpc`](https://crates.io/crates/ulo-grpc) re-export what a handler writes from it.

A crate that writes a transport, an extractor, a link or a host depends on it directly. It has one
Cargo feature, `validator`, off by default, which reads rules written for the `validator` crate.

Rust 1.88 or later. API docs: [docs.rs](https://docs.rs/ulo-transport).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
