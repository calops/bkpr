use crate::channel_files::{Source, SourceStamp, TransferClient, UploadMetadata, mime_from_name};
use anyhow::{Context, Result, ensure};
use bkpr_protocol::channels::{
    AttachmentId, ChannelId, MAX_ATTACHMENTS, MAX_FILE_ATTACHMENT_BYTES,
};
use std::{
    fs::File,
    io::{Seek, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio_util::sync::CancellationToken;
use url::Url;

/// A local selection has no channel storage identity until the user sends it.
#[derive(Clone)]
pub(super) struct DraftFile(Arc<Item>);

struct Item {
    source: Origin,
    name: String,
    mime: String,
    size: u64,
    key: String,
    attempted: AtomicBool,
    reselect: AtomicBool,
}

enum Origin {
    Selection(PathBuf, SourceStamp),
    Snapshot(Spool),
}

impl DraftFile {
    pub(super) fn select(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path).context("resolve selected client path")?;
        let stamp = SourceStamp::select(&path)?;
        let (name, mime) = file_label(&path)?;
        let size = stamp.len();
        Self::new(Origin::Selection(path, stamp), name, mime, size)
    }

    #[cfg(any(target_os = "macos", test))]
    fn snapshot_drop(path: &Path, cancel: &CancellationToken) -> Result<Self> {
        let (name, mime) = file_label(path)?;
        let mut source = Source::open(path)?;
        let mut spool = Spool::new()?;
        spool.reserve_bytes(source.len())?;
        source.snapshot_to(&mut spool.file, cancel)?;
        spool.finish(name, mime)
    }

    fn new(source: Origin, name: String, mime: String, size: u64) -> Result<Self> {
        ensure!(
            size <= MAX_FILE_ATTACHMENT_BYTES,
            "attachment exceeds the file size limit"
        );
        bkpr_protocol::channels::valid_file_metadata(&name, &mime)?;
        Ok(Self(Arc::new(Item {
            source,
            name,
            mime,
            size,
            key: uuid::Uuid::new_v4().to_string(),
            attempted: AtomicBool::new(false),
            reselect: AtomicBool::new(false),
        })))
    }

    pub(super) fn name(&self) -> &str {
        &self.0.name
    }

    /// Retained media type used for upload and presentation.
    pub(super) fn mime(&self) -> &str {
        &self.0.mime
    }

    pub(super) fn attachment_kind(&self) -> bkpr_protocol::channels::AttachmentKind {
        use bkpr_protocol::channels::AttachmentKind;
        if self
            .0
            .mime
            .split_once('/')
            .is_some_and(|(family, _)| family.eq_ignore_ascii_case("image"))
        {
            AttachmentKind::Image
        } else {
            AttachmentKind::File
        }
    }

    pub(super) fn caption(&self, slot: usize) -> String {
        let kind = match self.attachment_kind() {
            bkpr_protocol::channels::AttachmentKind::Image => "Image",
            bkpr_protocol::channels::AttachmentKind::File => "File",
        };
        format!("[{kind} {}]", slot + 1)
    }

    pub(super) fn size(&self) -> u64 {
        self.0.size
    }
    pub(super) fn needs_reselection(&self) -> bool {
        self.0.reselect.load(Ordering::Relaxed)
    }

    fn open_for_send(&self) -> Result<Source> {
        let item = &self.0;
        match &item.source {
            Origin::Selection(path, stamp) => Source::open_selected(path, stamp)
                .inspect_err(|_| item.reselect.store(true, Ordering::Relaxed))
                .context("selected file is unavailable or changed"),
            Origin::Snapshot(spool) => {
                let mut reader = spool.file.try_clone()?;
                reader.rewind()?;
                let source = Source::from_file(reader)?;
                ensure!(source.len() == item.size, "attachment snapshot changed");
                Ok(source)
            }
        }
    }

    pub(super) fn upload(
        &self,
        client: &TransferClient<'_>,
        channel: &ChannelId,
        cancel: &CancellationToken,
        progress: impl FnMut(u64),
    ) -> Result<AttachmentId> {
        let item = &self.0;
        let mut source = self.open_for_send()?;
        if item.attempted.load(Ordering::Relaxed)
            && let Some(ready) = client.status(channel, &item.key, cancel)?
        {
            return Ok(ready.id);
        }
        item.attempted.store(true, Ordering::Relaxed);
        let desc = client
            .upload(
                channel,
                &item.key,
                &mut source,
                UploadMetadata {
                    display_name: &item.name,
                    media_type: &item.mime,
                    alt_text: None,
                },
                cancel,
                progress,
            )
            .inspect_err(|_| {
                if let Origin::Selection(path, stamp) = &item.source
                    && SourceStamp::select(path).as_ref().ok() != Some(stamp)
                {
                    item.reselect.store(true, Ordering::Relaxed);
                }
            })?;
        Ok(desc.id)
    }
}

fn file_label(path: &Path) -> Result<(String, String)> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("file name is not UTF-8")?;
    Ok((name.to_owned(), mime_from_name(name).to_owned()))
}

/// Keep macOS file promises before Kitty can unlink them at OSC 72 completion.
pub(super) fn select_dropped_uris(
    bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<Vec<DraftFile>> {
    parse_uri_paths(bytes)?
        .iter()
        .map(|path| {
            ensure!(!cancel.is_cancelled(), "file drop canceled");
            #[cfg(target_os = "macos")]
            let file = DraftFile::snapshot_drop(path, cancel);
            #[cfg(not(target_os = "macos"))]
            let file = DraftFile::select(path);
            file
        })
        .collect()
}

/// Decode the complete offered URI list without touching the filesystem.
pub(super) fn parse_uri_paths(bytes: &[u8]) -> Result<Vec<PathBuf>> {
    let text = std::str::from_utf8(bytes).context("file list is not UTF-8")?;
    let mut paths = Vec::new();
    for line in text
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        ensure!(paths.len() < MAX_ATTACHMENTS, "too many files in one offer");
        ensure!(
            !line
                .chars()
                .any(|ch| ch.is_control() || ch == ' ' || ch == '\\'),
            "malformed file URI; use Attach instead"
        );
        ensure!(
            line.get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://")),
            "not a local file URI; use Attach instead"
        );
        let url = Url::parse(line).context("invalid file URI")?;
        ensure!(
            url.query().is_none() && url.fragment().is_none() && url.host().is_none(),
            "file URI does not identify a client-local file"
        );
        let path = url
            .to_file_path()
            .map_err(|()| anyhow::anyhow!("file URI is not a local path"))?;
        paths.push(path);
    }
    ensure!(!paths.is_empty(), "no files in the offered URI list");
    Ok(paths)
}

// One physical client can attach to many sessions; staged bytes must share one budget.
static SPOOL_USAGE: Mutex<(usize, u64)> = Mutex::new((0, 0));
const MAX_SPOOLS: usize = 128;
const MAX_SPOOL_BYTES: u64 = 2 * MAX_FILE_ATTACHMENT_BYTES;

/// Anonymous private snapshot. The writing worker and retained draft share its reservation.
pub(super) struct Spool {
    file: File,
    size: u64,
}

impl Spool {
    pub(super) fn new() -> Result<Self> {
        let file = tempfile::tempfile().context("create private attachment spool")?;
        let mut usage = SPOOL_USAGE.lock().unwrap();
        ensure!(
            usage.0 < MAX_SPOOLS,
            "too many staged attachment snapshots; remove an item"
        );
        usage.0 += 1;
        Ok(Self { file, size: 0 })
    }

    pub(super) fn write_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        self.reserve_bytes(chunk.len() as u64)?;
        self.file
            .write_all(chunk)
            .context("write private attachment spool")
    }

    fn reserve_bytes(&mut self, len: u64) -> Result<()> {
        ensure!(
            len <= MAX_FILE_ATTACHMENT_BYTES - self.size,
            "attachment exceeds 1 GiB"
        );
        let mut usage = SPOOL_USAGE.lock().unwrap();
        ensure!(
            len <= MAX_SPOOL_BYTES - usage.1,
            "attachment snapshot capacity reached; remove an item"
        );
        usage.1 += len;
        self.size += len;
        Ok(())
    }

    pub(super) fn finish(self, name: String, mime: String) -> Result<DraftFile> {
        let size = self.size;
        DraftFile::new(Origin::Snapshot(self), name, mime, size)
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let mut usage = SPOOL_USAGE.lock().unwrap();
        usage.0 -= 1;
        usage.1 -= self.size;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Read, os::unix::fs::PermissionsExt};

    #[test]
    fn promised_file_survives_terminal_cleanup_without_sending_the_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("promised file.txt");
        let bytes = b"terminal-issued promise\0bytes";
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let cancel = CancellationToken::new();
        let selected = DraftFile::snapshot_drop(&path, &cancel).unwrap();

        fs::remove_file(&path).unwrap();
        fs::write(&path, vec![b'x'; bytes.len()]).unwrap();
        assert_eq!(selected.name(), "promised file.txt");
        assert_eq!(selected.open_for_send().unwrap().len(), bytes.len() as u64);
        let Origin::Snapshot(spool) = &selected.0.source else {
            panic!("a promise must not retain the terminal's pathname");
        };
        assert_eq!(
            spool.file.metadata().unwrap().permissions().mode() & 0o111,
            0
        );
        let mut sent = Vec::new();
        (&spool.file).read_to_end(&mut sent).unwrap();
        assert_eq!(sent, bytes);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn steady_path_drop_requires_reselection_when_the_file_changes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("steady path.txt");
        fs::write(&path, b"before").unwrap();
        let uri = Url::from_file_path(&path).unwrap();
        let files =
            select_dropped_uris(uri.as_str().as_bytes(), &CancellationToken::new()).unwrap();

        fs::write(&path, b"after selection").unwrap();
        assert!(files[0].open_for_send().is_err());
        assert!(files[0].needs_reselection());
    }
}
