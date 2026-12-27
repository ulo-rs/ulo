# ulo-graphql-async-graphql

Runs an async-graphql schema inside an application built with [`ulo`](https://crates.io/crates/ulo), so that resolvers reach the
application's providers. [`ulo-graphql-http`](https://crates.io/crates/ulo-graphql-http) serves it over HTTP and WebSocket.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.5"
ulo-graphql = "=0.1.0-alpha.5"
ulo-graphql-async-graphql = "=0.1.0-alpha.5"
ulo-runtime-tokio = "=0.1.0-alpha.5"
async-graphql = "7"
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs` runs one query without a server:

```rust,no_run
use async_graphql::{EmptyMutation, EmptySubscription, Object, Schema};
use ulo::{App, BoxError, ExecOptions, Signal, injectable, module};
use ulo_graphql::{Engine, GqlRequest};
use ulo_graphql_async_graphql::AsyncGraphql;
use ulo_runtime_tokio::Tokio;

/// What a resolver can read about the current request, built once per request.
#[injectable(execution)]
struct RequestContext {}

struct Query;

#[Object]
impl Query {
    async fn answer(&self) -> i32 {
        42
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

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let app = App::builder(ApiModule).runtime(Tokio::current()).wire()?.connect().await?;

    // A transport binding does this for each request it carries.
    let engine = app.get::<dyn Engine>().await?;
    let response = app
        .execute(ExecOptions::new(), async |exec| engine.execute(GqlRequest::new("{ answer }"), exec.handle()).await)
        .await?;
    println!("{}", serde_json::to_string(&response.data())?);

    app.close(Signal::new("done")).await?;
    Ok(())
}
```

`cargo run` prints `{"answer":42}`.

## Will it work for me

- **Rust 1.89 or later**. No Cargo features.
- async-graphql 7.
- A variable of the wrong type is answered as an executed result carrying the error, where juniper
  answers it as a request error.

## Where to go next

- [API docs](https://docs.rs/ulo-graphql-async-graphql): how a resolver reads providers, and how variables are answered.
- [`ulo-graphql-http`](https://crates.io/crates/ulo-graphql-http): an endpoint over this engine.
- [Example 31](https://github.com/ulo-rs/ulo/tree/master/examples/31-graphql): a whole endpoint.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
