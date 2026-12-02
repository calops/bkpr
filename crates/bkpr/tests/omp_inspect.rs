use std::{fs, process::Command};

use anyhow::Result;
use serde_json::Value;

#[test]
fn inspection_reports_an_installed_but_disabled_extension() -> Result<()> {
    let home = tempfile::tempdir()?;
    let profile = home.path().join(".omp/profiles/work/agent");
    fs::create_dir_all(&profile)?;
    let config = profile.join("config.yml");
    let preference = "disabledExtensions: [extension-module:bkpr]\n";
    fs::write(&config, preference)?;
    let install = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_bkpr"))
            .env_clear()
            .env("HOME", home.path())
            .env("OMP_PROFILE", "work")
            .current_dir(home.path())
            .args(["install", "omp", "--json"])
            .args(args)
            .output()
    };
    let update = install(&[])?;
    assert!(
        update.status.success(),
        "{}",
        String::from_utf8_lossy(&update.stderr)
    );
    assert!(profile.join("extensions/bkpr.ts").is_file());

    let inspect = install(&["--inspect"])?;
    assert_eq!(inspect.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&inspect.stdout)?;
    assert_eq!(report["status"], "blocked");
    assert!(report["blockers"].as_array().unwrap().iter().any(|entry| {
        entry
            .as_str()
            .is_some_and(|text| text.contains("extension-module:bkpr"))
    }));
    assert_eq!(fs::read_to_string(config)?, preference);
    Ok(())
}
