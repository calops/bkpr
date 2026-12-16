use std::{env, os::unix::fs::symlink, process::Command};

#[test]
fn harness_named_argv0_does_not_dispatch_a_managed_launch() {
    let root = tempfile::tempdir().unwrap();
    let link = root.path().join("claude");
    symlink(env!("CARGO_BIN_EXE_bkpr"), &link).unwrap();

    let output = Command::new(&link)
        .arg("--help")
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", root.path())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    assert!(text.contains("Persistent named pane workspaces"), "{text}");
    assert!(!text.contains("is not installed on PATH"), "{text}");
}
