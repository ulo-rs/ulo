# ulo-transport-macros

`#[derive(Classify)]` and `#[derive(Validate)]`. [`ulo-http`](https://crates.io/crates/ulo-http), [`ulo-rpc`](https://crates.io/crates/ulo-rpc), [`ulo-ws`](https://crates.io/crates/ulo-ws)
and [`ulo-grpc`](https://crates.io/crates/ulo-grpc) each re-export both derives beside the trait of the same name, so the crate to
add is the transport's. An application does not list this one.

Rust 1.88 or later. API docs: [docs.rs](https://docs.rs/ulo-transport-macros).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
