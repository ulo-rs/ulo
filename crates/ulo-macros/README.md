# ulo-macros

The attribute macros of Ulo: `#[injectable]`, `#[controller]`, `#[construct]`, `#[module]` and
`#[handlers]`, and the `#[guards]`, `#[interceptors]`, `#[error_handlers]` and `#[meta]` markers
`#[handlers]` reads. [`ulo`](https://crates.io/crates/ulo) re-exports them, as in `ulo::injectable`, and that is the crate to
add. An application does not list this one.

A handler's own attribute, such as `#[ulo_http::get]` or `#[ulo_rpc::message]`, comes from its
transport's crate.

Rust 1.88 or later. API docs: [docs.rs](https://docs.rs/ulo-macros).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).

Some code was contributed under the MIT license alone. Keep `LICENSE-MIT` with copies of it,
whichever license you choose.
