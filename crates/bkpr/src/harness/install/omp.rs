//! Omp's profile-scoped native extension discovery and legacy MCP retirement.
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::HarnessKind;
use saphyr::{LoadableYamlNode, Yaml};
use serde_json::{Value, json};

use super::{
    Change, Manifest,
    config::Document,
    types::{Asset, Bundle, Definition, Format, OwnedFile, Paths, read_native},
};

const MCP_FILENAMES: [&str; 2] = ["mcp.json", ".mcp.json"];
const MCP_FIELDS: [(&str, &str); 3] = [
    ("mcp-type", "type"),
    ("mcp-command", "command"),
    ("mcp-args", "args"),
];

fn mcp_keys() -> [String; 2] {
    ["mcpServers".into(), "bkpr".into()]
}

fn profile(value: Option<&std::ffi::OsString>) -> Result<Option<&str>> {
    let Some(value) = value else { return Ok(None) };
    let value = value.to_str().context("Omp profile must be UTF-8")?.trim();
    if value.is_empty() || value == "default" {
        return Ok(None);
    }
    let base = value.split('.').next().unwrap_or_default();
    let reserved = matches!(base, "con" | "prn" | "aux" | "nul")
        || (base.len() == 4
            && (base.starts_with("com") || base.starts_with("lpt"))
            && base.as_bytes()[3].is_ascii_digit());
    ensure!(
        value.len() <= 64
            && value.as_bytes()[0].is_ascii_alphanumeric()
            && value.bytes().all(|byte| byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || b"._-".contains(&byte))
            && !value.ends_with('.')
            && !reserved,
        "invalid native Omp profile"
    );
    Ok(Some(value))
}

fn agent_directory(paths: &Paths) -> Result<PathBuf> {
    // Omp 18.19: pi-utils/dirs.ts selects OMP_PROFILE before PI_PROFILE;
    // getAgentDir() is the unflattened native config root, not an XDG data path.
    let selected = profile(
        paths
            .environment
            .get(std::ffi::OsStr::new("OMP_PROFILE"))
            .or_else(|| paths.environment.get(std::ffi::OsStr::new("PI_PROFILE"))),
    )?;
    let config = paths
        .environment
        .get(std::ffi::OsStr::new("PI_CONFIG_DIR"))
        .filter(|value| !value.is_empty())
        .map(|value| value.to_str().context("Omp config directory must be UTF-8"))
        .transpose()?
        .unwrap_or(".omp");
    // Native path.join(home, config) retains home even for a leading slash.
    let root = paths.home.join(config.trim_start_matches('/'));
    if let Some(selected) = selected {
        return Ok(root.join("profiles").join(selected).join("agent"));
    }
    let fallback = root.join("agent");
    let legacy_profile = profile(paths.environment.get(std::ffi::OsStr::new("PI_PROFILE")))
        .ok()
        .flatten();
    let inherited = legacy_profile.map(|name| root.join("profiles").join(name).join("agent"));
    if paths
        .environment
        .get(std::ffi::OsStr::new("PI_CODING_AGENT_DIR"))
        .is_some_and(|value| {
            inherited
                .as_ref()
                .is_some_and(|path| path.as_os_str() == value)
        })
    {
        return Ok(fallback);
    }
    if paths
        .environment
        .get(std::ffi::OsStr::new("PI_CODING_AGENT_DIR"))
        .is_none_or(|value| value.is_empty())
    {
        return Ok(fallback);
    }
    paths.env_path("PI_CODING_AGENT_DIR", fallback)
}

#[derive(Default)]
struct Preferences {
    extension_disabled: Option<bool>,
    project_mcp: Option<bool>,
}

fn preferences(path: &Path) -> Result<Preferences> {
    let Some(bytes) = read_native(path)? else {
        return Ok(Preferences::default());
    };
    if path
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        let document = Document::parse(Format::Json, Some(&bytes), path)?;
        return Ok(Preferences {
            extension_disabled: document
                .get(&["disabledExtensions".into()])?
                .as_ref()
                .map(|value| {
                    let mut disabled = false;
                    for entry in value
                        .as_array()
                        .context("native Omp disabledExtensions must be an array")?
                    {
                        disabled |= entry
                            .as_str()
                            .context("native Omp disabledExtensions must contain strings")?
                            == "extension-module:bkpr";
                    }
                    Ok::<_, anyhow::Error>(disabled)
                })
                .transpose()?,
            project_mcp: document
                .get(&["mcp".into(), "enableProjectConfig".into()])?
                .as_ref()
                .map(|value| {
                    value
                        .as_bool()
                        .context("native Omp mcp.enableProjectConfig must be a boolean")
                })
                .transpose()?,
        });
    }

    let text = std::str::from_utf8(&bytes).context("native Omp preferences must be UTF-8")?;
    let documents = Yaml::load_from_str(text)
        .map_err(|_| anyhow::anyhow!("invalid native Omp preferences at {}", path.display()))?;
    ensure!(
        documents.len() <= 1,
        "native Omp preferences must contain one YAML document"
    );
    let Some(document) = documents.first() else {
        return Ok(Preferences::default());
    };
    Ok(Preferences {
        extension_disabled: document
            .as_mapping_get("disabledExtensions")
            .map(|value| {
                let mut disabled = false;
                for entry in value
                    .as_sequence()
                    .context("native Omp disabledExtensions must be an array")?
                {
                    disabled |= entry
                        .as_str()
                        .context("native Omp disabledExtensions must contain strings")?
                        == "extension-module:bkpr";
                }
                Ok::<_, anyhow::Error>(disabled)
            })
            .transpose()?,
        project_mcp: document
            .as_mapping_get("mcp")
            .and_then(|value| value.as_mapping_get("enableProjectConfig"))
            .map(|value| {
                value
                    .as_bool()
                    .context("native Omp mcp.enableProjectConfig must be a boolean")
            })
            .transpose()?,
    })
}

fn native_blockers(
    paths: &Paths,
    agent: &Path,
    overlays: &[PathBuf],
    installing: bool,
) -> Result<Vec<String>> {
    let mut sources = Vec::new();
    for name in ["config.yml", "config.yaml", "settings.json"] {
        let path = agent.join(name);
        if path.try_exists()? {
            sources.push(path);
            break;
        }
    }
    if paths.cwd != paths.home {
        let project = paths.cwd.join(".omp");
        sources.extend([project.join("settings.json"), project.join("config.yml")]);
    }
    if let Some(files) = paths
        .environment
        .get(std::ffi::OsStr::new("PI_CONFIG_FILES"))
    {
        for path in std::env::split_paths(files).filter(|path| !path.as_os_str().is_empty()) {
            let path = if let Ok(value) = path.strip_prefix("~/") {
                paths.home.join(value)
            } else {
                path
            };
            sources.push(if path.is_absolute() {
                path
            } else {
                paths.cwd.join(path)
            });
        }
    }
    for path in overlays {
        let path = if let Ok(value) = path.strip_prefix("~/") {
            paths.home.join(value)
        } else {
            path.clone()
        };
        sources.push(if path.is_absolute() {
            path
        } else {
            paths.cwd.join(path)
        });
    }
    let mut disabled = false;
    let mut project_mcp = true;
    let mut blockers = Vec::new();
    for source in sources {
        match preferences(&source) {
            Ok(policy) => {
                disabled = policy.extension_disabled.unwrap_or(disabled);
                project_mcp = policy.project_mcp.unwrap_or(project_mcp);
            }
            Err(_) => blockers.push(format!("Cannot inspect native Omp extension preferences at {}; correct the native configuration before installing or launching managed capture.", source.display())),
        }
    }
    if disabled && !installing {
        blockers.push("Omp's effective native disabledExtensions disables extension-module:bkpr; enable the extension natively to use managed capture.".into());
    }
    if project_mcp {
        for directory in [paths.cwd.join(".omp"), paths.cwd.clone()] {
            for name in MCP_FILENAMES {
                let file = directory.join(name);
                match has_mcp_server(&file) {
                    Ok(true) => blockers.push(format!("A project Omp MCP registration for bkpr in {} conflicts with the Bkpr extension; resolve it without changing unrelated servers.", file.display())),
                    Ok(false) => {}
                    Err(_) => blockers.push(format!("Cannot inspect the project Omp MCP configuration at {}; correct it before installing or launching managed capture.", file.display())),
                }
            }
        }
    }
    Ok(blockers)
}

/// Plan Omp's native extension discovery; the extension supplies activation and tools.
pub(super) fn definition(
    paths: &Paths,
    overlays: &[PathBuf],
    installing: bool,
) -> Result<Definition> {
    let agent = agent_directory(paths)?;
    let blockers = native_blockers(paths, &agent, overlays, installing)?;
    let mut assets: Vec<_> = crate::harness::omp::EXTENSION_FILES
        .iter()
        .map(|&(path, bytes)| Asset::borrowed(path, bytes))
        .collect();
    assets.push(Asset::borrowed(
        "package.json",
        br#"{"name":"bkpr-omp-native","private":true,"type":"module","omp":{"extensions":["omp/index.ts"]}}"#,
    ));
    let bundle = Bundle::new(paths, HarnessKind::Omp, assets)?;
    let loader_path = agent.join("extensions/bkpr.ts");
    let source = pathdiff::diff_paths(
        bundle.root.join("omp/index.ts"),
        loader_path
            .parent()
            .context("Omp extension has no directory")?,
    )
    .context("Omp native extension must be reachable by relative import")?;
    let source = format!(
        "./{}",
        source
            .to_str()
            .context("Omp native extension path must be UTF-8")?
    );
    let loader = OwnedFile::text(
        "extension",
        loader_path,
        format!(
            "export {{ default }} from {};\n",
            serde_json::to_string(&source)?
        ),
    );
    Ok(Definition {
        kind: HarnessKind::Omp,
        bundle,
        entries: Vec::new(),
        files: vec![loader],
        removals: Vec::new(),
        blockers,
        notes: vec![
            "Restart Omp to reload its native Bkpr extension. Disable it with Omp's disabledExtensions entry extension-module:bkpr or --no-extensions. Native tool filters and approvals still apply. Bkpr control skills are supplied only to managed launches and respect --no-skills.".into(),
        ],
    })
}

/// Find the current or historical ownership location for the selected profile.
pub(super) fn location(paths: &Paths, loader: &Path) -> Result<PathBuf> {
    let agent = loader
        .parent()
        .and_then(Path::parent)
        .context("invalid Omp discovery path")?;
    let current = paths.manifest(HarnessKind::Omp, &[loader]);
    let mut found = None;
    for candidate in std::iter::once(current.clone()).chain(
        MCP_FILENAMES.map(|name| paths.manifest(HarnessKind::Omp, &[loader, &agent.join(name)])),
    ) {
        if exists(&candidate)? || exists(&candidate.with_file_name("pending.json"))? {
            ensure!(
                found.is_none(),
                "multiple Omp ownership records for {}",
                loader.display()
            );
            found = Some(candidate);
        }
    }
    Ok(found.unwrap_or(current))
}

fn exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("inspect Omp ownership path {}", path.display()))
        }
    }
}

// Keep a migrated profile at its original ownership location, so the existing
// transaction can replace both native config and ownership under one journal.
// The scope path confers no ownership over the retired MCP settings.
/// Resolve the optional historical profile identity without claiming any settings.
pub(super) fn scope_mcp(manifest: &Manifest) -> Result<Option<&Path>> {
    ensure!(
        manifest.files.len() == 1 && manifest.files[0].id == "extension",
        "invalid Omp extension ownership"
    );
    let loader = &manifest.files[0].path;
    let agent = loader
        .parent()
        .and_then(Path::parent)
        .context("invalid Omp discovery path")?;
    ensure!(
        *loader == agent.join("extensions/bkpr.ts"),
        "invalid Omp discovery path"
    );
    let file = if let Some(entry) = manifest.entries.first() {
        ensure!(
            manifest.omp_legacy_mcp.is_none(),
            "invalid legacy Omp scope"
        );
        Some(entry.file.as_path())
    } else {
        manifest.omp_legacy_mcp.as_deref()
    };
    if let Some(file) = file {
        ensure!(
            MCP_FILENAMES.iter().any(|name| file == agent.join(name)),
            "invalid Omp MCP ownership path"
        );
    }
    Ok(file)
}

/// Verify that the schema-one record attests to the exact historical transport.
pub(super) fn validate_legacy_record(
    manifest: &Manifest,
    path: &Path,
    mcp: Option<&Path>,
) -> Result<()> {
    if manifest.entries.is_empty() {
        return Ok(());
    }
    let file = mcp.context("missing legacy Omp scope")?;
    let args = json!([
        "capture",
        "installed-mcp",
        "--harness",
        "omp",
        "--installation",
        path.with_file_name("manifest.json")
    ]);
    let values = [json!("stdio"), json!(manifest.program), args];
    ensure!(
        manifest.entries.len() == MCP_FIELDS.len()
            && MCP_FIELDS
                .into_iter()
                .zip(values)
                .all(|((id, key), value)| {
                    manifest.entries.iter().any(|entry| {
                        entry.id == id
                            && entry.file == file
                            && entry.format == Format::Json
                            && entry.keys == ["mcpServers", "bkpr", key]
                            && !entry.array
                            && entry.marker.is_none()
                            && !entry.legacy_default
                            && !entry.legacy_preserved
                            && entry.value == value
                    })
                }),
        "unsupported legacy Omp MCP ownership record"
    );
    Ok(())
}

fn has_mcp_server(path: &Path) -> Result<bool> {
    let Some(bytes) = read_native(path)? else {
        return Ok(false);
    };
    Ok(Document::parse(Format::Json, Some(&bytes), path)?
        .get(&mcp_keys())?
        .is_some())
}

fn server_denied(document: &Document) -> Result<bool> {
    Ok(document
        .get(&["disabledServers".into()])?
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|names| names.iter().any(|name| name.as_str() == Some("bkpr"))))
}

/// Check native profile MCP conflicts without changing or adopting foreign settings.
/// Only an explicit mutation may apply the returned exact, journaled retirement.
pub(super) fn plan_mcp(
    loader: &Path,
    owners: &[Manifest],
    removing: bool,
) -> Result<Option<(Change, usize)>> {
    let agent = loader
        .parent()
        .and_then(Path::parent)
        .context("invalid Omp discovery path")?;
    let mut change = None;
    for name in MCP_FILENAMES {
        let file = agent.join(name);
        let owned = owners
            .iter()
            .any(|owner| owner.entries.iter().any(|entry| entry.file == file));
        if removing && !owned {
            continue;
        }
        let before = if owned {
            super::read(&file)?
        } else {
            read_native(&file)?
        };
        let Some(bytes) = &before else {
            continue;
        };
        let mut document = Document::parse(Format::Json, Some(bytes), &file)?;
        if !removing && server_denied(&document)? {
            bail!(
                "Omp MCP policy disables bkpr in {}; use native disabledExtensions: [extension-module:bkpr] for the Bkpr extension instead",
                file.display()
            );
        }
        let keys = mcp_keys();
        let Some(server) = document.get(&keys)? else {
            continue;
        };
        let owner = owners.iter().enumerate().rev().find(|(_, owner)| {
            owner.entries.len() == MCP_FIELDS.len()
                && owner.entries.iter().all(|entry| {
                    entry.file == file
                        && entry
                            .keys
                            .last()
                            .is_some_and(|key| server.get(key) == Some(&entry.value))
                })
        });
        let Some((index, owner)) = owner else {
            bail!(
                "foreign or modified Omp MCP registration for bkpr in {}; leave it unchanged and resolve the conflict before using the Bkpr extension",
                file.display()
            );
        };
        ensure!(
            server
                .as_object()
                .is_some_and(|fields| fields.len() == MCP_FIELDS.len()),
            "Omp MCP registration for bkpr has user settings in {}; move any disable policy to disabledExtensions: [extension-module:bkpr] and review other server preferences before removing them and retrying",
            file.display()
        );
        // Check leaf uniqueness before removing the entire subtree. Conversion
        // to a serde object can collapse duplicate keys.
        for entry in &owner.entries {
            ensure!(
                document.get(&entry.keys)?.as_ref() == Some(&entry.value),
                "modified Omp MCP registration for bkpr in {}",
                file.display()
            );
        }
        document.set(&keys, None)?;
        ensure!(change.is_none(), "multiple owned Omp MCP registrations");
        let mode = std::fs::metadata(&file)?.permissions().mode() & 0o777;
        change = Some((
            Change {
                path: file,
                before,
                after: Some(document.bytes()),
                mode,
            },
            index,
        ));
    }
    Ok(change)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(root: &std::path::Path) -> Paths {
        Paths {
            home: root.join("home"),
            data: root.join("data"),
            program: root.join("bin/bkpr"),
            cwd: root.join("project"),
            environment: Default::default(),
        }
    }

    #[test]
    fn native_profile_precedence_keeps_the_loader_in_the_selected_account() {
        let root = tempfile::tempdir().unwrap();
        let mut paths = paths(root.path());
        paths
            .environment
            .insert("PI_PROFILE".into(), "legacy".into());
        paths
            .environment
            .insert("OMP_PROFILE".into(), "review".into());
        paths
            .environment
            .insert("PI_CODING_AGENT_DIR".into(), "/another-account".into());
        assert_eq!(
            agent_directory(&paths).unwrap(),
            paths.home.join(".omp/profiles/review/agent")
        );
        paths.environment.insert("OMP_PROFILE".into(), "".into());
        paths.environment.insert(
            "PI_CODING_AGENT_DIR".into(),
            paths
                .home
                .join(".omp/profiles/legacy/agent")
                .into_os_string(),
        );
        assert_eq!(
            agent_directory(&paths).unwrap(),
            paths.home.join(".omp/agent")
        );
        paths
            .environment
            .insert("PI_CODING_AGENT_DIR".into(), "relative agent".into());
        assert_eq!(
            agent_directory(&paths).unwrap(),
            paths.cwd.join("relative agent")
        );
        paths
            .environment
            .insert("OMP_PROFILE".into(), "../outside".into());
        assert!(agent_directory(&paths).is_err());
    }

    #[test]
    fn native_disabled_preferences_follow_project_and_explicit_overlay_precedence() {
        let root = tempfile::tempdir().unwrap();
        let mut paths = paths(root.path());
        let agent = paths.home.join(".omp/agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(paths.cwd.join(".omp")).unwrap();
        std::fs::write(
            agent.join("config.yml"),
            "# Native user preferences\ndisabledExtensions: [extension-module:bkpr]\n",
        )
        .unwrap();
        assert!(!definition(&paths, &[], false).unwrap().blockers.is_empty());
        assert!(definition(&paths, &[], true).unwrap().blockers.is_empty());
        std::fs::write(
            paths.cwd.join(".omp/config.yml"),
            "disabledExtensions: []\n",
        )
        .unwrap();
        assert!(definition(&paths, &[], false).unwrap().blockers.is_empty());
        let overlay = paths.cwd.join("native override.yml");
        std::fs::write(&overlay, "disabledExtensions:\n  - extension-module:bkpr\n").unwrap();
        paths
            .environment
            .insert("PI_CONFIG_FILES".into(), overlay.into_os_string());
        assert!(!definition(&paths, &[], false).unwrap().blockers.is_empty());
    }

    #[test]
    fn project_yaml_does_not_shadow_other_fields_from_legacy_json() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        let project = paths.cwd.join(".omp");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("settings.json"),
            r#"{"disabledExtensions":["extension-module:bkpr"]}"#,
        )
        .unwrap();
        std::fs::write(project.join("config.yml"), "mcp:\n  shared: true\n").unwrap();
        assert!(!definition(&paths, &[], false).unwrap().blockers.is_empty());
    }
}
