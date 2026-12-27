//! A run with no terminal asks nothing: it finishes without reading stdin, which is held open and
//! never written to, so a question would leave it waiting.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A directory, removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(label: &str) -> Dir {
        let path = std::env::temp_dir().join(format!("ulo-cli-terminal-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a directory");
        Dir(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `ulo` run in `dir` with every stream a pipe.
fn ulo(dir: &Path, arguments: &[&str]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ulo"))
        .args(arguments)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ulo runs");
    let stdin = child.stdin.take();
    // The output is a few kilobytes, which the pipes hold while the child is waited for.
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().expect("a status").is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("`ulo {}` was still running, as if waiting for an answer", arguments.join(" "));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(stdin);
    child.wait_with_output().expect("the output")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_run_with_no_terminal_asks_nothing() {
    let dir = Dir::new("asks-nothing");

    let new = ulo(&dir.0, &["new", "shop"]);
    assert!(new.status.success(), "{}", text(&new.stderr));
    let said = text(&new.stdout);
    assert!(said.contains("Created project 'shop'.") && said.contains("shop uses "), "{said}");
    assert!(!said.contains("Next time:") && !said.contains('?'), "{said}");
    let shop = dir.0.join("shop");
    assert!(shop.join("src/greetings/http.rs").is_file());

    let add = ulo(&shop, &["add", "nats"]);
    assert!(add.status.success(), "{}", text(&add.stderr));
    let said = text(&add.stdout);
    assert!(said.contains("ulo-rpc-nats") && !said.contains("Apply?") && !said.contains("Next time:"), "{said}");
    assert!(shop.join("src/greetings/rpc.rs").is_file());

    // With no word, there is nothing to ask and the argument is missing.
    for arguments in [&["add"][..], &["add", "--yes"], &["add", "--dry-run"]] {
        let add = ulo(&shop, arguments);
        let said = text(&add.stderr);
        assert_eq!(add.status.code(), Some(2), "{arguments:?}: {said}");
        assert!(said.contains("required arguments were not provided") && said.contains("<WHAT>..."), "{arguments:?}: {said}");
    }
    assert!(ulo(&shop, &["add", "--list"]).status.success());
}
