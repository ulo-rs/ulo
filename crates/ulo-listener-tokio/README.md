# ulo-listener-tokio

The tokio listener for Ulo's hyper servers: tokio's sockets, with `tokio-rustls` for TLS. The
HTTP, WebSocket and gRPC servers use it by default, so the crate to add is the server's:
[`ulo-http-hyper`](https://crates.io/crates/ulo-http-hyper), [`ulo-ws-hyper`](https://crates.io/crates/ulo-ws-hyper) or [`ulo-grpc`](https://crates.io/crates/ulo-grpc). An application names this one only to
spell a server's type out, as `ServerOn::<TokioListener>`.

Rust 1.88 or later. API docs: [docs.rs](https://docs.rs/ulo-listener-tokio).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
