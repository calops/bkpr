use super::*;

fn fixture() -> Result<(tempfile::TempDir, Paths)> {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let paths = Paths {
        home: root.path().join("home"),
        data: root.path().join("data"),
        program: PathBuf::from("/fixture/bkpr-a"),
        cwd: root.path().to_owned(),
        environment: BTreeMap::new(),
    };
    directory(&paths.home, true)?;
    Ok((root, paths))
}
fn apply(
    paths: &Paths,
    definition: &Definition,
    owners: &[Manifest],
    mode: Mode,
) -> Result<Manifest> {
    let plan = plan(definition, paths, owners, mode)?;
    let path = location(paths, definition)?;
    directory(path.parent().unwrap(), true)?;
    if mode != Mode::Uninstall {
        publish_bundle(definition)?;
    }
    commit(&plan, &path, mode == Mode::Uninstall)?;
    Ok(plan.target)
}

#[test]
fn codex_installs_transport_only_and_preserves_user_policy() -> Result<()> {
    let (_root, mut paths) = fixture()?;
    let config = paths.home.join(".codex/config.toml");
    directory(config.parent().unwrap(), false)?;
    let original = "# native user settings\nmodel = 'fixture-model'\n[mcp_servers.other]\ncommand = 'other' # keep this comment\n";
    fs::write(&config, original)?;
    let first = codex::definition(&paths)?;
    let installed = apply(&paths, &first, &[], Mode::Install)?;
    let parse =
        |file: &Path| -> Result<toml::Value> { Ok(toml::from_str(&fs::read_to_string(file)?)?) };
    let value = parse(&config)?;
    assert!(value["mcp_servers"]["bkpr"].get("tools").is_none());
    let mut document = config::Document::parse(Format::Toml, Some(&fs::read(&config)?), &config)?;
    let tool_path = |tool: &str| ["mcp_servers", "bkpr", "tools", tool].map(String::from);
    let mut post_mode = tool_path("channel_post").to_vec();
    post_mode.push("approval_mode".into());
    document.set(&post_mode, Some(&Value::String("prompt".into())))?;
    fs::write(&config, document.bytes())?;
    verify_record(&installed)?;
    paths.program = PathBuf::from("/fixture/bkpr-b");
    let updated = codex::definition(&paths)?;
    let installed = apply(&paths, &updated, &[installed], Mode::Update)?;
    let updated = codex::definition(&paths)?;
    let installed = apply(&paths, &updated, &[installed], Mode::Update)?;
    let value = parse(&config)?;
    let tools = &value["mcp_servers"]["bkpr"]["tools"];
    assert_eq!(
        tools["channel_post"]["approval_mode"].as_str(),
        Some("prompt")
    );
    assert!(tools.get("channel_ack").is_none());
    assert_eq!(
        value["mcp_servers"]["bkpr"]["command"].as_str(),
        Some("/fixture/bkpr-b")
    );
    let mut document = config::Document::parse(Format::Toml, Some(&fs::read(&config)?), &config)?;
    document.set(
        &["mcp_servers".into(), "bkpr".into(), "enabled".into()],
        Some(&Value::Bool(false)),
    )?;
    fs::write(&config, document.bytes())?;
    let disabled = codex::definition(&paths)?;
    assert!(!disabled.blockers.is_empty());
    let before = fs::read(&config)?;
    let error = plan(
        &disabled,
        &paths,
        std::slice::from_ref(&installed),
        Mode::Uninstall,
    )
    .err()
    .context("uninstall must retain the user's Codex preferences")?;
    assert!(
        error
            .to_string()
            .contains("mcp_servers.bkpr.tools.channel_post.approval_mode")
    );
    assert!(error.to_string().contains("mcp_servers.bkpr.enabled"));
    assert_eq!(fs::read(&config)?, before);
    document.set(&tool_path("channel_post"), None)?;
    document.set(
        &["mcp_servers".into(), "bkpr".into(), "enabled".into()],
        None,
    )?;
    fs::write(&config, document.bytes())?;
    apply(
        &paths,
        &codex::definition(&paths)?,
        &[installed],
        Mode::Uninstall,
    )?;
    let text = fs::read_to_string(&config)?;
    let value: toml::Value = toml::from_str(&text)?;
    assert!(value["mcp_servers"].get("bkpr").is_none());
    assert_eq!(
        value["mcp_servers"]["other"]["command"].as_str(),
        Some("other")
    );
    assert!(text.contains("# keep this comment"));
    assert_eq!(value["model"].as_str(), Some("fixture-model"));
    Ok(())
}

#[test]
fn claude_install_does_not_persist_tool_approvals() -> Result<()> {
    let (_root, paths) = fixture()?;
    let definition = claude::definition(&paths)?;
    let settings = paths.home.join(".claude/settings.json");
    directory(settings.parent().unwrap(), false)?;
    let permissions = serde_json::json!({
        "allow": ["Read", "mcp__bkpr__channel_post"],
        "ask": ["mcp__bkpr__channel_read"],
        "deny": ["mcp__bkpr__send_message"]
    });
    fs::write(
        &settings,
        serde_json::to_vec(&serde_json::json!({
            "permissions": permissions
        }))?,
    )?;
    let installed = apply(&paths, &definition, &[], Mode::Install)?;
    verify_record(&installed)?;
    let native: Value = serde_json::from_slice(&fs::read(settings)?)?;
    assert_eq!(native["permissions"], permissions);
    assert!(installed.entries.iter().all(|entry| !entry.legacy_default));
    Ok(())
}

fn legacy_claude_manifest(
    definition: &Definition,
    paths: &Paths,
    file: &Path,
    rules: &[(&str, bool)],
) -> Result<Manifest> {
    let mut record = serde_json::to_value(stored(definition, &paths.program))?;
    let entries = record["entries"].as_array_mut().unwrap();
    for (rule, preserved) in rules {
        let mut entry = serde_json::json!({
            "id": format!("approval-{rule}"),
            "file": file,
            "format": "json",
            "keys": ["permissions", "allow"],
            "value": rule,
            "array": true,
            "marker": rule,
            "default": true,
        });
        if *preserved {
            entry["preserved"] = Value::Bool(true);
        }
        entries.push(entry);
    }
    Ok(serde_json::from_value(record)?)
}

#[test]
fn claude_legacy_migration_removes_only_unique_owned_rules() -> Result<()> {
    for mode in [Mode::Update, Mode::Uninstall] {
        let (_root, paths) = fixture()?;
        let definition = claude::definition(&paths)?;
        let manifest_path = location(&paths, &definition)?;
        let settings = paths.home.join(".claude/settings.json");
        apply(&paths, &definition, &[], Mode::Install)?;
        let owned = "mcp__bkpr__channel_post";
        let claimed = "mcp__bkpr__channel_read";
        let duplicate = "mcp__bkpr__send_message";
        let edited = "mcp__bkpr__channel_create";
        let user = "mcp__bkpr__channel_members";
        let legacy = legacy_claude_manifest(
            &definition,
            &paths,
            &settings,
            &[
                (owned, false),
                (claimed, true),
                (duplicate, false),
                (edited, false),
                ("mcp__bkpr__channel_history", false),
            ],
        )?;
        write(&manifest_path, Some(&serde_json::to_vec(&legacy)?), 0o600)?;
        let legacy =
            record(&manifest_path, HarnessKind::Claude)?.context("missing old manifest")?;
        assert!(!same_required_installation(
            &legacy,
            stored(&definition, &paths.program)
        ));
        assert!(
            runtime_at(&paths, HarnessKind::Claude, &[])
                .err()
                .context("legacy manifest should require explicit update")?
                .to_string()
                .contains("--update")
        );
        let mut native: Value = serde_json::from_slice(&fs::read(&settings)?)?;
        native["permissions"] = serde_json::json!({
            "allow": [owned, claimed, duplicate, duplicate, format!("{edited}(edited)"), user],
            "ask": ["mcp__bkpr__*"],
            "deny": ["Read(./secret)"],
        });
        fs::write(&settings, serde_json::to_vec(&native)?)?;
        assert_eq!(
            plan(&definition, &paths, std::slice::from_ref(&legacy), mode)?
                .retired_claude_approvals,
            1
        );
        let successor = apply(&paths, &definition, &[legacy], mode)?;
        native["permissions"]["allow"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        let actual: Value = serde_json::from_slice(&fs::read(settings)?)?;
        assert_eq!(actual["permissions"], native["permissions"]);
        if mode == Mode::Update {
            assert!(successor.entries.iter().all(|entry| !entry.legacy_default));
            verify_record(&successor)?;
        } else {
            assert!(record(&manifest_path, HarnessKind::Claude)?.is_none());
        }
    }
    Ok(())
}

#[test]
fn interrupted_claude_legacy_install_and_migration_never_recreate_or_claim_rules() -> Result<()> {
    for old_write_applied in [false, true] {
        let (_root, paths) = fixture()?;
        let definition = claude::definition(&paths)?;
        let manifest_path = location(&paths, &definition)?;
        let pending_path = manifest_path.with_file_name("pending.json");
        let settings = paths.home.join(".claude/settings.json");
        directory(manifest_path.parent().unwrap(), true)?;
        directory(settings.parent().unwrap(), false)?;
        let owned = "mcp__bkpr__channel_post";
        let user = "mcp__bkpr__channel_read";
        let old = legacy_claude_manifest(
            &definition,
            &paths,
            &settings,
            &[(owned, false), (user, false)],
        )?;
        let prepared = legacy_claude_manifest(
            &definition,
            &paths,
            &settings,
            &[(owned, false), (user, true)],
        )?;
        let allows = if old_write_applied {
            vec![user, owned]
        } else {
            vec![user]
        };
        fs::write(
            &settings,
            serde_json::to_vec(&serde_json::json!({
                "permissions": {"allow": allows}
            }))?,
        )?;
        write(
            &pending_path,
            Some(&serde_json::to_vec(&Journal {
                owners: vec![old, prepared],
            })?),
            0o600,
        )?;
        let interrupted =
            journal(&pending_path, HarnessKind::Claude)?.context("missing old journal")?;
        let repair = plan(&definition, &paths, &interrupted.owners, Mode::Update)?;
        // A second interruption can leave both old and new generations in the journal.
        write(
            &pending_path,
            Some(&serde_json::to_vec(&repair.journal)?),
            0o600,
        )?;
        let interrupted =
            journal(&pending_path, HarnessKind::Claude)?.context("missing migration journal")?;
        let installed = apply(&paths, &definition, &interrupted.owners, Mode::Update)?;
        assert!(!pending_path.exists());
        verify_record(&installed)?;
        let actual: Value = serde_json::from_slice(&fs::read(settings)?)?;
        assert_eq!(actual["permissions"]["allow"], serde_json::json!([user]));
    }
    Ok(())
}

#[test]
fn foreign_registration_and_modified_owned_hooks_are_never_replaced() -> Result<()> {
    let (_root, paths) = fixture()?;
    let definition = claude::definition(&paths)?;
    let global = definition
        .entries
        .iter()
        .find(|entry| entry.id == "mcp")
        .context("missing Claude MCP definition")?
        .file
        .clone();
    directory(global.parent().unwrap(), false)?;
    let foreign = b"{\"mcpServers\":{\"bkpr\":{\"command\":\"user-owned\"}},\"keep\":true}\n";
    fs::write(&global, foreign)?;
    assert!(plan(&definition, &paths, &[], Mode::Install).is_err());
    assert!(check_unowned(&definition).is_err());
    assert_eq!(fs::read(&global)?, foreign);
    fs::remove_file(&global)?;
    let installed = apply(&paths, &definition, &[], Mode::Install)?;
    let entry = definition
        .entries
        .iter()
        .find(|entry| entry.array)
        .context("missing Claude hook")?;
    let original = fs::read(&entry.file)?;
    for command_edit in [false, true] {
        let mut document = config::Document::parse(entry.format, Some(&original), &entry.file)?;
        let mut value = entry.value.clone();
        if command_edit {
            let command = value["hooks"][0]["command"]
                .as_str()
                .context("missing native hook command")?;
            value["hooks"][0]["command"] =
                Value::String(command.replace("/fixture/bkpr-a", "/fixture/user-wrapper"));
        } else {
            value["user_modified"] = Value::Bool(true);
        }
        document.array_change(&entry.keys, Some(0), Some(&value))?;
        fs::write(&entry.file, document.bytes())?;
        let before = fs::read(&entry.file)?;
        assert!(
            plan(
                &definition,
                &paths,
                std::slice::from_ref(&installed),
                Mode::Update
            )
            .is_err()
        );
        assert_eq!(fs::read(&entry.file)?, before);
    }
    Ok(())
}

#[test]
fn agy_installs_over_the_empty_file_its_first_start_leaves() -> Result<()> {
    let (_root, paths) = fixture()?;
    let config = paths.home.join(".gemini/config/mcp_config.json");
    directory(config.parent().unwrap(), true)?;
    fs::write(&config, "")?;
    apply(&paths, &agy::definition(&paths)?, &[], Mode::Install)?;
    let value: Value = serde_json::from_slice(&fs::read(&config)?)?;
    assert_eq!(
        value["mcpServers"]["bkpr"]["command"].as_str(),
        Some("/fixture/bkpr-a")
    );
    fs::write(&config, "{")?;
    assert!(agy::definition(&paths).is_err());
    Ok(())
}

fn two_documents(paths: &Paths, suffix: &str) -> Result<Definition> {
    let mut definition = agy::definition(paths)?;
    definition.entries = vec![
        Entry::value(
            "first",
            paths.home.join("a.json"),
            Format::Json,
            &["bkpr"],
            Value::String(format!("first-{suffix}")),
        ),
        Entry::value(
            "second",
            paths.home.join("z.json"),
            Format::Json,
            &["bkpr"],
            Value::String(format!("second-{suffix}")),
        ),
    ];
    definition.removals.clear();
    Ok(definition)
}
#[test]
fn concurrent_native_writer_is_preserved_and_earlier_files_roll_back() -> Result<()> {
    let (_root, paths) = fixture()?;
    let definition = two_documents(&paths, "a")?;
    let first = paths.home.join("a.json");
    let second = paths.home.join("z.json");
    let original = b"{\n  // user comment\n  \"keep\": true\n}\n";
    fs::write(&first, original)?;
    let plan = plan(&definition, &paths, &[], Mode::Install)?;
    let concurrent = b"{\"native_writer\":true}\n";
    fs::write(&second, concurrent)?;
    let manifest = location(&paths, &definition)?;
    directory(manifest.parent().unwrap(), true)?;
    publish_bundle(&definition)?;
    assert!(commit(&plan, &manifest, false).is_err());
    assert_eq!(fs::read(&first)?, original);
    assert_eq!(fs::read(&second)?, concurrent);
    assert!(!manifest.exists());
    assert!(!manifest.with_file_name("pending.json").exists());
    Ok(())
}
#[test]
fn interrupted_multi_document_install_repairs_only_proven_owned_generations() -> Result<()> {
    let (_root, paths) = fixture()?;
    let first = two_documents(&paths, "a")?;
    let plan = plan(&first, &paths, &[], Mode::Install)?;
    let manifest = location(&paths, &first)?;
    directory(manifest.parent().unwrap(), true)?;
    publish_bundle(&first)?;
    write(
        &manifest.with_file_name("pending.json"),
        Some(&serde_json::to_vec(&plan.journal)?),
        0o600,
    )?;
    let change = &plan.changes[0];
    write(&change.path, change.after.as_deref(), change.mode)?;
    let pending = journal(&manifest.with_file_name("pending.json"), HarnessKind::Agy)?
        .context("missing interrupted ownership")?;
    let second = two_documents(&paths, "b")?;
    let installed = apply(&paths, &second, &pending.owners, Mode::Update)?;
    verify_record(&installed)?;
    assert!(!manifest.with_file_name("pending.json").exists());
    let first: Value = serde_json::from_slice(&fs::read(paths.home.join("a.json"))?)?;
    let second: Value = serde_json::from_slice(&fs::read(paths.home.join("z.json"))?)?;
    assert_eq!(first["bkpr"], "first-b");
    assert_eq!(second["bkpr"], "second-b");
    Ok(())
}
#[test]
fn bundle_cleanup_respects_live_launches_and_retains_modified_files() -> Result<()> {
    let (_root, paths) = fixture()?;
    let definition = agy::definition(&paths)?;
    publish_bundle(&definition)?;
    let lease = private_file(&definition.bundle.root.join(".lease"), false)?;
    FileExt::lock_shared(&lease)?;
    let lease = Lease(lease);
    gc::collect(&paths, HarnessKind::Agy, true)?;
    assert!(definition.bundle.root.join("registration.json").exists());
    drop(lease);
    let changed = definition.bundle.root.join("registration.json");
    fs::write(&changed, b"user-modified")?;
    assert!(!gc::collect(&paths, HarnessKind::Agy, true)?.is_empty());
    assert_eq!(fs::read(&changed)?, b"user-modified");
    fs::write(&changed, definition.bundle.files[0].bytes.as_ref())?;
    gc::collect(&paths, HarnessKind::Agy, true)?;
    assert!(!definition.bundle.root.exists());
    Ok(())
}

fn legacy_omp(
    paths: &Paths,
    definition: &Definition,
    name: &str,
) -> Result<(PathBuf, PathBuf, Value)> {
    let loader = &definition.files[0].path;
    let config = loader.parent().unwrap().parent().unwrap().join(name);
    let location = paths.manifest(HarnessKind::Omp, &[loader, &config]);
    let server = serde_json::json!({
        "type": "stdio",
        "command": paths.program,
        "args": ["capture", "installed-mcp", "--harness", "omp", "--installation", location],
    });
    let mut manifest = stored(definition, &paths.program);
    manifest.entries = ["type", "command", "args"]
        .into_iter()
        .map(|key| {
            Entry::value(
                &format!("mcp-{key}"),
                config.clone(),
                Format::Json,
                &["mcpServers", "bkpr", key],
                server[key].clone(),
            )
        })
        .collect();
    let old_loader = b"export { default } from './legacy.ts';\n";
    manifest.files[0].digest = digest(old_loader);
    write(loader, Some(old_loader), 0o600)?;
    write(&location, Some(&serde_json::to_vec(&manifest)?), 0o600)?;
    Ok((location, config, server))
}

#[test]
fn fresh_omp_install_owns_only_extension_discovery() -> Result<()> {
    let (_root, paths) = fixture()?;
    let definition = omp::definition(&paths, &[], true)?;
    let installed = apply(&paths, &definition, &[], Mode::Install)?;
    let loader = &definition.files[0].path;
    let agent = loader.parent().unwrap().parent().unwrap();
    assert!(!agent.join("mcp.json").exists());
    assert!(!agent.join(".mcp.json").exists());
    assert!(installed.entries.is_empty());
    assert_eq!(
        runtime_at(&paths, HarnessKind::Omp, &[])?.unwrap().manifest,
        paths.manifest(HarnessKind::Omp, &[loader])
    );
    let config = agent.join(".mcp.json");
    let unrelated = br#"{"mcpServers":{"other":{"command":"unrelated"}}}"#;
    fs::write(&config, unrelated)?;
    let owners = [installed];
    assert!(
        plan(&definition, &paths, &owners, Mode::Inspect)?
            .changes
            .is_empty()
    );
    apply(&paths, &definition, &owners, Mode::Uninstall)?;
    assert_eq!(fs::read(config)?, unrelated);
    assert!(!loader.exists());
    Ok(())
}

#[test]
fn omp_migration_preserves_native_contents_and_stable_profile_scope() -> Result<()> {
    for (name, other_name) in [("mcp.json", ".mcp.json"), (".mcp.json", "mcp.json")] {
        let (_root, mut paths) = fixture()?;
        paths
            .environment
            .insert("OMP_PROFILE".into(), "fixture".into());
        let definition = omp::definition(&paths, &[], true)?;
        let (location, config, server) = legacy_omp(&paths, &definition, name)?;
        let other = config.with_file_name(other_name);
        let other_contents = br#"{"mcpServers":{"other-file":{"command":"preserve"}}}"#;
        fs::write(&other, other_contents)?;
        let original = format!(
            r#"{{
  // preserve this comment
  "disabledServers": ["unrelated-disabled"],
  "mcpServers": {{
    "bkpr": {server},
    "other": {{ "command": "preserve" }}
  }}
}}
"#
        );

        fs::write(&config, &original)?;
        let old = record(&location, HarnessKind::Omp)?.context("missing legacy ownership")?;
        let owners = [old];
        let stale = runtime_at(&paths, HarnessKind::Omp, &[])
            .err()
            .context("legacy install activated")?;
        assert!(stale.to_string().contains("bkpr install omp --update"));
        assert!(
            plan(&definition, &paths, &owners, Mode::DryRun)?
                .changes
                .iter()
                .any(|change| change.path == config)
        );
        assert_eq!(fs::read_to_string(&config)?, original);
        let updated = apply(&paths, &definition, &owners, Mode::Update)?;
        assert!(updated.entries.is_empty());
        let result = fs::read_to_string(&config)?;
        assert!(result.contains("// preserve this comment"));
        let document = config::Document::parse(Format::Json, Some(result.as_bytes()), &config)?;
        assert!(
            document
                .get(&["mcpServers".into(), "bkpr".into()])?
                .is_none()
        );
        assert_eq!(
            document.get(&["mcpServers".into(), "other".into()])?,
            Some(serde_json::json!({"command": "preserve"}))
        );
        assert_eq!(
            document.get(&["disabledServers".into()])?,
            Some(serde_json::json!(["unrelated-disabled"]))
        );
        assert_eq!(fs::read(&other)?, other_contents);
        fs::remove_file(&config)?;
        assert_eq!(
            runtime_at(&paths, HarnessKind::Omp, &[])?.unwrap().manifest,
            location
        );
        apply(&paths, &definition, &[updated], Mode::Uninstall)?;
        assert!(!location.exists());
        assert_eq!(fs::read(other)?, other_contents);
    }
    Ok(())
}

#[test]
fn omp_migration_refuses_modified_owned_registrations() -> Result<()> {
    let (_root, paths) = fixture()?;
    let definition = omp::definition(&paths, &[], true)?;
    let (location, config, server) = legacy_omp(&paths, &definition, "mcp.json")?;
    let old = record(&location, HarnessKind::Omp)?.context("missing legacy ownership")?;
    let owners = [old];
    let other = config.with_file_name(".mcp.json");
    let untouched = fs::read(&location)?;
    for (key, value) in [
        ("command", serde_json::json!("foreign")),
        ("enabled", serde_json::json!(false)),
        ("instructions", serde_json::json!(false)),
        ("toolPolicy", serde_json::json!({"deny": ["control"]})),
    ] {
        let mut edited = server.clone();
        edited[key] = value;
        let bytes = serde_json::to_vec(&serde_json::json!({"mcpServers": {"bkpr": edited}}))?;
        fs::write(&config, &bytes)?;
        assert!(plan(&definition, &paths, &owners, Mode::Update).is_err());
        assert_eq!(fs::read(&config)?, bytes);
        assert_eq!(fs::read(&location)?, untouched);
    }
    let exact = serde_json::to_vec(&serde_json::json!({"mcpServers": {"bkpr": server}}))?;
    fs::write(&config, &exact)?;
    for foreign in [
        br#"{"mcpServers":{"bkpr":{"command":"foreign"}}}"#.as_slice(),
        br#"{"disabledServers":["bkpr"]}"#,
    ] {
        fs::write(&other, foreign)?;
        let planned = plan(&definition, &paths, &owners, Mode::Update)?;
        assert!(planned.changes.iter().any(|change| change.path == config));
        assert!(!planned.changes.iter().any(|change| change.path == other));
        assert_eq!(fs::read(&other)?, foreign);
        assert_eq!(fs::read(&config)?, exact);
    }
    let denied = serde_json::to_vec(
        &serde_json::json!({"disabledServers": ["bkpr"], "mcpServers": {"bkpr": server}}),
    )?;
    fs::write(&config, &denied)?;
    let error = plan(&definition, &paths, &owners, Mode::Update)
        .err()
        .context("ignored the native denylist")?;
    assert!(error.to_string().contains("MCP policy disables bkpr"));
    assert_eq!(fs::read(&config)?, denied);
    Ok(())
}

#[test]
fn omp_migrates_owned_profile_config_in_the_project_directory() -> Result<()> {
    let (_root, mut paths) = fixture()?;
    paths.environment.insert(
        "PI_CODING_AGENT_DIR".into(),
        paths.cwd.join(".omp").into_os_string(),
    );
    let definition = omp::definition(&paths, &[], true)?;
    let (location, config, server) = legacy_omp(&paths, &definition, "mcp.json")?;
    fs::write(
        &config,
        serde_json::to_vec(&serde_json::json!({"mcpServers": {"bkpr": server}}))?,
    )?;
    let previous = record(&location, HarnessKind::Omp)?.context("missing legacy ownership")?;
    let definition = omp::definition(&paths, &[], true)?;
    assert!(definition.blockers.is_empty());
    let updated = apply(&paths, &definition, &[previous], Mode::Update)?;
    assert!(updated.entries.is_empty());
    let contents: Value = serde_json::from_slice(&fs::read(config)?)?;
    assert!(contents["mcpServers"].get("bkpr").is_none());
    assert!(runtime_at(&paths, HarnessKind::Omp, &[])?.is_some());
    Ok(())
}

#[test]
fn interrupted_omp_migration_recovers_without_recreating_mcp() -> Result<()> {
    let (_root, paths) = fixture()?;
    let definition = omp::definition(&paths, &[], true)?;
    let (location, config, server) = legacy_omp(&paths, &definition, ".mcp.json")?;
    let native = serde_json::json!({"mcpServers": {"bkpr": server}});
    fs::write(&config, serde_json::to_vec(&native)?)?;
    let old = record(&location, HarnessKind::Omp)?.context("missing legacy ownership")?;
    let first = plan(&definition, &paths, &[old], Mode::Update)?;
    let pending = location.with_file_name("pending.json");
    write(&pending, Some(&serde_json::to_vec(&first.journal)?), 0o600)?;
    let changed = first
        .changes
        .iter()
        .find(|change| change.path == config)
        .unwrap();
    write(&changed.path, changed.after.as_deref(), changed.mode)?;
    assert!(runtime_at(&paths, HarnessKind::Omp, &[]).is_err());
    let owners = journal(&pending, HarnessKind::Omp)?.unwrap().owners;
    apply(&paths, &definition, &owners, Mode::Update)?;
    assert!(!pending.exists());
    assert_eq!(
        runtime_at(&paths, HarnessKind::Omp, &[])?.unwrap().manifest,
        location
    );
    let actual: Value = serde_json::from_slice(&fs::read(config)?)?;
    assert!(actual["mcpServers"].get("bkpr").is_none());
    Ok(())
}

#[test]
fn launch_only_omp_respects_profile_denylist_and_extension_disable() -> Result<()> {
    let (_root, paths) = fixture()?;
    assert!(runtime_at(&paths, HarnessKind::Omp, &[])?.is_none());
    let project = paths.cwd.join(".mcp.json");
    let foreign = br#"{"mcpServers":{"bkpr":{"command":"foreign"}}}"#;
    fs::write(&project, foreign)?;
    assert!(runtime_at(&paths, HarnessKind::Omp, &[])?.is_none());
    assert_eq!(fs::read(project)?, foreign);
    let agent = paths.home.join(".omp/agent");
    directory(&agent, false)?;
    let incidental = agent.join(".mcp.json");
    let denied = br#"{"disabledServers":["bkpr"]}"#;
    fs::write(&incidental, denied)?;
    assert!(runtime_at(&paths, HarnessKind::Omp, &[])?.is_none());
    let canonical = agent.join("mcp.json");
    fs::write(&canonical, denied)?;
    assert!(runtime_at(&paths, HarnessKind::Omp, &[]).is_err());
    assert_eq!(fs::read(&canonical)?, denied);
    assert_eq!(fs::read(incidental)?, denied);
    fs::remove_file(canonical)?;
    let native = agent.join("config.yml");
    let disabled = "disabledExtensions: [extension-module:bkpr]\n";
    fs::write(&native, disabled)?;
    assert!(runtime_at(&paths, HarnessKind::Omp, &[]).is_err());
    let definition = omp::definition(&paths, &[], true)?;
    assert!(definition.blockers.is_empty());
    apply(&paths, &definition, &[], Mode::Install)?;
    assert!(runtime_at(&paths, HarnessKind::Omp, &[]).is_err());
    assert_eq!(fs::read_to_string(native)?, disabled);
    Ok(())
}

#[test]
fn installed_hooks_keep_the_launch_state_directory() -> Result<()> {
    let capture = super::super::Capture {
        grant: bkpr_protocol::CaptureGrant {
            launch_id: "launch".into(),
            token: "token".into(),
            pane_id: "pane".into(),
            kind: HarnessKind::Claude,
        },
        program: PathBuf::from("/unused/bkpr"),
        socket: PathBuf::from("/unused/socket"),
        revoke_on_drop: false,
        ended: std::sync::atomic::AtomicBool::new(false),
    };
    let command = hook_command(
        Path::new("/bkpr"),
        &capture,
        Path::new("/private/launch/capture.json"),
        "claude-wait",
    )?;
    let directory = command
        .get_envs()
        .find(|(name, _)| *name == "BKPR_CLAUDE_INBOX_DIR")
        .and_then(|(_, value)| value);
    assert_eq!(directory, Some("/private/launch".as_ref()));
    assert!(command.get_args().eq(["capture", "claude-wait"]));
    Ok(())
}
