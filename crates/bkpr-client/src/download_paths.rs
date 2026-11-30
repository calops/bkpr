//! Client-local Downloads directory policy and lexical save destination validation.

use anyhow::{Context, Result};
use bkpr_protocol::channels::{AttachmentDescriptor, AttachmentMediaType};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

static DOWNLOADS: LazyLock<Option<Directory>> = LazyLock::new(system_directory);

/// Client Downloads directory resolved before terminal input starts.
pub(super) struct Directory {
    path: PathBuf,
    create_on_save: bool,
}

impl Directory {
    /// The exact native directory path, which need not be editable UTF-8.
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Prefix this directory to a previously validated relative destination.
    pub(super) fn join(&self, relative: &Path) -> PathBuf {
        let mut path =
            PathBuf::with_capacity(self.path.as_os_str().len() + relative.as_os_str().len() + 1);
        path.push(&self.path);
        path.push(relative);
        path
    }

    /// The directory to create on a worker, if this is the conventional default.
    pub(super) fn create_base(&self) -> Option<&Path> {
        self.create_on_save.then_some(self.path.as_path())
    }

    /// An absolute directory from the client OS, with its creation policy.
    pub(super) fn new(path: PathBuf, create_on_save: bool) -> Option<Self> {
        (path.is_absolute() && !path.as_os_str().as_encoded_bytes().contains(&0)).then_some(Self {
            path,
            create_on_save,
        })
    }
}

/// Resolve the client Downloads directory once, without creating it.
pub(super) fn initialize() {
    let _ = LazyLock::force(&DOWNLOADS);
}

/// Read the startup snapshot without accessing the environment or filesystem.
pub(super) fn directory() -> Option<&'static Directory> {
    LazyLock::get(&DOWNLOADS).and_then(Option::as_ref)
}

#[cfg(not(target_os = "macos"))]
fn system_directory() -> Option<Directory> {
    let home = dirs::home_dir().filter(|path| path.is_absolute())?;
    if let Some(path) = dirs::download_dir().filter(|path| path != &home) {
        let create_on_save = path
            .strip_prefix(&home)
            .is_ok_and(|relative| relative == Path::new("Downloads"));
        if let Some(configured) = Directory::new(path, create_on_save) {
            return Some(configured);
        }
    }
    Directory::new(home.join("Downloads"), true)
}

#[cfg(target_os = "macos")]
fn system_directory() -> Option<Directory> {
    use objc2::rc::autoreleasepool;
    use objc2_foundation::{NSFileManager, NSSearchPathDirectory, NSSearchPathDomainMask};
    use std::{
        ffi::{CStr, OsStr},
        os::unix::ffi::OsStrExt,
    };

    autoreleasepool(|_| {
        let url = NSFileManager::defaultManager()
            .URLsForDirectory_inDomains(
                NSSearchPathDirectory::DownloadsDirectory,
                NSSearchPathDomainMask::UserDomainMask,
            )
            .firstObject()?;
        if !url.isFileURL() {
            return None;
        }
        let repr = url.fileSystemRepresentation();
        // Foundation keeps this NUL-terminated file URL representation alive in the pool.
        let bytes = unsafe { CStr::from_ptr(repr.as_ptr()) }.to_bytes();
        Directory::new(Path::new(OsStr::from_bytes(bytes)).to_owned(), true)
    })
}

/// Create only the named default directory on an explicit download worker.
pub(super) fn create_default(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).context("create client Downloads directory; choose another path"),
    }
}

/// Suggest the original basename without altering its spelling, or a safe generic name.
pub(super) fn suggested_name(file: &AttachmentDescriptor) -> &str {
    if let Some(name) = file.file.as_ref().map(|file| file.display_name.as_str())
        && name.len() <= 255
        && !name.trim().is_empty()
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\'])
        && !name.chars().any(unsafe_text_char)
    {
        return name;
    }
    match file.media_type {
        AttachmentMediaType::Png => "attachment.png",
        AttachmentMediaType::File => "attachment",
    }
}

/// Supply a literal spelling for the collision without rewriting uneditable path bytes.
pub(super) fn replacement_text<'a>(path: &'a Path, base: Option<&Directory>) -> Option<&'a str> {
    base.and_then(|base| path.strip_prefix(base.path()).ok())
        .and_then(|relative| validate_path(relative).ok())
        .or_else(|| {
            if path.is_absolute() {
                validate_path(path).ok()
            } else {
                None
            }
        })
}

/// Check a literal filename and return its Downloads anchor, unless it overrides with an absolute path.
pub(super) fn relative_base<'a>(
    path: &Path,
    base: Option<&'a Directory>,
) -> Result<Option<&'a Directory>, &'static str> {
    validate_path(path)?;
    if path.is_absolute() {
        return Ok(None);
    }
    base.map(Some)
        .ok_or("Client Downloads is unavailable; enter an absolute file path")
}

fn validate_path(path: &Path) -> Result<&str, &'static str> {
    let text = path
        .to_str()
        .filter(|text| !text.chars().any(unsafe_text_char))
        .ok_or("Enter a literal path without control characters")?;
    if !path.is_absolute() && path.components().any(|c| c == Component::ParentDir) {
        return Err("Relative paths cannot contain '..'; enter an absolute path to save elsewhere");
    }
    if matches!(text.rsplit('/').next(), Some("" | "." | "..")) {
        return Err("Enter a file name, not a directory");
    }
    Ok(text)
}

/// Characters that cannot be represented literally and safely in terminal path fields.
pub(super) fn unsafe_text_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{10eeee}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::channels::{AttachmentFile, AttachmentId};
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    #[test]
    fn original_basename_is_kept_exactly_without_trusting_the_host_path() {
        let mut attachment = AttachmentDescriptor {
            id: AttachmentId("attachment".into()),
            media_type: AttachmentMediaType::File,
            alt_text: Some("Not a filename".into()),
            byte_len: 0,
            file: Some(AttachmentFile {
                session_id: "remote".into(),
                host_path: "/remote/artifact-key".into(),
                display_name: " Résumé 2026.pdf ".into(),
                mime_type: "application/pdf".into(),
                sha256: String::new(),
                download_only: false,
            }),
        };
        assert_eq!(suggested_name(&attachment), " Résumé 2026.pdf ");
        for name in [
            "..",
            "../foreign",
            "nested/file",
            "nested\\file",
            "line\nbreak",
            "report\u{202e}slx",
            "\u{10eeee}",
        ] {
            attachment.file.as_mut().unwrap().display_name = name.into();
            assert_eq!(suggested_name(&attachment), "attachment");
        }
        attachment.media_type = AttachmentMediaType::Png;
        attachment.file = None;
        assert_eq!(suggested_name(&attachment), "attachment.png");
    }

    #[test]
    fn replacement_remains_literal_even_if_downloads_has_uneditable_bytes() {
        let base = Directory::new(
            Path::new(OsStr::from_bytes(b"/client/Dow\xffnloads\n")).into(),
            false,
        )
        .unwrap();
        let existing = base.path().join("same.pdf");
        assert_eq!(replacement_text(&existing, Some(&base)), Some("same.pdf"));
        for name in [b"\xff.pdf".as_slice(), b"new\nline.pdf"] {
            let existing = base.path().join(OsStr::from_bytes(name));
            assert_eq!(replacement_text(&existing, Some(&base)), None);
        }
        assert_eq!(
            replacement_text(Path::new("/elsewhere/copy.pdf"), Some(&base)),
            Some("/elsewhere/copy.pdf")
        );
    }

    #[test]
    fn only_a_relative_filename_uses_the_downloads_base() {
        let base = Directory::new("/local/Downloads".into(), true).unwrap();
        for path in [
            "archive.tar.gz",
            "project/archive.tar.gz",
            "./archive.tar.gz",
        ] {
            let input = Path::new(path);
            let actual = relative_base(input, Some(&base)).unwrap().unwrap();
            assert_eq!(actual.join(input), base.path().join(input));
        }
        for path in [
            "../escape",
            "sub/../file",
            "sub/..",
            "sub/",
            "sub/.",
            ".",
            "",
            "/",
        ] {
            assert!(
                relative_base(Path::new(path), Some(&base)).is_err(),
                "{path:?}"
            );
        }
        assert!(
            relative_base(Path::new("/explicit/../override"), Some(&base))
                .unwrap()
                .is_none()
        );
        assert!(relative_base(Path::new("unanchored"), None).is_err());
    }

    #[test]
    fn prepare_creates_only_the_conventional_directory() {
        let home = tempfile::tempdir().unwrap();
        let downloads = home.path().join("Downloads");
        let base = Directory::new(downloads.clone(), true).unwrap();
        assert!(!downloads.exists());
        let base = base.create_base().unwrap();
        create_default(base).unwrap();
        create_default(base).unwrap();
        assert!(downloads.is_dir());
        assert!(create_default(&downloads.join("absent/never-created")).is_err());
        assert!(!downloads.join("absent").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_resolves_custom_xdg_downloads_once_without_a_shell() {
        const PROBE: &str = "BKPR_DOWNLOADS_FIXTURE_HOME";
        if let Some(home) = std::env::var_os(PROBE).map(PathBuf::from) {
            let configured = home.join("Téléchargements $(printf override)");
            initialize();
            let choice = directory().unwrap();
            assert_eq!(choice.path(), configured);
            assert!(choice.create_base().is_none());
            assert!(!configured.exists());

            let config =
                PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap()).join("user-dirs.dirs");
            fs::write(&config, "XDG_DOWNLOAD_DIR=\"/configured/elsewhere\"\n").unwrap();
            let absolute = system_directory().unwrap();
            assert_eq!(absolute.path(), Path::new("/configured/elsewhere"));
            assert!(absolute.create_base().is_none());
            fs::write(&config, "XDG_DOWNLOAD_DIR=\"$HOME/\"\n").unwrap();
            assert_eq!(directory().unwrap().path(), configured);
            let fallback = system_directory().unwrap();
            assert_eq!(fallback.path(), home.join("Downloads"));
            assert_eq!(fallback.create_base(), Some(fallback.path()));
            assert!(!fallback.path().exists());
            println!("{PROBE}");
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("xdg");
        fs::create_dir(&config).unwrap();
        fs::write(
            config.join("user-dirs.dirs"),
            "XDG_DOWNLOAD_DIR=\"$HOME/Téléchargements $(printf override)\"\n",
        )
        .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "download_paths::tests::linux_resolves_custom_xdg_downloads_once_without_a_shell",
                "--nocapture",
            ])
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", config)
            .env(PROBE, home.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains(PROBE),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
