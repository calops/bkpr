use std::{env, os::unix::fs::symlink, process::Command};

#[test]
fn harness_named_argv0_does_not_dispatch_a_managed_launch() {
    let root = tempfile::tempdir().unwrap();
    let link = root.path().join("claude");
    symlink(env!("CARGO_BIN_EXE_bkpr"), &link).unwrap();
    let run = |program: &std::path::Path| {
        Command::new(program)
            .arg("--help")
            .env_clear()
            .env("HOME", root.path())
            .env("PATH", root.path())
            .output()
            .unwrap()
    };
    let normal = run(std::path::Path::new(env!("CARGO_BIN_EXE_bkpr")));
    let linked = run(&link);
    assert!(normal.status.success());
    assert_eq!(linked.status.code(), normal.status.code());
    assert_eq!(linked.stdout, normal.stdout);
    assert_eq!(linked.stderr, normal.stderr);
}
