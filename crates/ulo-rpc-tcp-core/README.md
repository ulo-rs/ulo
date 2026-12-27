# ulo-rpc-tcp-core

The runtime-free half of Ulo's TCP RPC links. An application does not list it: the crate to add
is [`ulo-rpc-tcp`](https://crates.io/crates/ulo-rpc-tcp) on tokio or [`ulo-rpc-tcp-smol`](https://crates.io/crates/ulo-rpc-tcp-smol) on smol, and each brings this one. An
author of a TCP link over another runtime's sockets builds on it, and its names and shapes change
with what the two links need.

Rust 1.88 or later. API docs: [docs.rs](https://docs.rs/ulo-rpc-tcp-core).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
