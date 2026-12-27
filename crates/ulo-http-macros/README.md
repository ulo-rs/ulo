# ulo-http-macros

The HTTP route attributes of Ulo: `get`, `post`, `put`, `patch`, `delete`, `head` and `options`.
[`ulo-http`](https://crates.io/crates/ulo-http) re-exports them, as in `#[ulo_http::get("/users/{id}")]`, and that is the crate to
add. An application does not list this one.

Rust 1.88 or later. API docs: [docs.rs](https://docs.rs/ulo-http-macros).

## License

MIT. See [LICENSE](https://github.com/ulo-rs/ulo/blob/master/LICENSE).
