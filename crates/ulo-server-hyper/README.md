# ulo-server-hyper

The accept loop that Ulo's socket-owning servers over hyper share. An application does not list
it: the crate to add is the server's, [`ulo-http-hyper`](https://crates.io/crates/ulo-http-hyper), [`ulo-ws-hyper`](https://crates.io/crates/ulo-ws-hyper) or
[`ulo-grpc`](https://crates.io/crates/ulo-grpc). A transport crate that builds a hyper server of its own depends on this one.

Rust 1.88 or later. API docs: [docs.rs](https://docs.rs/ulo-server-hyper).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
