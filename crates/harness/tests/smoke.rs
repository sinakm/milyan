//! Smoke tests for the workspace scaffold.

use std::process::Command;

#[test]
fn version_matches_manifest() {
    assert_eq!(milyan::VERSION, env!("CARGO_PKG_VERSION"));
}

#[test]
fn not_implemented_names_the_feature() {
    let err = milyan::Error::NotImplemented("running a task");
    assert_eq!(err.to_string(), "not implemented: running a task");
}

#[test]
fn cli_prints_version() {
    let out = Command::new(env!("CARGO_BIN_EXE_milyan"))
        .arg("--version")
        .output()
        .expect("binary runs");
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("milyan {}", milyan::VERSION)
    );
}

#[test]
fn cli_without_arguments_exits_2() {
    let out = Command::new(env!("CARGO_BIN_EXE_milyan"))
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn sibling_crates_link() {
    assert_eq!(milyan_toolbox_protocol::PROTOCOL_VERSION, 3);
    assert_eq!(milyan_codeindex::CRATE_NAME, "milyan-codeindex");
}
