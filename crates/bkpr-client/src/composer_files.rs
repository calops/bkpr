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
    Clipboard(Spool),
}

impl DraftFile {
    pub(super) fn select(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path).context("resolve selected client path")?;
        let stamp = SourceStamp::select(&path)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("file name is not UTF-8")?
            .to_owned();
        let mime = mime_from_name(&name).to_owned();
        let size = stamp.len();
        Self::new(Origin::Selection(path, stamp), name, mime, size)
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
    pub(super) fn size(&self) -> u64 {
        self.0.size
    }
    pub(super) fn needs_reselection(&self) -> bool {
        self.0.reselect.load(Ordering::Relaxed)
    }

    pub(super) fn upload(
        &self,
        client: &TransferClient<'_>,
        channel: &ChannelId,
        cancel: &CancellationToken,
        progress: impl FnMut(u64),
    ) -> Result<AttachmentId> {
        let item = &self.0;
        let mut source = match &item.source {
            Origin::Selection(path, stamp) => Source::open_selected(path, stamp)
                .inspect_err(|_| item.reselect.store(true, Ordering::Relaxed))
                .context("selected file is unavailable or changed")?,
            Origin::Clipboard(spool) => {
                let mut reader = spool.file.try_clone()?;
                reader.rewind()?;
                Source::from_file(reader)?
            }
        };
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

/// Resolve only an explicitly offered URI list. Never parse ordinary pasted text here.
pub(super) fn select_uris(bytes: &[u8]) -> Result<Vec<DraftFile>> {
    let text = std::str::from_utf8(bytes).context("file list is not UTF-8")?;
    let mut files = Vec::new();
    for line in text
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        ensure!(files.len() < MAX_ATTACHMENTS, "too many files in one offer");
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
        files.push(DraftFile::select(&path)?);
    }
    ensure!(!files.is_empty(), "no files in the offered URI list");
    Ok(files)
}

// One physical client can attach to many sessions; staged bytes must share one budget.
static SPOOL_USAGE: Mutex<(usize, u64)> = Mutex::new((0, 0));
const MAX_SPOOLS: usize = 128;
const MAX_SPOOL_BYTES: u64 = 2 * MAX_FILE_ATTACHMENT_BYTES;

/// Anonymous private clipboard snapshot. The writing worker and retained draft share its reservation.
pub(super) struct Spool {
    file: File,
    size: u64,
}

impl Spool {
    pub(super) fn new() -> Result<Self> {
        let file = tempfile::tempfile().context("create private clipboard spool")?;
        let mut usage = SPOOL_USAGE.lock().unwrap();
        ensure!(
            usage.0 < MAX_SPOOLS,
            "too many staged clipboard attachments; remove an item"
        );
        usage.0 += 1;
        Ok(Self { file, size: 0 })
    }

    pub(super) fn write_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        let len = chunk.len() as u64;
        ensure!(
            len <= MAX_FILE_ATTACHMENT_BYTES - self.size,
            "clipboard attachment exceeds 1 GiB"
        );
        {
            let mut usage = SPOOL_USAGE.lock().unwrap();
            ensure!(
                len <= MAX_SPOOL_BYTES - usage.1,
                "clipboard staging capacity reached; remove an item"
            );
            usage.1 += len;
            self.size += len;
        }
        self.file
            .write_all(chunk)
            .context("write private clipboard spool")
    }

    pub(super) fn finish(self, name: String, mime: String) -> Result<DraftFile> {
        let size = self.size;
        DraftFile::new(Origin::Clipboard(self), name, mime, size)
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let mut usage = SPOOL_USAGE.lock().unwrap();
        usage.0 -= 1;
        usage.1 -= self.size;
    }
}
