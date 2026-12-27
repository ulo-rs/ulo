# ulo-graphql

The types shared by Ulo's GraphQL crates: the `Engine` trait, `GqlRequest` and `GqlResponse`. An
application seldom starts here. It adds one engine and the HTTP binding, and names this crate
where it takes the engine as `Dep<dyn Engine>`.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-graphql = "=0.1.0-alpha.5"
ulo-graphql-http = "=0.1.0-alpha.5"
ulo-graphql-async-graphql = "=0.1.0-alpha.5"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

The engine and the binding above are one choice of each.

## Which crates

| To | Add |
| --- | --- |
| run queries with async-graphql | [`ulo-graphql-async-graphql`](https://crates.io/crates/ulo-graphql-async-graphql) |
| run queries with juniper | [`ulo-graphql-juniper`](https://crates.io/crates/ulo-graphql-juniper) |
| serve GraphQL over HTTP, with subscriptions | [`ulo-graphql-http`](https://crates.io/crates/ulo-graphql-http) |
| use an engine of your own | implement `ulo_graphql::Engine` |

## Will it work for me

- **Rust 1.88** or later, with no Cargo features. `ulo-graphql-async-graphql` needs Rust 1.89.
- It names no runtime and no transport, so any handler can run a query through the engine.

## Where to go next

- [API docs](https://docs.rs/ulo-graphql): the `Engine` trait, with an example.
- [Example 31](https://github.com/ulo-rs/ulo/tree/master/examples/31-graphql): a whole endpoint over HTTP.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
