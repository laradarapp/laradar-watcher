//! Keeps crates that would break the static binary or the crate boundaries out of the dependency
//! graph.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;

/// Names of every crate reachable from the packages selected by `selection`, on any platform.
fn reachable_crates(selection: &[&str]) -> Vec<String> {
    let output = Command::new(env!("CARGO"))
        .args(["tree", "--locked", "--target", "all", "--prefix", "none"])
        .args(selection)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo tree runs");
    assert!(
        output.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8(output.stdout)
        .expect("cargo tree prints UTF-8")
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

#[test]
fn no_openssl_or_async_runtime_is_reachable() {
    let crates = reachable_crates(&["--workspace"]);
    assert!(crates.iter().any(|name| name == "rustls"));

    let forbidden: Vec<_> = crates
        .iter()
        .filter(|name| {
            name.starts_with("openssl")
                || ["native-tls", "tokio", "async-std"].contains(&name.as_str())
        })
        .collect();
    assert!(forbidden.is_empty(), "forbidden crates: {forbidden:?}");
}

#[test]
fn anyhow_is_not_reachable_from_the_core() {
    let crates = reachable_crates(&["--package", "watcher-core"]);
    assert!(crates.iter().any(|name| name == "watcher-core"));
    assert!(!crates.iter().any(|name| name == "anyhow"));
}
