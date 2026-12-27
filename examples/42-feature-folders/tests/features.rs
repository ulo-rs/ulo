use ex_42_feature_folders::builder;
use ex_support::{get, start};

#[tokio::test]
async fn orders_names_its_users_through_the_service_users_exports() {
    let server = start(builder()).await;
    assert_eq!(get(server.addr, "/users").await.body, r#"["Ada","Grace"]"#);
    assert_eq!(
        get(server.addr, "/orders").await.body,
        r#"["compiler for Grace","keyboard for Ada"]"#
    );
    server.stop().await.expect("closes clean");
}
