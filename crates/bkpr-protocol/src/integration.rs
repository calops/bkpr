//! Durable native-integration ownership records shared by installer and daemon observation.
use crate::HarnessKind;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

/// Schema version written into owned native integration records.
pub const INTEGRATION_SCHEMA: u32 = 1;
/// Integration ownership records under the user data directory, relative to XDG_DATA_HOME.
pub const INTEGRATION_DATA_SUBDIR: &str = "bkpr/integrations";
/// Owned per-harness profile records inside the integration data root.
pub const INTEGRATION_PROFILES_DIR: &str = "profiles";
/// Immutable integration implementation roots inside the integration data root.
pub const INTEGRATION_VERSIONS_DIR: &str = "versions";
/// Owned integration manifest file name.
pub const INTEGRATION_MANIFEST_FILE: &str = "manifest.json";
/// Interrupted multi-document installation journal file name.
pub const INTEGRATION_PENDING_FILE: &str = "pending.json";
/// Immutable bundle ownership metadata file name.
pub const INTEGRATION_BUNDLE_FILE: &str = ".bundle.json";
/// Maximum private record file size accepted by installer/observation readers.
pub const INTEGRATION_MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_PROFILES_SCANNED: usize = 64;

/// Omp's native user MCP file names recognized by legacy scope validation.
pub const OMP_MCP_FILENAMES: [&str; 2] = ["mcp.json", ".mcp.json"];
/// Outgoing MCP field IDs and native Omp keys attested by a legacy record.
pub const OMP_MCP_FIELDS: [(&str, &str); 3] = [
    ("mcp-type", "type"),
    ("mcp-command", "command"),
    ("mcp-args", "args"),
];
/// Native Omp user MCP file name.
pub const OMP_USER_MCP_FILENAME: &str = "mcp.json";

/// Native configuration syntax, edited without replacing unrelated formatting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// JSON or JSONC using the maintained concrete syntax tree.
    Json,
    /// TOML using the maintained formatting-preserving editor.
    Toml,
}

/// One owned native value or array member, independent of neighboring user settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    /// Stable identity across program and bundle updates.
    pub id: String,
    /// Absolute native configuration path.
    pub file: PathBuf,
    /// Native syntax.
    pub format: Format,
    /// Object or table keys to the owned slot.
    pub keys: Vec<String>,
    /// Credential-free native configuration value.
    pub value: Value,
    /// Whether the slot identifies an array member rather than an entire value.
    pub array: bool,
    /// Conservative marker for detecting edited or unknown owned-looking array members.
    pub marker: Option<String>,
    /// Schema-1 recovery metadata for the retired Claude allow-list installer.
    #[serde(default, rename = "default", skip_serializing_if = "is_false")]
    pub legacy_default: bool,
    /// Schema-1 records distinguish foreign or relinquished Claude rules.
    #[serde(default, rename = "preserved", skip_serializing_if = "is_false")]
    pub legacy_preserved: bool,
}

impl Entry {
    /// Describe a single owned object or table slot.
    pub fn value(id: &str, file: PathBuf, format: Format, keys: &[&str], value: Value) -> Self {
        Self {
            id: id.into(),
            file,
            format,
            keys: keys.iter().map(|key| (*key).into()).collect(),
            value,
            array: false,
            marker: None,
            legacy_default: false,
            legacy_preserved: false,
        }
    }
    /// Describe one owned member without replacing the surrounding native array.
    pub fn array(
        id: &str,
        file: PathBuf,
        format: Format,
        keys: &[&str],
        value: Value,
        marker: String,
    ) -> Self {
        Self {
            id: id.into(),
            file,
            format,
            keys: keys.iter().map(|key| (*key).into()).collect(),
            value,
            array: true,
            marker: Some(marker),
            legacy_default: false,
            legacy_preserved: false,
        }
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// Native integration subtree removed only by explicit uninstall after ownership checks.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Removal {
    /// Absolute native configuration path.
    pub file: PathBuf,
    /// Native syntax.
    pub format: Format,
    /// Logical server or hook subtree.
    pub keys: Vec<String>,
    /// Related native metadata permitted alongside the exact owned leaves.
    pub allowed: Vec<String>,
}

/// Credential-free stored integration file or executable asset.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredFile {
    /// Stable file identity within the harness definition.
    pub id: String,
    /// Absolute native configuration or immutable bundle path.
    pub path: PathBuf,
    /// SHA-256 digest of the stored bytes.
    pub digest: String,
    /// Whether the native file requires executable permissions.
    pub executable: bool,
}

/// Verified ownership record for one native integration profile.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    /// Ownership record schema version.
    pub schema: u32,
    /// Harness family that owns this profile.
    pub kind: HarnessKind,
    /// Absolute matching Bkpr executable recorded in native commands.
    pub program: PathBuf,
    /// Bkpr version that wrote the record.
    pub version: String,
    /// Immutable integration implementation root.
    pub root: PathBuf,
    /// Immutable implementation assets.
    pub assets: Vec<StoredFile>,
    /// Owned native configuration values.
    pub entries: Vec<Entry>,
    /// Whole owned native discovery files.
    pub files: Vec<StoredFile>,
    /// Logical native subtrees removed on explicit uninstall.
    pub removals: Vec<Removal>,
    /// Historical Omp MCP scope retained for migration only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omp_legacy_mcp: Option<PathBuf>,
}

/// Compute the ownership manifest path for a harness's native configuration files.
pub fn manifest_path(data: &Path, kind: HarnessKind, native_files: &[&Path]) -> PathBuf {
    let mut files = native_files.to_vec();
    files.sort_unstable();
    files.dedup();
    let mut hash = Sha256::new();
    for file in files {
        let name = file.as_os_str().as_encoded_bytes();
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name);
    }
    data.join(kind.as_str())
        .join(INTEGRATION_PROFILES_DIR)
        .join(format!("{:x}", hash.finalize()))
        .join(INTEGRATION_MANIFEST_FILE)
}

/// Resolve the optional historical Omp MCP scope without claiming settings.
pub fn omp_scope_mcp(manifest: &Manifest) -> Result<Option<&Path>> {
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
            OMP_MCP_FILENAMES
                .iter()
                .any(|name| file == agent.join(name)),
            "invalid Omp MCP ownership path"
        );
    }
    Ok(file)
}

/// Verify that a schema-one record attests to the exact historical Omp transport.
pub fn validate_omp_legacy_record(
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
        path.with_file_name(INTEGRATION_MANIFEST_FILE)
    ]);
    let values = [json!("stdio"), json!(manifest.program), args];
    ensure!(
        manifest.entries.len() == OMP_MCP_FIELDS.len()
            && OMP_MCP_FIELDS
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

/// Refuse traversal, symlink ancestors and unsafe directory ownership along an integration path.
pub fn safe_path(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|part| matches!(part, Component::ParentDir)),
        "integration path must be absolute without parent traversal"
    );
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) => {
                ensure!(
                    !metadata.file_type().is_symlink(),
                    "refusing symlink integration path {}",
                    ancestor.display()
                );
                if ancestor != path {
                    ensure!(
                        metadata.is_dir(),
                        "integration ancestor is not a directory: {}",
                        ancestor.display()
                    );
                }
                if metadata.is_dir() {
                    let uid = metadata.uid();
                    let mode = metadata.permissions().mode();
                    ensure!(
                        (uid == 0 || uid == unsafe { libc::geteuid() })
                            && (mode & 0o022 == 0 || uid == 0 && mode & 0o1000 != 0),
                        "unsafe integration directory {}",
                        ancestor.display()
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect integration path {}", ancestor.display()));
            }
        }
    }
    Ok(())
}

fn read_private(path: &Path) -> Result<Option<Vec<u8>>> {
    safe_path(path)?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("read integration file {}", path.display()));
        }
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.nlink() == 1
            && metadata.permissions().mode() & 0o022 == 0
            && metadata.len() <= INTEGRATION_MAX_FILE,
        "unsafe or oversized integration file {}",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(INTEGRATION_MAX_FILE + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= INTEGRATION_MAX_FILE,
        "integration file exceeds 16 MiB: {}",
        path.display()
    );
    Ok(Some(bytes))
}

/// Read one private owned JSON ownership record without following symlinks.
pub fn read_owned_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    if let Err(error) = fs::symlink_metadata(path) {
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(error.into());
    }
    let Some(bytes) = read_private(path)? else {
        return Ok(None);
    };
    let parent = path.parent().context("invalid installation record path")?;
    let directory = fs::metadata(parent)?;
    ensure!(
        directory.uid() == unsafe { libc::geteuid() }
            && directory.permissions().mode() & 0o077 == 0
            && fs::metadata(path)?.permissions().mode() & 0o077 == 0,
        "installation ownership must be private and owned"
    );
    Ok(Some(serde_json::from_slice(&bytes).map_err(|_| {
        anyhow::anyhow!("invalid installation ownership record {}", path.display())
    })?))
}

/// Validate schema, harness kind, profile scope and asset containment of an ownership record.
pub fn validate_manifest_scope(path: &Path, kind: HarnessKind, manifest: &Manifest) -> Result<()> {
    ensure!(
        manifest.schema == INTEGRATION_SCHEMA && manifest.kind == kind,
        "unsupported or mismatched installation ownership record"
    );
    let data = path
        .ancestors()
        .nth(4)
        .context("invalid installation ownership path")?;
    let mut files: Vec<_> = manifest
        .entries
        .iter()
        .map(|entry| entry.file.as_path())
        .chain(manifest.files.iter().map(|file| file.path.as_path()))
        .collect();
    if kind == HarnessKind::Omp {
        let legacy_mcp = omp_scope_mcp(manifest)?;
        files.extend(legacy_mcp);
        validate_omp_legacy_record(manifest, path, legacy_mcp)?;
    } else {
        ensure!(
            manifest.omp_legacy_mcp.is_none(),
            "unexpected legacy Omp scope"
        );
    }
    ensure!(
        manifest_path(data, kind, &files) == path.with_file_name(INTEGRATION_MANIFEST_FILE)
            && manifest.root.parent()
                == Some(
                    data.join(kind.as_str())
                        .join(INTEGRATION_VERSIONS_DIR)
                        .as_path()
                ),
        "installation ownership record has an invalid scope"
    );
    for asset in &manifest.assets {
        ensure!(
            asset.path.starts_with(&manifest.root)
                && !asset
                    .path
                    .components()
                    .any(|part| matches!(part, Component::ParentDir)),
            "installation asset escaped its immutable root"
        );
    }
    Ok(())
}

/// Read and validate one owned manifest record, returning `None` when absent.
pub fn read_manifest_record(path: &Path, kind: HarnessKind) -> Result<Option<Manifest>> {
    let manifest: Option<Manifest> = read_owned_record(path)?;
    if let Some(manifest) = &manifest {
        validate_manifest_scope(path, kind, manifest)?;
    }
    Ok(manifest)
}

/// Best-effort durable integration presence for a pane data root: `Some(true)` valid owned
/// record present, `Some(false)` confirmed absent, `None` unreadable/incomplete/unsupported.
pub fn durable_integration_present(data_root: &Path, kind: HarnessKind) -> Option<bool> {
    if !kind.is_managed() {
        return None;
    }
    let profiles = data_root.join(kind.as_str()).join(INTEGRATION_PROFILES_DIR);
    let metadata = match fs::symlink_metadata(&profiles) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    if !metadata.is_dir() || safe_path(&profiles).is_err() {
        return None;
    }
    let entries = fs::read_dir(&profiles).ok()?;
    let mut complete = true;
    for (index, entry) in entries.enumerate() {
        if index >= MAX_PROFILES_SCANNED {
            return None;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        if !file_type.is_dir() || file_type.is_symlink() {
            complete = false;
            continue;
        }
        let manifest = entry.path().join(INTEGRATION_MANIFEST_FILE);
        match read_manifest_record(&manifest, kind) {
            Ok(Some(_)) => return Some(true),
            Ok(None) => {}
            Err(_) => complete = false,
        }
    }
    complete.then_some(false)
}
