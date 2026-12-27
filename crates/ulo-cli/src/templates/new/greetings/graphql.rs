use async_graphql::{Context, Object};
use ulo_graphql_async_graphql::dep;

use super::GreetingsService;

#[derive(Default)]
pub struct GreetingsQuery;

#[Object]
impl GreetingsQuery {
    async fn greeting(&self, ctx: &Context<'_>, name: String) -> async_graphql::Result<String> {
        Ok(dep::<GreetingsService>(ctx).await?.greet(&name))
    }
}

#[cfg(test)]
mod tests {
    use async_graphql::{EmptyMutation, EmptySubscription, Schema};

    use super::GreetingsQuery;

    #[test]
    fn declares_the_greeting_query() {
        let schema = Schema::new(GreetingsQuery, EmptyMutation, EmptySubscription);

        assert!(schema.sdl().contains("greeting(name: String!): String!"));
    }
}
