# ulo-graphql-ws

GraphQL subscriptions over the `graphql-transport-ws` protocol, as a WebSocket gateway for every
engine. [`ulo-graphql-http`](https://crates.io/crates/ulo-graphql-http) mounts it, and that is the crate to add. An application that names
this one does so for its connection-init hook, or to mount the gateway itself.

Rust 1.88 or later. API docs: [docs.rs](https://docs.rs/ulo-graphql-ws).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
