# ulo-graphql-juniper

Runs a juniper schema inside an application built with [`ulo`](https://crates.io/crates/ulo), so that resolvers reach the
application's providers. [`ulo-graphql-http`](https://crates.io/crates/ulo-graphql-http) serves it over HTTP and WebSocket.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-graphql = "=0.1.0-alpha.6"
ulo-graphql-juniper = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
juniper = "0.16.2"
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

`src/main.rs` runs one query without a server:

```rust,no_run
use juniper::{EmptyMutation, EmptySubscription, RootNode, graphql_object};
use ulo::{App, BoxError, ExecOptions, ExecutionRef, Signal, injectable, module};
use ulo_graphql::{Engine, GqlRequest};
use ulo_graphql_juniper::Juniper;
use ulo_runtime_tokio::Tokio;

/// juniper's context, built once per request.
#[injectable(execution)]
struct Context {
    execution: ExecutionRef,
}

impl juniper::Context for Context {}

impl AsRef<ExecutionRef> for Context {
    fn as_ref(&self) -> &ExecutionRef {
        &self.execution
    }
}

struct Query;

#[graphql_object(context = Context)]
impl Query {
    fn answer() -> i32 {
        42
    }
}

type Api = RootNode<'static, Query, EmptyMutation<Context>, EmptySubscription<Context>>;

#[module(
    providers = [
        Context,
        with = || -> Api { Api::new(Query, EmptyMutation::new(), EmptySubscription::new()) },
        Juniper<Query, EmptyMutation<Context>, EmptySubscription<Context>> as dyn Engine,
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

- **Rust 1.88 or later**. No Cargo features.
- juniper 0.16.2 exactly: an application that requires a later 0.16 release does not resolve.
- juniper reads no request extensions, and they are dropped.

## Where to go next

- [API docs](https://docs.rs/ulo-graphql-juniper): how a resolver reads providers, and how variables are answered.
- [`ulo-graphql-http`](https://crates.io/crates/ulo-graphql-http): an endpoint over this engine.
- [Example 31](https://github.com/ulo-rs/ulo/tree/master/examples/31-graphql): a whole endpoint.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
