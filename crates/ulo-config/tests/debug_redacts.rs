//! A source's `Debug` prints the names it carries and none of the values the caller supplied.

use serde::Serialize;
use ulo_config::{Defaults, Env, Scalar, Values};

const PLANTED: &str = "hunter2-sentinel";

#[test]
fn env_from_map_prints_names_not_values() {
    let env = Env::from_map([("APP_DB__PASSWORD", PLANTED)]).prefix("APP_");
    let shown = format!("{env:?} {env:#?}");
    assert!(shown.contains("APP_DB__PASSWORD"), "{shown}");
    assert!(!shown.contains(PLANTED), "{shown}");
}

#[test]
fn values_print_paths_not_values() {
    let values = Values::new().set("db.password", PLANTED).set("http.port", 8080);
    let shown = format!("{values:?} {values:#?}");
    assert!(!shown.contains(PLANTED), "{shown}");
    assert!(!shown.contains("8080"), "{shown}");
    assert_eq!(format!("{values:?}"), r#"Values { paths: ["db.password", "http.port"] }"#);
}

#[test]
fn scalar_prints_its_kind_only() {
    let shown = format!("{:?}", Scalar::from(PLANTED));
    assert!(!shown.contains(PLANTED), "{shown}");
}

#[test]
fn type_defaults_print_no_default_value() {
    #[derive(Serialize)]
    struct Db {
        password: String,
    }
    impl Default for Db {
        fn default() -> Self {
            Db { password: PLANTED.into() }
        }
    }
    let defaults = Defaults::of::<Db>().at("db");
    let shown = format!("{defaults:?}");
    assert!(!shown.contains(PLANTED), "{shown}");
}
