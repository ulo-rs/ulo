//! A scenario declared not applicable is reported ignored with its reason: libtest prints an
//! `ignore` reason only when the attribute carries a string literal, so the stamper must not
//! build it with a macro. A declaration names both modes, or one mode alone with its prefix. The
//! tests run this binary again and read what libtest writes.

use std::process::Command;

use ulo_http_conformance::{HyperHost, OnTokio};

const REASON: &str = "the reference has no host around the app to read `Routing`";

const FALLBACK_REASON: &str = "declared for the fallback mode alone";

ulo_http_conformance::http_conformance_suite!(HyperHost<OnTokio>; not_applicable {
    routing_extension: "the reference has no host around the app to read `Routing`",
    fallback::routing_hit: "declared for the fallback mode alone",
});

/// libtest's output for this binary run again with `args`.
fn rerun(args: &[&str]) -> String {
    let output = Command::new(std::env::current_exe().expect("the test binary's path")).args(args).output().expect("the test binary runs again");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn a_declared_scenario_is_reported_ignored_with_its_reason() {
    let stdout = rerun(&["--exact", "nested::routing_extension", "--test-threads=1"]);
    let line = format!("test nested::routing_extension ... ignored, {REASON}");
    assert!(stdout.lines().any(|found| found == line), "libtest's report lacks `{line}`:\n{stdout}");
}

#[test]
fn a_declaration_for_one_mode_ignores_that_mode_alone() {
    let stdout = rerun(&["--list", "--ignored"]);
    let ignored: Vec<&str> = stdout.lines().filter_map(|line| line.strip_suffix(": test")).collect();
    for both in ["nested::routing_extension", "fallback::routing_extension"] {
        assert!(ignored.contains(&both), "a bare declaration ignores `{both}`: {ignored:?}");
    }
    assert!(ignored.contains(&"fallback::routing_hit"), "`fallback::routing_hit` is declared: {ignored:?}");
    assert!(!ignored.contains(&"nested::routing_hit"), "`fallback::routing_hit` ignored the nested mode too: {ignored:?}");
    let stdout = rerun(&["--exact", "fallback::routing_hit", "--test-threads=1"]);
    let line = format!("test fallback::routing_hit ... ignored, {FALLBACK_REASON}");
    assert!(stdout.lines().any(|found| found == line), "libtest's report lacks `{line}`:\n{stdout}");
}
