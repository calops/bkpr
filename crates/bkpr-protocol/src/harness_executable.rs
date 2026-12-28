//! Native harness executable lookup shared by `bkpr run` and the session host.
use anyhow::{Result, bail};
use std::{
    env,
    ffi::{CString, OsStr},
    fs,
    io::Read,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

/// Whether `path` is a regular file the effective user may execute.
pub fn is_executable(path: &Path, metadata: &fs::Metadata) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
    metadata.is_file()
        && unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) }
            == 0
}

fn same_file(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

// Stale wrapper entries from earlier Bkpr versions may remain on PATH; never execute them via `bkpr run`.
fn managed_script(path: &Path, length: u64) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut buffer = [0; 8192];
    let bytes = &mut buffer[..length.min(8192) as usize];
    if file.read_exact(bytes).is_err() || !bytes.starts_with(b"#!") {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    (text.contains("--wrapper-dir")
        && ["claude-launch", "codex-launch", "omp-launch", "agy-launch"]
            .iter()
            .any(|command| text.contains(command)))
        || (text.contains("BKPR_HARNESS_WRAPPER_DIR") && text.contains(" run "))
}

fn managed_link(path: &Path) -> bool {
    if fs::read_link(path).is_err() {
        return false;
    }
    let Ok(target) = fs::canonicalize(path) else {
        return false;
    };
    matches!(
        target.file_name().and_then(OsStr::to_str),
        Some("bkpr" | ".bkpr-wrapped")
    )
}

/// Resolve a harness command as `bkpr run` does, without running it.
///
/// Relative and empty `path` entries are taken from `cwd`. Files the effective user
/// can't execute, files identical to one in `excluded`, links to Bkpr and wrappers left by older Bkpr versions are
/// skipped. The returned path keeps its symlink spelling.
///
/// # Errors
///
/// Returns an error if `name` is not a single path component or nothing on
/// `path` qualifies.
pub fn resolve_on_path(
    name: &str,
    path: &OsStr,
    cwd: &Path,
    excluded: &[fs::Metadata],
) -> Result<PathBuf> {
    if name.is_empty() || name.as_bytes().contains(&b'/') || name == "." || name == ".." {
        bail!("harness executable name must be a single PATH component");
    }
    for directory in env::split_paths(path) {
        let candidate = if directory.is_absolute() {
            directory.join(name)
        } else {
            cwd.join(directory).join(name)
        };
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
        };
        if is_executable(&candidate, &metadata)
            && !excluded.iter().any(|other| same_file(&metadata, other))
            && !managed_link(&candidate)
            && !managed_script(&candidate, metadata.len())
        {
            // Canonicalizing here breaks Nix/native executable symlink dispatch.
            return Ok(candidate);
        }
    }
    bail!("{name} is not installed on PATH")
}
