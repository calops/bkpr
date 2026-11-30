use super::{App, Background, chat::DraftTarget, composer_files, jobs};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    ClipboardOperation, KeyAction, KeyEvent, MAX_INPUT_BYTES, channels::MAX_FILE_ATTACHMENT_BYTES,
};
use bkpr_tui_framework::{
    ClipboardReadReply, PasteOffer, begin_clipboard, clipboard_read_reply, paste_offer_packet,
};
use std::{
    io::Write,
    sync::mpsc::{self, Receiver, SyncSender, TrySendError},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const LIST_TIMEOUT: Duration = Duration::from_secs(4);
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_READ_TIME: Duration = Duration::from_secs(60 * 60);
const SPOOL_QUEUE_CHUNKS: usize = 128;
const STAGE_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_PREFIX: &str = "composer_paste_";
pub(super) const JOB_PREFIX: &str = "composer-paste:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    FileUris,
    GnomeFileUris,
    Text,
    Binary,
}

impl Format {
    fn limit(self) -> usize {
        match self {
            Self::FileUris | Self::GnomeFileUris => 64 * 1024,
            Self::Text => MAX_INPUT_BYTES,
            Self::Binary => MAX_FILE_ATTACHMENT_BYTES as usize,
        }
    }

    fn choose(mimes: &mut Vec<String>) -> Option<(Self, String)> {
        let (index, (format, _)) = mimes
            .iter()
            .enumerate()
            .filter_map(|(index, mime)| {
                let preference = if mime == "text/uri-list" {
                    (Self::FileUris, 0)
                } else if matches!(
                    mime.as_str(),
                    "x-special/gnome-copied-files" | "application/x-gnome-copied-files"
                ) {
                    (Self::GnomeFileUris, 1)
                } else if mime == "image/png" {
                    (Self::Binary, 2)
                } else if mime == "text/plain" {
                    (Self::Text, 3)
                } else if mime.eq_ignore_ascii_case("text/plain;charset=utf-8")
                    || mime == "UTF8_STRING"
                {
                    (Self::Text, 4)
                } else if binary_mime(mime) {
                    (Self::Binary, 5)
                } else {
                    return None;
                };
                Some((index, preference))
            })
            .min_by_key(|(_, (_, rank))| *rank)?;
        Some((format, mimes.swap_remove(index)))
    }
}

fn binary_mime(mime: &str) -> bool {
    // File-manager markers and portal handles are metadata, never file bytes.
    if matches!(
        mime,
        "application/x-kde-cutselection"
            | "application/x-kde-urilist"
            | "application/x-kde4-urilist"
            | "application/x-qiconlist"
            | "application/vnd.portal.filetransfer"
            | "application/vnd.portal.files"
    ) {
        return false;
    }
    let Some((kind, subtype)) = mime.split_once('/') else {
        return false;
    };
    !subtype.is_empty()
        && subtype
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte))
        && matches!(
            kind,
            "application" | "image" | "audio" | "video" | "font" | "model"
        )
}

pub(super) fn owns_request(id: &str) -> bool {
    id.split_once('_')
        .is_some_and(|(_, suffix)| suffix.starts_with(REQUEST_PREFIX))
}

pub(super) struct Capture {
    target: DraftTarget,
    deadline: Instant,
    phase: Phase,
    cancel: CancellationToken,
}

enum Phase {
    Listing(Option<PasteOffer>),
    Reading(Read),
    Staging(String),
}

struct Read {
    id: String,
    hard_deadline: Instant,
    format: Format,
    mime: String,
    started: bool,
    bytes: Vec<u8>,
    spool: Option<Spool>,
}

struct Spool {
    key: String,
    sender: SyncSender<SpoolChunk>,
    total_bytes: usize,
}

enum SpoolChunk {
    Data(Vec<u8>),
    Done,
}

impl Spool {
    fn send(&self, chunk: SpoolChunk) -> Result<()> {
        match self.sender.try_send(chunk) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => bail!("clipboard spool fell behind; use Attach files"),
            Err(TrySendError::Disconnected(_)) => bail!("clipboard spool is no longer available"),
        }
    }
}

enum ReadProgress {
    Unrelated,
    More,
    Done,
}

impl Read {
    fn packet(&mut self, packet: &[u8]) -> Result<ReadProgress> {
        match clipboard_read_reply(packet, &self.id)? {
            None => Ok(ReadProgress::Unrelated),
            Some(ClipboardReadReply::Started) if !self.started => {
                self.started = true;
                Ok(ReadProgress::More)
            }
            Some(ClipboardReadReply::Data(data)) if self.started => {
                if let Some(spool) = &mut self.spool {
                    let mut chunk = Vec::new();
                    data.append(
                        &self.mime,
                        &mut chunk,
                        self.format.limit() - spool.total_bytes,
                    )?;
                    ensure!(!chunk.is_empty(), "empty clipboard DATA packet");
                    spool.total_bytes += chunk.len();
                    spool.send(SpoolChunk::Data(chunk))?;
                } else {
                    let before = self.bytes.len();
                    data.append(&self.mime, &mut self.bytes, self.format.limit())?;
                    ensure!(self.bytes.len() > before, "empty clipboard DATA packet");
                }
                Ok(ReadProgress::More)
            }
            Some(ClipboardReadReply::Done) if self.started => Ok(ReadProgress::Done),
            Some(ClipboardReadReply::Rejected) => bail!("terminal did not grant the paste read"),
            _ => bail!("clipboard response arrived out of order"),
        }
    }
}

impl Capture {
    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(super) fn wire_active(&self) -> bool {
        !matches!(self.phase, Phase::Staging(_))
    }

    fn owns_job(&self, key: &str) -> bool {
        match &self.phase {
            Phase::Listing(_) => false,
            Phase::Reading(read) => read.spool.as_ref().is_some_and(|spool| spool.key == key),
            Phase::Staging(pending) => pending == key,
        }
    }
}

impl App {
    fn composer_paste_focused(&self) -> bool {
        !self.backgrounded
            && !self.state.sidebar.active
            && !self.state.prefix
            && self.state.form.is_none()
            && self.sidebar_menu.is_none()
            && !self.picker_open()
            && !self.chat.dialog_open()
            && !self.search_open()
            && !self.resize_capturing()
            && !self.diagnostic_active()
            && self.image_viewer.is_none()
            && self.role_prompt().is_none()
            && !self.clipboard_prompt_open()
            && self.chat.visible()
    }

    pub(super) fn composer_paste_mode(&self) -> bool {
        self.composer_paste_focused() && self.chat.can_target_draft(self.options.read_only)
    }

    pub(super) fn composer_paste_start(&mut self, response: &[u8], wire_busy: bool) {
        if !self.composer_paste_focused()
            || self.options.clipboard_policy == "deny"
            || self.options.read_only
        {
            return;
        }
        if wire_busy || self.composer_paste.is_some() {
            self.notify("Clipboard exchange busy; finish or cancel the current paste".into());
            return;
        }
        let Some(target) = self.chat.draft_target(self.options.read_only) else {
            return;
        };
        let mut offer = None;
        if let Err(error) = paste_offer_packet(&mut offer, response) {
            self.chat
                .draft_failure(&target, format!("Clipboard offer rejected: {error}"));
            return;
        }
        if offer.is_none() {
            return;
        }
        if !self.chat.begin_stage(&target) {
            self.notify("Another attachment operation is active in this draft".into());
            return;
        }
        // Pin the draft from the opening offer, before MIME selection.
        self.composer_paste = Some(Capture {
            target,
            deadline: Instant::now() + LIST_TIMEOUT,
            phase: Phase::Listing(offer),
            cancel: CancellationToken::new(),
        });
    }

    pub(super) fn composer_paste_offer(
        &mut self,
        password: &str,
        response: &[u8],
        out: &mut impl Write,
    ) {
        self.expire_composer_paste(Instant::now());
        let Some(capture) = &mut self.composer_paste else {
            return;
        };
        let Phase::Listing(offer) = &mut capture.phase else {
            return;
        };
        if offer
            .as_ref()
            .is_none_or(|offer| offer.password != password)
        {
            return;
        }
        let mut consent = match paste_offer_packet(offer, response) {
            Ok(Some(consent)) => consent,
            Ok(None) if offer.is_some() => return,
            Ok(None) => {
                self.cancel_composer_paste(Some("Clipboard has no supported paste content"));
                return;
            }
            Err(error) => {
                self.cancel_composer_paste(Some(&format!("Clipboard offer rejected: {error}")));
                return;
            }
        };
        let ClipboardOperation::Read { mimes, .. } = &mut consent.request.operation else {
            unreachable!("paste offers only authorize reads");
        };
        let Some((format, mime)) = Format::choose(mimes) else {
            self.cancel_composer_paste(Some("Clipboard format unsupported; use Attach files"));
            return;
        };
        mimes.clear();
        mimes.push(mime.clone());
        consent.id = format!(
            "a{}g{}_{}{}",
            self.namespace.0, self.namespace.1, REQUEST_PREFIX, consent.id
        );
        let spool = if format == Format::Binary {
            let key = format!("{JOB_PREFIX}{}", consent.id);
            let (sender, receiver) = mpsc::sync_channel(SPOOL_QUEUE_CHUNKS);
            let cancel = capture.cancel.clone();
            let mime = mime.clone();
            if let Err(error) = self.jobs.submit(key.clone(), move || {
                spool_file(mime, receiver, &cancel).map(Background::ComposerPaste)
            }) {
                self.cancel_composer_paste(Some(&format!(
                    "Couldn't queue clipboard files: {error}"
                )));
                return;
            }
            Some(Spool {
                key,
                sender,
                total_bytes: 0,
            })
        } else {
            None
        };
        let error = match begin_clipboard(out, &mut consent) {
            Ok(None) => None,
            Ok(Some(_)) => {
                Some("Terminal cannot read this clipboard offer; use Attach files".into())
            }
            Err(error) => Some(format!("Clipboard read was not confirmed: {error}")),
        };
        if let Some(error) = error {
            self.cancel_composer_paste(Some(&error));
            return;
        }
        let now = Instant::now();
        capture.deadline = now + READ_IDLE_TIMEOUT;
        capture.phase = Phase::Reading(Read {
            id: consent.id,
            hard_deadline: now + MAX_READ_TIME,
            format,
            mime,
            started: false,
            bytes: Vec::new(),
            spool,
        });
    }

    pub(super) fn composer_paste_read(&mut self, response: &[u8]) {
        let now = Instant::now();
        self.expire_composer_paste(now);
        let Some(capture) = &mut self.composer_paste else {
            return;
        };
        let Phase::Reading(read) = &mut capture.phase else {
            return;
        };
        match read.packet(response) {
            Ok(ReadProgress::Unrelated) => return,
            Ok(ReadProgress::More) => {
                capture.deadline = (now + READ_IDLE_TIMEOUT).min(read.hard_deadline);
                return;
            }
            Ok(ReadProgress::Done) => {}
            Err(error) => {
                self.cancel_composer_paste(Some(&format!("Clipboard paste failed: {error}")));
                return;
            }
        }
        if let Some(spool) = read.spool.take() {
            if spool.total_bytes == 0 {
                self.cancel_composer_paste(Some("Clipboard returned no file data"));
            } else if let Err(error) = spool.send(SpoolChunk::Done) {
                self.cancel_composer_paste(Some(&format!("Clipboard paste failed: {error}")));
            } else {
                capture.deadline = now + STAGE_TIMEOUT;
                capture.phase = Phase::Staging(spool.key);
            }
            return;
        }
        if read.format == Format::Text {
            self.chat
                .paste_target_text(&capture.target, &String::from_utf8_lossy(&read.bytes));
            self.cancel_composer_paste(None);
            return;
        }
        if read.bytes.is_empty() {
            self.cancel_composer_paste(Some("Clipboard returned no file data"));
            return;
        }
        let key = format!("{JOB_PREFIX}{}", read.id);
        let bytes = std::mem::take(&mut read.bytes);
        let format = read.format;
        let cancel = capture.cancel.clone();
        match self.jobs.submit(key.clone(), move || {
            ensure!(!cancel.is_cancelled(), "clipboard paste canceled");
            composer_files::select_uris(file_uris(format, &bytes)?).map(Background::ComposerPaste)
        }) {
            Ok(()) => {
                capture.deadline = now + STAGE_TIMEOUT;
                capture.phase = Phase::Staging(key);
            }
            Err(error) => {
                self.cancel_composer_paste(Some(&format!(
                    "Couldn't queue clipboard files: {error}"
                )));
            }
        }
    }

    pub(super) fn complete_composer_paste(&mut self, completion: jobs::Completion<Background>) {
        self.expire_composer_paste(Instant::now());
        if !self
            .composer_paste
            .as_ref()
            .is_some_and(|capture| capture.owns_job(&completion.key))
        {
            return;
        }
        let capture = self.composer_paste.take().unwrap();
        let done = matches!(capture.phase, Phase::Staging(_));
        capture.cancel.cancel();
        let result = completion.result.and_then(|result| match result {
            Background::ComposerPaste(files) if done => self
                .chat
                .stage_files(&capture.target, files)
                .map_err(anyhow::Error::msg),
            _ => bail!("clipboard job completed before the read was done"),
        });
        self.chat.end_stage(&capture.target);
        if let Err(error) = result {
            self.chat.draft_failure(
                &capture.target,
                bkpr_tui_framework::safe_text(&format!(
                    "Couldn't stage clipboard files: {error:#}"
                )),
            );
        }
    }

    pub(super) fn expire_composer_paste(&mut self, now: Instant) {
        if self
            .composer_paste
            .as_ref()
            .is_some_and(|capture| now >= capture.deadline)
        {
            self.cancel_composer_paste(Some("Clipboard paste timed out"));
        }
    }

    pub(super) fn cancel_composer_paste(&mut self, reason: Option<&str>) {
        if let Some(capture) = self.composer_paste.take() {
            capture.cancel.cancel();
            self.chat.end_stage(&capture.target);
            if let Some(reason) = reason {
                self.chat.draft_failure(&capture.target, reason.into());
            }
        }
    }

    pub(super) fn composer_paste_key(&mut self, event: &KeyEvent) -> bool {
        if event.action != KeyAction::Press || !self.composer_paste_focused() {
            return false;
        }
        if event.key == "Escape"
            && event.modifiers == 0
            && let Some(capture) = &self.composer_paste
            && self
                .chat
                .is_current_draft_target(&capture.target, self.options.read_only)
        {
            self.cancel_composer_paste(None);
            return true;
        }
        if event.key == "KeyV" && event.modifiers == 3 {
            if self.options.clipboard_policy == "deny" {
                self.notify("Clipboard access is disabled; use Attach files".into());
            } else if self.enhanced_supported == Some(false) {
                self.notify("Terminal does not support rich paste; use Attach files".into());
            } else if self.enhanced_supported.is_none() {
                self.notify("Rich paste support not confirmed; use Attach files".into());
            } else {
                return false;
            }
            return true;
        }
        false
    }
}

fn file_uris(format: Format, bytes: &[u8]) -> Result<&[u8]> {
    if format != Format::GnomeFileUris {
        return Ok(bytes);
    }
    // A GNOME offer begins with its operation, which must not name a move.
    bytes
        .strip_prefix(b"copy\n")
        .or_else(|| bytes.strip_prefix(b"copy\r\n"))
        .context("Clipboard file list was not copied; use Copy or Attach files")
}

fn spool_file(
    mime: String,
    receiver: Receiver<SpoolChunk>,
    cancel: &CancellationToken,
) -> Result<Vec<composer_files::DraftFile>> {
    ensure!(!cancel.is_cancelled(), "clipboard paste canceled");
    let mut spool = composer_files::Spool::new()?;
    loop {
        let chunk = receiver.recv().context("clipboard paste canceled")?;
        ensure!(!cancel.is_cancelled(), "clipboard paste canceled");
        match chunk {
            SpoolChunk::Data(bytes) => spool.write_chunk(&bytes)?,
            SpoolChunk::Done => break,
        }
    }
    let name = match mime.as_str() {
        "image/png" => "clipboard.png",
        "image/jpeg" => "clipboard.jpg",
        "image/gif" => "clipboard.gif",
        "image/webp" => "clipboard.webp",
        "application/pdf" => "clipboard.pdf",
        "application/zip" => "clipboard.zip",
        _ => "clipboard.bin",
    };
    Ok(vec![spool.finish(name.into(), mime)?])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_format_is_selected_without_reinterpreting_plain_text() {
        let selected = |offered: &[&str]| {
            Format::choose(&mut offered.iter().map(|mime| mime.to_string()).collect())
        };
        assert_eq!(
            selected(&["image/png", "text/plain", "text/uri-list"]),
            Some((Format::FileUris, "text/uri-list".into()))
        );
        assert_eq!(
            selected(&["application/octet-stream", "text/plain"]),
            Some((Format::Text, "text/plain".into()))
        );
        assert_eq!(
            selected(&["application/pdf"]),
            Some((Format::Binary, "application/pdf".into()))
        );
        assert_eq!(
            selected(&["text/plain", "x-special/gnome-copied-files"]),
            Some((Format::GnomeFileUris, "x-special/gnome-copied-files".into()))
        );
        assert_eq!(
            selected(&["image/png", "application/x-gnome-copied-files"]),
            Some((
                Format::GnomeFileUris,
                "application/x-gnome-copied-files".into()
            ))
        );
        assert_eq!(
            selected(&["application/x-gnome-copied-files", "text/uri-list"]),
            Some((Format::FileUris, "text/uri-list".into()))
        );
        assert_eq!(
            selected(&[
                "text/html",
                "TARGETS",
                "application/x-kde-cutselection",
                "application/x-kde4-urilist",
                "application/vnd.portal.filetransfer",
                "application/vnd.portal.files",
            ]),
            None
        );
    }

    #[test]
    fn explicit_gnome_lists_strip_copy_header_without_changing_uris() {
        let payload = b"file:///tmp/one%20file\nfile:///tmp/caf%C3%A9";
        let mut copied = b"copy\n".to_vec();
        copied.extend(payload);
        assert_eq!(file_uris(Format::GnomeFileUris, &copied).unwrap(), payload);
        assert_eq!(file_uris(Format::FileUris, payload).unwrap(), payload);
        assert!(file_uris(Format::GnomeFileUris, b"cut\nfile:///tmp/one").is_err());
        assert!(file_uris(Format::GnomeFileUris, payload).is_err());
    }

    #[test]
    fn clipboard_spool_requires_a_complete_read_and_bounds_queue_admission() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut read = Read {
            id: "id".into(),
            format: Format::Binary,
            mime: "application/octet-stream".into(),
            hard_deadline: Instant::now(),
            started: false,
            bytes: Vec::new(),
            spool: Some(Spool {
                key: "job".into(),
                sender,
                total_bytes: 0,
            }),
        };
        let frame =
            b"5522;type=read:status=DATA:id=id:mime=YXBwbGljYXRpb24vb2N0ZXQtc3RyZWFt;AAECAw==";
        assert!(read.packet(frame).is_err());
        assert!(matches!(
            read.packet(b"5522;type=read:status=OK:id=other").unwrap(),
            ReadProgress::Unrelated
        ));
        assert!(matches!(
            read.packet(b"5522;type=read:status=OK:id=id").unwrap(),
            ReadProgress::More
        ));
        assert!(matches!(read.packet(frame).unwrap(), ReadProgress::More));
        assert!(read.packet(frame).is_err());
        assert!(
            matches!(receiver.try_recv().unwrap(), SpoolChunk::Data(bytes) if bytes == [0, 1, 2, 3])
        );
        drop(read);
        assert!(
            spool_file(
                "application/octet-stream".into(),
                receiver,
                &CancellationToken::new()
            )
            .is_err()
        );
    }
}
