# ulo-graphql-http

GraphQL over HTTP for applications built with [`ulo`](https://crates.io/crates/ulo): one endpoint with the standard status codes, a
playground, and subscriptions over WebSocket. HTTP guards and interceptors apply to it as to any
route.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-graphql = "=0.1.0-alpha.6"
ulo-graphql-http = "=0.1.0-alpha.6"
ulo-graphql-async-graphql = "=0.1.0-alpha.6"
ulo-http-hyper = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
async-graphql = "7"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

The engine here is async-graphql. `ulo-graphql-juniper` is the other one.

## First run

`src/main.rs`:

```rust,no_run
use async_graphql::{EmptyMutation, EmptySubscription, Object, Schema};
use ulo::{injectable, module};
use ulo_graphql::Engine;
use ulo_graphql_async_graphql::AsyncGraphql;
use ulo_graphql_http::{GraphqlConfig, GraphqlModule};

/// What a resolver can read about the current request, built once per request.
#[injectable(execution)]
struct RequestContext {}

struct Query;

#[Object]
impl Query {
    async fn greeting(&self, name: String) -> String {
        format!("Hello, {name}!")
    }
}

type Api = Schema<Query, EmptyMutation, EmptySubscription>;

#[module(
    providers = [
        RequestContext,
        with = || -> Api { Schema::new(Query, EmptyMutation, EmptySubscription) },
        AsyncGraphql<Api, RequestContext> as dyn Engine,
    ],
    exports = [dyn Engine]
)]
struct ApiModule;

#[module(imports = [GraphqlModule::for_root(GraphqlConfig::at("/graphql").engine_from(ApiModule))])]
struct AppModule;

fn main() -> Result<(), ulo::BoxError> {
    ulo_runtime_tokio::run(AppModule, ulo_http_hyper::Server::new("127.0.0.1:3000"))?;
    Ok(())
}
```

`cargo run`, then:

```bash
curl http://127.0.0.1:3000/graphql \
  -H 'content-type: application/json' \
  -d '{"query":"{ greeting(name: \"Ada\") }"}'
```

The answer is `{"data":{"greeting":"Hello, Ada!"}}`.

## Will it work for me

- **Rust 1.88** or later; the async-graphql engine needs 1.89.
- `subscriptions`, on by default: GraphQL over WebSocket, set up with
  `GraphqlConfig::subscriptions` and an import of `ulo-ws`'s `WsModule`. `default-features = false` serves HTTP alone, with no WebSocket
  crate.
- A GET cannot run a mutation.

## Where to go next

- [API docs](https://docs.rs/ulo-graphql-http): status codes, the playground and subscriptions.
- [Example 31](https://github.com/ulo-rs/ulo/tree/master/examples/31-graphql): queries and mutations.
- [Example 32](https://github.com/ulo-rs/ulo/tree/master/examples/32-graphql-subscriptions): subscriptions.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
