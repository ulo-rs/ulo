# ulo-handler-codegen

The code generation the transports' handler attributes share with `#[handlers]`: functions over
`syn` for parameter analysis, the body check and the reply. It is a plain library, not a proc-macro
crate, and an application does not list it.

The crate to add is the transport's, such as [`ulo-http`](https://crates.io/crates/ulo-http) or [`ulo-rpc`](https://crates.io/crates/ulo-rpc). A crate that writes
a transport's handler attribute depends on this one.

Rust 1.88 or later. API docs: [docs.rs](https://docs.rs/ulo-handler-codegen).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
