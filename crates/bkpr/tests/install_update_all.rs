use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::Result;
use serde_json::{Value, json};

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("home"))?;
        Ok(Self { _temp: temp, root })
    }

    fn command(&self, args: &[&str], environment: &[(&str, &str)]) -> Result<Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_bkpr"))
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", self.root.join("home"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .envs(environment.iter().copied())
            .arg("install")
            .args(args)
            .output()?)
    }

    fn report(&self, args: &[&str], env: &[(&str, &str)], expected: i32) -> Result<Value> {
        let mut args = args.to_vec();
        args.push("--json");
        let output = self.command(&args, env)?;
        assert_eq!(
            output.status.code(),
            Some(expected),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

fn save(path: &Path, contents: &[u8]) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, contents)?;
    Ok(())
}

fn manifest(report: &Value) -> &Path {
    Path::new(report["installation"].as_str().unwrap())
}

#[test]
fn no_records_means_no_native_changes_or_adoption() -> Result<()> {
    let fixture = Fixture::new()?;
    let agy = fixture.root.join("home/.gemini/config/mcp_config.json");
    let legacy = serde_json::to_vec(&json!({"mcpServers": {"bkpr": {
        "command": Path::new(env!("CARGO_BIN_EXE_bkpr")).canonicalize()?,
        "args": ["capture", "mcp", "--harness", "agy"]
    }}}))?;
    save(&agy, &legacy)?;
    let codex = fixture.root.join("home/.codex/config.toml");
    let foreign = b"[mcp_servers.bkpr]\ncommand = 'not-bkpr'\n";
    save(&codex, foreign)?;

    for args in [
        [].as_slice(),
        &["--inspect"],
        &["--dry-run"],
        &["--uninstall"],
    ] {
        assert_eq!(fixture.command(args, &[])?.status.code(), Some(2));
    }
    let result = fixture.report(&["--update"], &[], 0)?;
    assert_eq!(result, json!({"reports": [], "errors": []}));
    assert!(!fixture.root.join("data").exists());
    assert_eq!(fs::read(&agy)?, legacy);
    assert_eq!(fs::read(codex)?, foreign);

    let explicit = fixture.report(&["agy", "--update"], &[], 0)?;
    assert_eq!(explicit["status"], "configured");
    assert!(manifest(&explicit).is_file());
    assert_ne!(fs::read(agy)?, legacy);
    Ok(())
}

#[test]
fn bulk_update_uses_recorded_profiles_including_pending_only_records() -> Result<()> {
    let fixture = Fixture::new()?;
    let first = fixture.report(&["omp"], &[("OMP_PROFILE", "work")], 0)?;
    let second = fixture.report(&["omp"], &[("PI_CODING_AGENT_DIR", "redirected agent")], 0)?;
    let pi = fixture.report(&["pi"], &[], 0)?;
    assert_ne!(manifest(&first), manifest(&second));
    let alternate_home = fixture.root.join("alternate home");
    let agy = fixture.report(&["agy"], &[("HOME", alternate_home.to_str().unwrap())], 0)?;

    let pending = manifest(&second).with_file_name("pending.json");
    let owner: Value = serde_json::from_slice(&fs::read(manifest(&second))?)?;
    fs::write(&pending, serde_json::to_vec(&json!({"owners": [owner]}))?)?;
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o600))?;
    fs::remove_file(manifest(&second))?;

    let profiles = [
        (&first, "home/.omp/profiles/work/agent/extensions/bkpr.ts"),
        (&second, "redirected agent/extensions/bkpr.ts"),
        (&pi, "home/.pi/agent/extensions/bkpr.ts"),
        (&agy, "alternate home/.gemini/config/mcp_config.json"),
    ];
    for (_, native) in profiles {
        fs::remove_file(fixture.root.join(native))?;
    }
    let foreign = fixture
        .root
        .join("home/.omp/profiles/current/agent/extensions/bkpr.ts");
    save(&foreign, b"foreign loader")?;
    let updated = fixture.report(
        &["--update"],
        &[
            ("OMP_PROFILE", "current"),
            ("PI_CODING_AGENT_DIR", "missing"),
        ],
        0,
    )?;
    let reports = updated["reports"].as_array().unwrap();
    assert_eq!(reports.len(), profiles.len());
    for (before, native) in profiles {
        let after = reports
            .iter()
            .find(|report| manifest(report) == manifest(before))
            .unwrap();
        let native = fixture.root.join(native);
        assert_eq!(after["status"], "configured");
        assert_eq!(after["changes"], json!([native]));
        assert!(native.is_file());
        assert!(manifest(after).is_file());
    }
    assert!(!pending.exists());
    assert!(!fixture.root.join("home/.gemini").exists());
    assert_eq!(fs::read(foreign)?, b"foreign loader");
    assert!(!fixture.root.join("missing").exists());
    Ok(())
}

#[test]
fn bulk_update_reports_unsafe_and_conflicting_profiles_and_keeps_progress() -> Result<()> {
    let fixture = Fixture::new()?;
    let [a, b, c] = ["pi-a", "pi-b", "pi-c"].map(|directory| {
        fixture
            .report(&["pi"], &[("PI_CODING_AGENT_DIR", directory)], 0)
            .map(|report| {
                (
                    report,
                    fixture.root.join(directory).join("extensions/bkpr.ts"),
                )
            })
    });
    let mut profiles = [a?, b?, c?];
    profiles.sort_unstable_by(|a, b| manifest(&a.0).cmp(manifest(&b.0)));
    let [(conflict, modified), (unsafe_record, _), (repair, missing)] = &profiles;
    let owned_conflict = fs::read(manifest(conflict))?;
    fs::write(modified, b"user-modified loader")?;
    fs::set_permissions(manifest(unsafe_record), fs::Permissions::from_mode(0o644))?;
    fs::remove_file(missing)?;

    let updated = fixture.report(&["--update"], &[], 1)?;
    let reports = updated["reports"].as_array().unwrap();
    assert_eq!(reports.len(), 3);
    for (old, status, diagnostic) in [
        (
            conflict,
            "error",
            "foreign or modified native discovery file",
        ),
        (unsafe_record, "error", "ownership must be private"),
        (repair, "configured", "configuration changes are durable"),
    ] {
        let report = reports
            .iter()
            .find(|r| manifest(r) == manifest(old))
            .unwrap();
        assert_eq!(report["status"], status);
        assert!(report["notes"].to_string().contains(diagnostic), "{report}");
    }
    assert_eq!(fs::read(modified)?, b"user-modified loader");
    assert_eq!(fs::read(manifest(conflict))?, owned_conflict);
    assert!(missing.is_file());
    Ok(())
}

#[test]
fn bulk_update_refuses_a_record_when_native_file_selection_changes() -> Result<()> {
    let fixture = Fixture::new()?;
    let directory = fixture.root.join("redirected opencode");
    let original = directory.join("opencode.json");
    save(&original, b"{}")?;
    let owned = fixture.report(
        &["opencode"],
        &[("OPENCODE_CONFIG_DIR", "redirected opencode")],
        0,
    )?;
    let recorded = fs::read(manifest(&owned))?;
    let before = fs::read(&original)?;
    let replacement = directory.join("opencode.jsonc");
    let foreign = br#"{"mcp":{"servers":{"bkpr":{"type":"local","command":["foreign"]}}}}"#;
    save(&replacement, foreign)?;

    let updated = fixture.report(&["--update"], &[], 1)?;
    let reports = updated["reports"].as_array().unwrap();
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(manifest(report), manifest(&owned));
    assert_eq!(report["status"], "error");
    assert!(report["notes"].to_string().contains("OpenCode now selects"));
    assert_eq!(fs::read(original)?, before);
    assert_eq!(fs::read(replacement)?, foreign);
    assert_eq!(fs::read(manifest(&owned))?, recorded);
    Ok(())
}
