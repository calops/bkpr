use super::{
    App, Background,
    chat::{ComposerEdit, DraftTarget},
    chat_draft::PasteCheckpoint,
    composer_files, jobs,
};
use crate::keyguide::{self, Action, ChatAction, Context as KeyContext};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::{
    ClipboardOperation, KeyAction, KeyEvent, MAX_INPUT_BYTES, channels::MAX_FILE_ATTACHMENT_BYTES,
};
use bkpr_tui_framework::{
    ClipboardReadReply, PasteOffer, begin_clipboard, clipboard_read_reply, paste_offer_packet,
};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const LIST_TIMEOUT: Duration = Duration::from_secs(4);
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_READ_TIME: Duration = Duration::from_secs(60 * 60);
const SPOOL_QUEUE_CHUNKS: usize = 128;
const STAGE_TIMEOUT: Duration = Duration::from_secs(15);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_SUFFIX_EDITS: usize = 1024;
const LOST_SUFFIX: &str = "Draft changed; input queued after clipboard paste was not applied";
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
                    (Self::FileUris, 1)
                } else if matches!(
                    mime.as_str(),
                    "x-special/gnome-copied-files" | "application/x-gnome-copied-files"
                ) {
                    (Self::GnomeFileUris, 0)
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
    suffix: Vec<ComposerEdit<'static>>,
    suffix_bytes: usize,
    checkpoint: Option<PasteCheckpoint>,
    visible_edits: usize,
}

enum Phase {
    Listing(Option<PasteOffer>),
    Reading(Read),
    Staging(String),
    Confirming { painted: bool },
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
        matches!(self.phase, Phase::Listing(_) | Phase::Reading(_))
    }

    fn awaits_text(&self) -> bool {
        matches!(
            &self.phase,
            Phase::Reading(Read {
                format: Format::Text,
                ..
            })
        )
    }

    fn edits_waiting(&self) -> bool {
        self.awaits_text() || !self.suffix.is_empty()
    }

    fn orders_edits(&self) -> bool {
        self.awaits_text() || matches!(self.phase, Phase::Listing(_))
    }

    fn can_defer(&self, bytes: usize) -> bool {
        self.suffix.len() < MAX_SUFFIX_EDITS && bytes <= MAX_INPUT_BYTES - self.suffix_bytes
    }

    fn defer(&mut self, edit: ComposerEdit<'_>) {
        self.suffix_bytes += edit.byte_len();
        self.suffix.push(edit.into_owned());
    }

    fn owns_job(&self, key: &str) -> bool {
        match &self.phase {
            Phase::Listing(_) | Phase::Confirming { .. } => false,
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
            && self.chat_active()
            && !self.chat.card_focused()
            && !self.chat.questions_focused()
    }

    pub(super) fn composer_paste_mode(&self) -> bool {
        self.composer_paste_focused() && self.chat.can_target_draft(self.options.read_only)
    }

    pub(super) fn cancel_paste_for_card_input(&mut self) {
        if self.composer_paste.is_some()
            && (self.chat.card_focused() || self.chat.questions_focused())
        {
            // Settle already accepted typing in this input turn; no subsequent
            // clipboard reply or spool result may change the draft.
            self.cancel_composer_paste(None);
        }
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
            suffix: Vec::new(),
            suffix_bytes: 0,
            checkpoint: None,
            visible_edits: 0,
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
        if format != Format::Text {
            // The listing's type-ahead is already visible. A file comes in
            // independently at the tracked anchor, so no edit needs replay.
            capture.checkpoint = None;
            capture.visible_edits = 0;
            capture.suffix_bytes = 0;
            capture.suffix.clear();
            if !self.chat.draft_has_file_slot(&capture.target) {
                self.cancel_composer_paste(Some(
                    "This draft is full; remove an attachment before pasting files",
                ));
                return;
            }
        }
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
            let bytes = std::mem::take(&mut read.bytes);
            match clipboard_text(&bytes) {
                Ok("") => self.cancel_composer_paste(None),
                Ok(text) => {
                    let capture = self.composer_paste.take().unwrap();
                    let accepted = self.chat.finish_composer_text(
                        &capture.target,
                        capture.checkpoint,
                        text,
                        &capture.suffix,
                    );
                    capture.cancel.cancel();
                    self.chat.end_stage(&capture.target);
                    if !accepted {
                        self.notify(
                            "The original draft is no longer writable; text was not pasted".into(),
                        );
                        if capture.visible_edits < capture.suffix.len() {
                            self.notify(LOST_SUFFIX.into());
                        }
                    }
                }
                Err(reason) => self.cancel_composer_paste(Some(reason)),
            }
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
            prepare_file_paths(file_uris(format, &bytes)?, physical_terminal_local, &cancel)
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
        if let Ok(Background::ComposerPastePaths(paths)) = completion.result {
            if !self.composer_paste_mode()
                || !self.composer_paste.as_ref().is_some_and(|capture| {
                    self.chat
                        .is_current_draft_target(&capture.target, self.options.read_only)
                })
            {
                self.cancel_composer_paste(Some(
                    "Terminal locality was not verified; paste files again in this draft to confirm",
                ));
                return;
            }
            self.begin_modal();
            self.state
                .open(super::FormKind::ConfirmClipboardPaths(paths), String::new());
            let capture = self.composer_paste.as_mut().unwrap();
            capture.phase = Phase::Confirming { painted: false };
            capture.deadline = Instant::now() + CONFIRM_TIMEOUT;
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

    pub(super) fn composer_paths_presented(&mut self, painted: bool) {
        if let Some(capture) = &mut self.composer_paste
            && let Phase::Confirming { painted: visible } = &mut capture.phase
        {
            *visible = painted;
        }
    }

    pub(super) fn confirm_composer_paths(&mut self, paths: Arc<[(PathBuf, String)]>) {
        self.expire_composer_paste(Instant::now());
        let Some(capture) = &mut self.composer_paste else {
            return;
        };
        if !matches!(capture.phase, Phase::Confirming { painted: true }) {
            return;
        }
        if self.backgrounded
            || self.options.clipboard_policy == "deny"
            || !self
                .chat
                .is_current_draft_target(&capture.target, self.options.read_only)
            || !self.chat.draft_has_file_slot(&capture.target)
        {
            self.cancel_composer_paste(Some(
                "The original draft is no longer available for these files",
            ));
            return;
        }
        let key = format!("{JOB_PREFIX}{}", uuid::Uuid::new_v4());
        let cancel = capture.cancel.clone();
        match self.jobs.submit(key.clone(), move || {
            select_paths(paths.iter().map(|(path, _)| path.as_path()), &cancel)
        }) {
            Ok(()) => {
                capture.phase = Phase::Staging(key);
                capture.deadline = Instant::now() + STAGE_TIMEOUT;
                self.cancel_modal();
            }
            Err(error) => {
                self.cancel_composer_paste(Some(&format!(
                    "Couldn't queue clipboard files: {error}"
                )));
            }
        }
    }

    pub(super) fn cancel_composer_path_confirmation(&mut self) {
        if self
            .composer_paste
            .as_ref()
            .is_some_and(|capture| matches!(capture.phase, Phase::Confirming { .. }))
        {
            self.cancel_composer_paste(None);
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
            if matches!(capture.phase, Phase::Confirming { .. })
                && matches!(
                    self.state.form.as_ref().map(|form| &form.kind),
                    Some(super::FormKind::ConfirmClipboardPaths(_))
                )
            {
                if self.backgrounded {
                    self.state.cancel();
                    self.overlays.remove("ui:modal");
                } else {
                    self.cancel_modal();
                }
            }
            if !self
                .chat
                .apply_composer_edits(&capture.target, &capture.suffix[capture.visible_edits..])
            {
                self.notify(LOST_SUFFIX.into());
            }
            capture.cancel.cancel();
            self.chat.end_stage(&capture.target);
            if let Some(reason) = reason {
                self.chat.draft_failure(&capture.target, reason.into());
            }
        }
    }

    /// Defer a composer wheel movement behind the pending paste suffix.
    pub(super) fn composer_paste_wheel(
        &mut self,
        event: &termwiz::input::MouseEvent,
        button: bkpr_protocol::MouseButton,
    ) -> bool {
        if !self
            .current_composer_capture()
            .is_some_and(Capture::orders_edits)
        {
            return false;
        }
        self.chat
            .composer_scroll_edit(event.x, event.y, button, self.options.read_only)
            .is_some_and(|edit| self.order_composer_edit(edit).is_none())
    }

    pub(super) fn composer_paste_remove_file(&mut self) -> bool {
        self.chat
            .released_file_edit(self.options.read_only)
            .is_some_and(|edit| self.order_composer_edit(edit).is_none())
    }

    pub(super) fn composer_paste_complete_mention(&mut self, x: u16, y: u16) -> bool {
        if !self
            .current_composer_capture()
            .is_some_and(Capture::orders_edits)
        {
            return false;
        }
        self.chat
            .composer_completion_at(x, y, self.options.read_only)
            .is_some_and(|edit| self.order_composer_edit(edit).is_none())
    }

    pub(super) fn composer_paste_key(&mut self, event: &KeyEvent) -> bool {
        if event.action == KeyAction::Release || !self.composer_paste_focused() {
            return false;
        }
        if event.action == KeyAction::Press
            && event.key == "Escape"
            && event.modifiers == 0
            && let Some(capture) = &self.composer_paste
            && self
                .chat
                .is_current_draft_target(&capture.target, self.options.read_only)
        {
            self.cancel_composer_paste(None);
            return true;
        }
        if event.action == KeyAction::Press && event.key == "KeyV" && event.modifiers == 3 {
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
        let Some(capture) = self.current_composer_capture() else {
            return false;
        };
        let context = self.chat.context();
        let action = keyguide::lookup(context, event);
        if capture.edits_waiting()
            && context == KeyContext::Chat
            && action == Some(Action::Chat(ChatAction::Send))
        {
            self.notify("Finish or cancel the pending paste before sending".into());
            return true;
        }
        if !capture.orders_edits() {
            return false;
        }
        let Some(edit) = self.chat.composer_input_edit(event, self.options.read_only) else {
            return false;
        };
        self.order_composer_edit(edit).is_none()
    }

    fn current_composer_capture(&self) -> Option<&Capture> {
        self.composer_paste.as_ref().filter(|capture| {
            self.chat
                .is_current_draft_target(&capture.target, self.options.read_only)
        })
    }

    pub(super) fn composer_edits_waiting(&self) -> bool {
        self.current_composer_capture()
            .is_some_and(Capture::edits_waiting)
    }

    fn order_composer_edit<'a>(&mut self, edit: ComposerEdit<'a>) -> Option<ComposerEdit<'a>> {
        let Some(capture) = self.composer_paste.as_mut().filter(|capture| {
            capture.orders_edits()
                && if matches!(edit, ComposerEdit::Paste(_)) {
                    self.chat.accepts_draft_paste(self.options.read_only)
                        && self.chat.owns_current_draft(&capture.target)
                } else {
                    self.chat
                        .is_current_draft_target(&capture.target, self.options.read_only)
                }
        }) else {
            return Some(edit);
        };
        if !capture.can_defer(edit.byte_len()) {
            let target = capture.target.clone();
            self.cancel_composer_paste(None);
            self.notify("Clipboard paste canceled to keep typing responsive".into());
            if !self
                .chat
                .apply_composer_edits(&target, std::slice::from_ref(&edit))
            {
                self.notify(LOST_SUFFIX.into());
            }
            return None;
        }
        let listing = matches!(capture.phase, Phase::Listing(_));
        if listing || matches!(edit, ComposerEdit::FocusCompletion(_)) {
            // Listing paints type-ahead. Known text defers content edits, but
            // picker navigation still paints and replays its exact identity.
            if listing && capture.checkpoint.is_none() {
                capture.checkpoint = self.chat.checkpoint_composer_paste(&capture.target);
            }
            if !self
                .chat
                .apply_composer_edits(&capture.target, std::slice::from_ref(&edit))
            {
                return Some(edit);
            }
            capture.visible_edits += usize::from(listing);
        }
        capture.defer(edit);
        None
    }

    pub(super) fn bracketed_paste(&mut self, text: String) -> Result<()> {
        // Match the routes that precede chat in App::paste. Within chat, a
        // literal paste can still reach the draft while Invite owns the keys.
        if self.composer_paste.is_some()
            && self.image_viewer.is_none()
            && self.diagnostic_view.is_none()
            && !self.consent_prompt_open()
            && !self.state.prefix
            && !self.picker_open()
            && self.state.form.is_none()
            && !self.state.sidebar.active
        {
            let Some(ComposerEdit::Paste(text)) =
                self.order_composer_edit(ComposerEdit::Paste(text.into()))
            else {
                return Ok(());
            };
            self.paste(text.into_owned())
        } else {
            self.paste(text)
        }
    }
}

fn clipboard_text(bytes: &[u8]) -> Result<&str, &'static str> {
    std::str::from_utf8(bytes)
        .map_err(|_| "Clipboard text is not valid UTF-8; copy it again as UTF-8 text")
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

fn prepare_file_paths(
    bytes: &[u8],
    terminal_local: impl FnOnce() -> bool,
    cancel: &CancellationToken,
) -> Result<Background> {
    let paths = composer_files::parse_uri_paths(bytes)?;
    if terminal_local() {
        return select_paths(paths.iter().map(PathBuf::as_path), cancel);
    }
    let paths = paths
        .into_iter()
        .map(|path| {
            let label = format!(
                "{:?}",
                path.to_str()
                    .context("Clipboard path is not UTF-8; use Attach files")?
            );
            Ok((path, label))
        })
        .collect::<Result<Arc<[_]>>>()?;
    Ok(Background::ComposerPastePaths(paths))
}

fn select_paths<'a>(
    paths: impl Iterator<Item = &'a Path>,
    cancel: &CancellationToken,
) -> Result<Background> {
    paths
        .map(|path| {
            ensure!(!cancel.is_cancelled(), "clipboard paste canceled");
            composer_files::DraftFile::select(path)
        })
        .collect::<Result<Vec<_>>>()
        .map(Background::ComposerPaste)
}

fn physical_terminal_local() -> bool {
    // The physical tty is fixed for this frontend process, independent of
    // which local or remote daemon attachment is selected.
    static LOCAL: LazyLock<bool> = LazyLock::new(|| {
        #[cfg(target_os = "linux")]
        {
            direct_local_kitty().is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    });
    *LOCAL
}

#[cfg(target_os = "linux")]
fn direct_local_kitty() -> Option<()> {
    use nix::{sys::termios::tcgetsid, unistd::getsid};
    let advertised: libc::pid_t = std::env::var("KITTY_PID").ok()?.parse().ok()?;
    // Not rustix: a session leader outside this PID namespace has ID 0, which its type can't
    // hold.
    let session = getsid(None).ok()?;
    let input = tcgetsid(std::io::stdin()).ok()?;
    let output = tcgetsid(std::io::stdout()).ok()?;
    if advertised <= 0 || session.as_raw() <= 0 || input != session || output != session {
        return None;
    }
    let leader = std::fs::read_to_string(format!("/proc/{session}/stat")).ok()?;
    let (_, stat) = leader.rsplit_once(") ")?;
    let mut fields = stat.split_ascii_whitespace();
    let parent: libc::pid_t = fields.nth(1)?.parse().ok()?;
    if parent != advertised {
        return None;
    }
    let executable = std::fs::read_link(format!("/proc/{parent}/exe")).ok()?;
    if executable.file_name()? != "kitty" {
        return None;
    }
    let terminal_mounts = std::fs::read_link(format!("/proc/{parent}/ns/mnt")).ok()?;
    let client_mounts = std::fs::read_link("/proc/self/ns/mnt").ok()?;
    (terminal_mounts == client_mounts).then_some(())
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
    use super::super::{
        chat::{
            self,
            tests::{card_point, draft_text_and_error, posted_file, set_mention_members},
        },
        tests::{fixture, key, size},
    };
    use super::*;
    use bkpr_protocol::channels::{
        ChannelId, ChannelMentionBinding, ChannelRequest, ChannelRosterEntry, ChannelSettings,
        ChannelSummary, MAX_ATTACHMENTS, MAX_POST_BYTES, MembershipMode, MessageId, Participant,
        ParticipantId, ParticipantKind,
    };
    use bkpr_protocol::{ColorSource, MouseAction, MouseButton};
    use bkpr_tui_framework::{Rect, Scene, Surface, SurfaceContent, Theme};
    use std::io;
    use termwiz::input::{Modifiers, MouseButtons, MouseEvent};

    const OFFER_TOKEN: &str = "cHc=";
    const TEXT: &str = "dGV4dC9wbGFpbg==";

    fn composer() -> (App, ChannelId, ChannelId) {
        composer_with_membership(MembershipMode::WorkspaceWide)
    }

    fn composer_with_membership(membership: MembershipMode) -> (App, ChannelId, ChannelId) {
        let (mut app, _input) = fixture();
        let first = ChannelId("first".into());
        let second = ChannelId("second".into());
        app.state.sidebar.active = false;
        app.chat.replace_catalog(
            [&first, &second]
                .into_iter()
                .map(|id| {
                    (
                        id.clone(),
                        ChannelSummary {
                            id: id.clone(),
                            workspace_id: "workspace".into(),
                            name: format!("#{}", id.0),
                            membership,
                            settings: ChannelSettings::default(),
                            last_sequence: 0,
                            read_through: 0,
                            unread_attention: false,
                            direct: false,
                            role_thread: None,
                            unread_attention_count: 0,
                            open_questions: None,
                            question_change: 0,
                        },
                    )
                })
                .collect(),
        );
        select(&mut app, &first);
        (app, first, second)
    }

    fn select(app: &mut App, channel: &ChannelId) {
        crate::app::tests::show_chat(app, "workspace");
        app.chat.jump(crate::app::chat::Jump {
            workspace: "workspace".into(),
            channel: channel.clone(),
            message: MessageId("unused".into()),
            sequence: 0,
        });
    }

    fn start_offer(app: &mut App) {
        app.composer_paste_start(b"5522;type=read:status=OK:pw=cHc=;", false);
        assert!(app.composer_paste.is_some());
    }

    fn finish_offer(app: &mut App, listing: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let data = format!("5522;type=read:status=DATA:pw={OFFER_TOKEN}:mime=Lg==;{listing}");
        app.composer_paste_offer(OFFER_TOKEN, data.as_bytes(), &mut out);
        app.composer_paste_offer(
            OFFER_TOKEN,
            b"5522;type=read:status=DONE:pw=cHc=;",
            &mut out,
        );
        out
    }

    fn read_id(app: &App) -> String {
        let Phase::Reading(read) = &app.composer_paste.as_ref().unwrap().phase else {
            panic!("expected an admitted read");
        };
        read.id.clone()
    }

    fn finish_read(app: &mut App, mime: &str, data: &str) {
        let id = read_id(app);
        reply_read(app, &id, mime, data);
    }

    fn reply_read(app: &mut App, id: &str, mime: &str, data: &str) {
        for packet in [
            format!("5522;type=read:status=OK:id={id};"),
            format!("5522;type=read:status=DATA:id={id}:mime={mime};{data}"),
            format!("5522;type=read:status=DONE:id={id};"),
        ] {
            app.composer_paste_read(packet.as_bytes());
        }
    }

    fn posted_text(app: &mut App, expected_channel: &ChannelId) -> String {
        let chat::Effect::Submit(
            _,
            chat::Job::Request(ChannelRequest::PostUser {
                channel_id, post, ..
            }),
        ) = app.chat.key(&key("Enter"), false)
        else {
            panic!("expected a text post");
        };
        assert_eq!(&channel_id, expected_channel);
        assert!(post.attachments.is_empty());
        post.text
    }

    #[test]
    fn composer_paste_orders_typing_cursor_edits_and_legacy_paste_in_the_original_draft() {
        let (mut app, first, second) = composer();
        app.chat.paste("start:", false);
        start_offer(&mut app);
        let mut typed = key("KeyX");
        typed.text = "X".into();
        assert!(app.composer_paste_key(&typed));
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        assert!(app.composer_paste_key(&key("ArrowLeft")));
        app.bracketed_paste("+".into()).unwrap();
        typed.text = "Y".into();
        typed.action = KeyAction::Repeat;
        assert!(app.composer_paste_key(&typed));
        assert!(app.composer_paste_key(&key("Backspace")));
        assert!(!app.composer_paste_key(&key("Tab")));

        select(&mut app, &second);
        app.chat.paste("untouched", false);
        finish_read(&mut app, TEXT, "d29yZA==");
        assert_eq!(posted_text(&mut app, &second), "untouched");
        select(&mut app, &first);
        assert_eq!(posted_text(&mut app, &first), "start:word+X");
    }

    fn paint_composer_frame(app: &mut App, screen: bkpr_protocol::Size) -> Rect {
        let outer = app.chat_content(app.screen_geometry(screen).1);
        app.chat.paint(
            outer,
            screen,
            &Theme::default(),
            false,
            false,
            true,
            [ColorSource::Default; 3],
        );
        outer
    }

    fn type_key(app: &mut App, screen: bkpr_protocol::Size, name: &str, text: &str) {
        let mut event = key(name);
        event.text = text.into();
        app.key(event, &mut io::sink(), screen, &[]).unwrap();
    }

    fn twin_roster() -> Vec<ChannelRosterEntry> {
        [("one", "launch-a", 1), ("two", "launch-b", 2)]
            .into_iter()
            .map(|(id, launch, binding_generation)| ChannelRosterEntry {
                model: None,
                participant: Participant {
                    id: ParticipantId(id.into()),
                    kind: ParticipantKind::Agent,
                    display_name: "Twin".into(),
                },
                binding: Some(ChannelMentionBinding {
                    participant_id: ParticipantId(id.into()),
                    launch_id: launch.into(),
                    binding_generation,
                }),
                role: None,
            })
            .collect()
    }

    fn posted_binding(
        app: &mut App,
        expected_channel: &ChannelId,
        expected_text: &str,
    ) -> ChannelMentionBinding {
        let chat::Effect::Submit(
            _,
            chat::Job::Request(ChannelRequest::PostUser {
                channel_id,
                post,
                mut bindings,
            }),
        ) = app.chat.key(&key("Enter"), false)
        else {
            panic!("expected an addressed post");
        };
        assert_eq!(&channel_id, expected_channel);
        assert_eq!(post.text, expected_text);
        assert_eq!(bindings.len(), 1);
        let binding = bindings.pop().unwrap();
        assert_eq!(
            post.mentions.as_slice(),
            std::slice::from_ref(&binding.participant_id)
        );
        let [span] = post.mention_spans.as_slice() else {
            panic!("expected one mention span");
        };
        assert_eq!(&post.text[span.start as usize..span.end as usize], "@Twin");
        binding
    }

    #[test]
    fn bracketed_paste_during_invite_stays_in_the_original_paste_order() {
        for mime_known in [false, true] {
            let (mut app, channel, _) = composer_with_membership(MembershipMode::Explicit);
            let screen = bkpr_protocol::Size {
                cols: 120,
                ..size()
            };
            app.chat.set_roles_enabled(true);
            app.chat.paste("start:", false);
            paint_composer_frame(&mut app, screen);
            start_offer(&mut app);
            type_key(&mut app, screen, "KeyX", "X");
            let mut invite = key("KeyI");
            invite.modifiers = 4;
            app.key(invite, &mut io::sink(), screen, &[]).unwrap();
            assert!(app.chat.picker_open());
            assert!(!app.composer_paste_mode());

            if mime_known {
                assert!(!finish_offer(&mut app, TEXT).is_empty());
            }
            type_key(&mut app, screen, "KeyZ", "Z");
            app.bracketed_paste("λ\nsecond".into()).unwrap();
            if !mime_known {
                assert!(!finish_offer(&mut app, TEXT).is_empty());
            }
            finish_read(&mut app, TEXT, "d29yZA==");
            type_key(&mut app, screen, "Escape", "");
            assert_eq!(posted_text(&mut app, &channel), "start:wordXλ\nsecond");
        }
    }

    #[test]
    fn paste_keeps_the_explicit_binding_of_a_picker_open_before_the_offer() {
        for mime_known in [false, true] {
            let (mut app, channel, _) = composer();
            let screen = bkpr_protocol::Size {
                cols: 120,
                ..size()
            };
            let roster = twin_roster();
            let selected = roster[1].binding.clone().unwrap();
            set_mention_members(&mut app.chat, roster);
            type_key(&mut app, screen, "Digit2", "@");
            type_key(&mut app, screen, "KeyT", "T");
            paint_composer_frame(&mut app, screen);
            type_key(&mut app, screen, "ArrowDown", "");
            start_offer(&mut app);
            if mime_known {
                assert!(!finish_offer(&mut app, TEXT).is_empty());
            }

            type_key(&mut app, screen, "Enter", "");
            type_key(&mut app, screen, "KeyD", "done");
            if !mime_known {
                assert!(!finish_offer(&mut app, TEXT).is_empty());
            }
            finish_read(&mut app, TEXT, "d2k=");
            assert_eq!(posted_binding(&mut app, &channel, "@Twin done"), selected);
        }
    }

    #[test]
    fn incompatible_paste_keeps_bytes_and_cannot_turn_a_selection_into_a_send() {
        for (mime_known, data, expected) in
            [(false, "IQ==", "@T!done"), (true, "IQo=", "@T!\ndone")]
        {
            let (mut app, _, _) = composer();
            let screen = bkpr_protocol::Size {
                cols: 120,
                ..size()
            };
            set_mention_members(&mut app.chat, twin_roster());
            type_key(&mut app, screen, "Digit2", "@");
            type_key(&mut app, screen, "KeyT", "T");
            paint_composer_frame(&mut app, screen);
            start_offer(&mut app);
            if mime_known {
                assert!(!finish_offer(&mut app, TEXT).is_empty());
            }
            type_key(&mut app, screen, "Enter", "");
            type_key(&mut app, screen, "KeyD", "done");

            if !mime_known {
                assert!(!finish_offer(&mut app, TEXT).is_empty());
            }
            finish_read(&mut app, TEXT, data);
            let (text, error) = draft_text_and_error(&app.chat);
            assert_eq!(text, expected);
            assert!(
                error.is_some_and(|error| error.contains("Choose the intended completion again"))
            );
            type_key(&mut app, screen, "Period", ".");
            assert!(matches!(
                app.chat.key(&key("Enter"), false),
                chat::Effect::None
            ));
            assert_eq!(draft_text_and_error(&app.chat).0, format!("{expected}."));
        }
    }

    #[test]
    fn compatible_queued_reselection_clears_the_previous_conflict() {
        let (mut app, channel, _) = composer();
        let screen = bkpr_protocol::Size {
            cols: 120,
            ..size()
        };
        let roster = twin_roster();
        let first = roster[0].binding.clone().unwrap();
        set_mention_members(&mut app.chat, roster);
        type_key(&mut app, screen, "Digit2", "@");
        paint_composer_frame(&mut app, screen);
        start_offer(&mut app);
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        type_key(&mut app, screen, "Enter", "");
        finish_read(&mut app, TEXT, "IQo=");
        assert!(matches!(
            app.chat.key(&key("Enter"), false),
            chat::Effect::None
        ));

        type_key(&mut app, screen, "Digit2", "@");
        paint_composer_frame(&mut app, screen);
        start_offer(&mut app);
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        type_key(&mut app, screen, "Enter", "");
        finish_read(&mut app, TEXT, "VA==");
        assert_eq!(posted_binding(&mut app, &channel, "@!\n@Twin "), first);
    }

    #[test]
    fn listing_rebase_keeps_the_focused_identity_even_if_the_roster_reorders() {
        for reorder in [false, true] {
            let (mut app, channel, _) = composer();
            let screen = bkpr_protocol::Size {
                cols: 120,
                ..size()
            };
            let mut roster = twin_roster();
            let selected = roster[1].binding.clone().unwrap();
            set_mention_members(&mut app.chat, roster.clone());
            start_offer(&mut app);
            type_key(&mut app, screen, "Digit2", "@");
            paint_composer_frame(&mut app, screen);
            type_key(&mut app, screen, "ArrowDown", "");

            assert!(!finish_offer(&mut app, TEXT).is_empty());
            finish_read(&mut app, TEXT, "cHJlZml4IA==");
            if reorder {
                roster.reverse();
                set_mention_members(&mut app.chat, roster);
            }
            paint_composer_frame(&mut app, screen);
            type_key(&mut app, screen, "Enter", "");
            assert_eq!(
                posted_binding(&mut app, &channel, "prefix @Twin "),
                selected
            );
        }
    }

    #[test]
    fn completion_navigation_after_mime_listing_keeps_the_latest_identity() {
        for choose_during_read in [false, true] {
            let (mut app, channel, _) = composer();
            let screen = bkpr_protocol::Size {
                cols: 120,
                ..size()
            };
            let roster = twin_roster();
            let first = roster[0].binding.clone().unwrap();
            set_mention_members(&mut app.chat, roster);
            start_offer(&mut app);
            type_key(&mut app, screen, "Digit2", "@");
            paint_composer_frame(&mut app, screen);
            type_key(&mut app, screen, "ArrowDown", "");
            assert!(!finish_offer(&mut app, TEXT).is_empty());
            type_key(&mut app, screen, "ArrowUp", "");
            if choose_during_read {
                type_key(&mut app, screen, "Enter", "");
            }
            finish_read(&mut app, TEXT, "cHJlZml4IA==");
            if !choose_during_read {
                paint_composer_frame(&mut app, screen);
                type_key(&mut app, screen, "Enter", "");
            }
            assert_eq!(posted_binding(&mut app, &channel, "prefix @Twin "), first);
        }
    }

    #[test]
    fn navigation_after_a_queued_choice_does_not_invalidate_it_or_send() {
        for mime_known in [false, true] {
            let (mut app, channel, _) = composer();
            let screen = bkpr_protocol::Size {
                cols: 120,
                ..size()
            };
            let roster = twin_roster();
            let second = roster[1].binding.clone().unwrap();
            set_mention_members(&mut app.chat, roster);
            start_offer(&mut app);
            type_key(&mut app, screen, "Digit2", "@");
            paint_composer_frame(&mut app, screen);
            type_key(&mut app, screen, "ArrowDown", "");
            if mime_known {
                assert!(!finish_offer(&mut app, TEXT).is_empty());
            }
            type_key(&mut app, screen, "Enter", "");
            type_key(&mut app, screen, "ArrowUp", "");
            if !mime_known {
                assert!(!finish_offer(&mut app, TEXT).is_empty());
            }
            finish_read(&mut app, TEXT, "cHJlZml4IA==");
            assert_eq!(posted_binding(&mut app, &channel, "prefix @Twin "), second);
        }
    }

    #[test]
    fn a_full_queue_never_reinterprets_choose_as_send() {
        let (mut app, _, _) = composer();
        let screen = bkpr_protocol::Size {
            cols: 120,
            ..size()
        };
        set_mention_members(&mut app.chat, twin_roster());
        app.chat.paste("keep ", false);
        type_key(&mut app, screen, "Digit2", "@");
        paint_composer_frame(&mut app, screen);
        start_offer(&mut app);
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        for _ in 0..MAX_SUFFIX_EDITS {
            assert!(app.composer_paste_key(&key("ArrowLeft")));
        }

        type_key(&mut app, screen, "Enter", "");
        assert!(
            app.chat.draft_target(false).is_some(),
            "Choose must not start a post"
        );
        assert_eq!(draft_text_and_error(&app.chat).0, "keep @");
        assert!(matches!(
            app.chat.key(&key("Enter"), false),
            chat::Effect::None
        ));
    }

    fn cells_text(row: &bkpr_protocol::Row) -> String {
        row.cells.iter().map(|cell| cell.text.as_str()).collect()
    }

    fn stage_fixture_file(app: &mut App, name: &str) {
        let mut spool = composer_files::Spool::new().unwrap();
        spool.write_chunk(b"fixture file").unwrap();
        let file = spool.finish(name.into(), "text/plain".into()).unwrap();
        let target = app.chat.draft_target(false).unwrap();
        app.chat.stage_files(&target, vec![file]).unwrap();
    }

    #[test]
    fn pending_text_and_file_removal_share_the_same_edit_order_and_identity() {
        let screen = bkpr_protocol::Size {
            cols: 120,
            ..size()
        };
        for mouse in [false, true] {
            for survivor in [false, true] {
                let (mut app, channel, _) = composer();
                app.chat.paste("X", false);
                stage_fixture_file(&mut app, "remove-me.txt");
                if survivor {
                    app.chat.key(&key("Home"), false);
                    stage_fixture_file(&mut app, "keep-me.txt");
                    app.chat.key(&key("End"), false);
                }
                paint_composer_frame(&mut app, screen);
                let mut select_first = key("ArrowDown");
                select_first.modifiers = 4;
                app.key(select_first, &mut io::sink(), screen, &[]).unwrap();

                start_offer(&mut app);
                for event in [key("ArrowLeft"), key("Backspace")] {
                    app.key(event, &mut io::sink(), screen, &[]).unwrap();
                }
                if mouse {
                    let outer = paint_composer_frame(&mut app, screen);
                    let composer = app.chat.composer_drop_rect().unwrap();
                    let row = app
                        .chat
                        .surface()
                        .frame
                        .rows
                        .iter()
                        .position(|row| cells_text(row).contains("remove-me.txt"))
                        .expect("visible row for the original attachment");
                    let hits = Scene {
                        size: screen,
                        surfaces: vec![Surface {
                            palette: None,
                            id: "ui:chat",
                            content: SurfaceContent::Cells,
                            rect: outer,
                            frame: &app.chat.surface().frame,
                            selection: &[],
                            search: &[],
                            focused: true,
                            faint: false,
                        }],
                    }
                    .hit_map();
                    for action in [MouseAction::Press, MouseAction::Release] {
                        app.mouse(
                            MouseEvent {
                                x: composer.x + composer.width - 1,
                                y: outer.y + row as u16,
                                mouse_buttons: if action == MouseAction::Press {
                                    MouseButtons::LEFT
                                } else {
                                    MouseButtons::empty()
                                },
                                modifiers: Modifiers::empty(),
                            },
                            Some((MouseButton::Left, action)),
                            screen,
                            &[],
                            &[],
                            &hits,
                        )
                        .unwrap();
                    }
                } else {
                    let mut remove = key("Delete");
                    remove.modifiers = 4;
                    app.key(remove, &mut io::sink(), screen, &[]).unwrap();
                }

                paint_composer_frame(&mut app, screen);
                assert!(
                    !app.chat
                        .surface()
                        .frame
                        .rows
                        .iter()
                        .map(cells_text)
                        .any(|line| line.contains("remove-me.txt"))
                );
                assert!(!finish_offer(&mut app, TEXT).is_empty());
                finish_read(&mut app, TEXT, "WQ==");
                if survivor {
                    paint_composer_frame(&mut app, screen);
                    let lines: Vec<_> = app
                        .chat
                        .surface()
                        .frame
                        .rows
                        .iter()
                        .map(cells_text)
                        .collect();
                    assert!(lines.iter().any(|line| line.contains("[File 1]XY")));
                    assert!(lines.iter().any(|line| line.contains("keep-me.txt")));
                    assert!(!lines.iter().any(|line| line.contains("remove-me.txt")));
                } else {
                    assert_eq!(posted_text(&mut app, &channel), "XY");
                }
            }
        }
    }

    #[test]
    fn clipboard_text_gets_the_last_draft_byte_before_later_typing() {
        for mime_known in [false, true] {
            let (mut app, channel, _) = composer();
            let original = "a".repeat(MAX_POST_BYTES - 1);
            app.chat.paste(&original, false);
            start_offer(&mut app);
            if mime_known {
                assert!(!finish_offer(&mut app, TEXT).is_empty());
            }
            let mut later = key("KeyZ");
            later.text = "Z".into();
            app.key(later, &mut io::sink(), size(), &[]).unwrap();
            if !mime_known {
                assert!(!finish_offer(&mut app, TEXT).is_empty());
            }
            finish_read(&mut app, TEXT, "WQ==");
            assert_eq!(posted_text(&mut app, &channel), format!("{original}Y"));
        }
    }

    #[test]
    fn a_full_live_draft_reports_a_clipboard_size_error_without_retiring() {
        let (mut app, channel, _) = composer();
        let original = "a".repeat(MAX_POST_BYTES);
        app.chat.paste(&original, false);
        start_offer(&mut app);
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        finish_read(&mut app, TEXT, "WQ==");
        paint_composer_frame(&mut app, size());
        assert!(
            app.chat
                .surface()
                .frame
                .rows
                .iter()
                .map(cells_text)
                .any(|line| line.contains("Clipboard text exceeds"))
        );
        assert_eq!(posted_text(&mut app, &channel), original);
    }

    #[test]
    fn listing_phase_backspace_erases_the_paste_not_the_preceding_draft_text() {
        let (mut app, channel, _) = composer();
        app.chat.paste("abc", false);
        start_offer(&mut app);
        app.key(key("Backspace"), &mut io::sink(), size(), &[])
            .unwrap();
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        finish_read(&mut app, TEXT, "WA==");
        assert_eq!(posted_text(&mut app, &channel), "abc");
    }

    #[test]
    fn lifting_the_listing_fence_keeps_backspace_cursor_motion_and_typing_in_order() {
        let (mut app, channel, _) = composer();
        app.chat.paste("abc", false);
        start_offer(&mut app);
        let mut typed = key("KeyY");
        typed.text = "Y".into();
        for event in [key("Backspace"), key("ArrowLeft"), typed] {
            app.key(event, &mut io::sink(), size(), &[]).unwrap();
        }
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        finish_read(&mut app, TEXT, "WA==");
        assert_eq!(posted_text(&mut app, &channel), "abYc");
    }

    #[test]
    fn composer_paste_wheel_waits_for_pending_paste_text() {
        let (mut app, channel, _) = composer();
        let draft = "line\n".repeat(12);
        app.chat.paste(&draft, false);
        let outer = app.chat_content(app.screen_geometry(size()).1);
        app.chat.paint(
            outer,
            size(),
            &Theme::default(),
            false,
            false,
            true,
            [ColorSource::Default; 3],
        );
        let rect = app.chat.composer_drop_rect().expect("painted composer");
        let point = (rect.x - outer.x + 2, rect.y - outer.y);
        start_offer(&mut app);
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        let hits = Scene {
            size: size(),
            surfaces: vec![Surface {
                palette: None,
                id: "ui:chat",
                content: SurfaceContent::Cells,
                rect: outer,
                frame: &app.chat.surface().frame,
                selection: &[],
                search: &[],
                focused: true,
                faint: false,
            }],
        }
        .hit_map();
        let wheel = MouseEvent {
            x: outer.x + point.0,
            y: outer.y + point.1,
            mouse_buttons: MouseButtons::VERT_WHEEL | MouseButtons::WHEEL_POSITIVE,
            modifiers: Modifiers::empty(),
        };
        app.mouse(
            wheel,
            Some((MouseButton::WheelUp, MouseAction::Press)),
            size(),
            &[],
            &[],
            &hits,
        )
        .unwrap();
        assert!(
            app.composer_paste
                .as_ref()
                .unwrap()
                .suffix
                .iter()
                .any(|edit| matches!(edit, ComposerEdit::Wheel(..)))
        );
        let mut marker = key("KeyZ");
        marker.text = "Z".into();
        assert!(app.composer_paste_key(&marker));
        finish_read(&mut app, TEXT, "dGV4dA==");
        assert_eq!(
            posted_text(&mut app, &channel),
            format!("{}lineZ\ntext", "line\n".repeat(11))
        );
    }

    fn paint_posted_file(app: &mut App) -> Rect {
        posted_file(&mut app.chat);
        let outer = app.chat_content(app.screen_geometry(size()).1);
        app.chat.paint(
            outer,
            size(),
            &Theme::default(),
            false,
            false,
            true,
            [ColorSource::Default; 3],
        );
        outer
    }

    #[test]
    fn keyboard_card_focus_rejects_enhanced_offers_and_fences_delayed_text() {
        let (mut app, channel, _) = composer();
        paint_posted_file(&mut app);
        app.chat.paste("start:", false);
        start_offer(&mut app);
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        let id = read_id(&app);
        app.bracketed_paste("after".into()).unwrap();
        let mut focus = key("KeyJ");
        focus.modifiers = 4;
        app.key(focus, &mut io::sink(), size(), &[]).unwrap();
        assert!(app.chat.card_focused());
        assert!(!app.composer_paste_mode());

        app.composer_paste_start(b"5522;type=read:status=OK:pw=cHc=;", false);
        assert!(finish_offer(&mut app, TEXT).is_empty());
        reply_read(&mut app, &id, TEXT, "d29yZA==");

        app.key(key("Escape"), &mut io::sink(), size(), &[])
            .unwrap();
        assert_eq!(posted_text(&mut app, &channel), "start:after");
    }

    #[test]
    fn a_pending_image_paste_keeps_typing_visible_and_inserts_before_it() {
        let (mut app, _, _) = composer();
        let size = bkpr_protocol::Size {
            cols: 120,
            ..size()
        };
        let surface = |app: &mut App| {
            let outer = app.chat_content(app.screen_geometry(size).1);
            app.chat.paint(
                outer,
                size,
                &Theme::default(),
                false,
                false,
                true,
                [ColorSource::Default; 3],
            );
            app.chat
                .surface()
                .frame
                .rows
                .iter()
                .map(|row| {
                    row.cells
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let type_key = |app: &mut App, ch: &str| {
            let mut typed = key(&format!("Key{ch}"));
            typed.text = ch.into();
            app.key(typed, &mut io::sink(), size, &[]).unwrap();
        };
        app.chat.paste("Before ", false);
        start_offer(&mut app);
        type_key(&mut app, "A");
        assert!(surface(&mut app).contains("Before A"));
        for event in [key("Backspace"), key("ArrowLeft"), key("ArrowRight")] {
            app.key(event, &mut io::sink(), size, &[]).unwrap();
        }
        type_key(&mut app, "D");
        assert!(surface(&mut app).contains("Before D"));
        let png = "aW1hZ2UvcG5n";
        assert!(!finish_offer(&mut app, png).is_empty());
        type_key(&mut app, "B");
        assert!(surface(&mut app).contains("Before DB"));
        finish_read(&mut app, png, "AAECAw==");
        type_key(&mut app, "C");
        assert!(surface(&mut app).contains("Before DBC"));
        let jobs = std::mem::replace(&mut app.jobs, jobs::Scope::new(1).unwrap());
        for receipt in jobs.finish().unwrap() {
            app.complete_composer_paste(receipt);
        }
        let visible = surface(&mut app);
        assert!(visible.contains("Before [Image 1]DBC"), "{visible}");
        assert!(visible.contains("clipboard.png"), "{visible}");
    }

    #[test]
    fn mouse_card_focus_fences_a_completed_clipboard_file() {
        let (mut app, channel, _) = composer();
        let area = paint_posted_file(&mut app);
        app.chat.paste("no attachment", false);
        start_offer(&mut app);
        let png = "aW1hZ2UvcG5n";
        assert!(!finish_offer(&mut app, png).is_empty());
        finish_read(&mut app, png, "AAECAw==");
        let jobs = std::mem::replace(&mut app.jobs, jobs::Scope::new(1).unwrap());
        let receipt = jobs.finish().unwrap().into_iter().next().unwrap();
        assert!(
            matches!(&receipt.result, Ok(Background::ComposerPaste(files)) if files.len() == 1)
        );

        let (x, y) = card_point(&app.chat, area, None);
        let hits = Scene {
            size: size(),
            surfaces: vec![Surface {
                palette: None,
                id: "ui:chat",
                content: SurfaceContent::Cells,
                rect: area,
                frame: &app.chat.surface().frame,
                selection: &[],
                search: &[],
                focused: true,
                faint: false,
            }],
        }
        .hit_map();
        assert_eq!(hits.hit_test(x, y), Some("ui:chat"));
        let press = MouseEvent {
            x,
            y,
            mouse_buttons: MouseButtons::LEFT,
            modifiers: Modifiers::empty(),
        };
        app.mouse(
            press,
            Some((MouseButton::Left, MouseAction::Press)),
            size(),
            &[],
            &[],
            &hits,
        )
        .unwrap();
        assert!(app.chat.card_focused());
        app.complete_composer_paste(receipt);

        app.key(key("Escape"), &mut io::sink(), size(), &[])
            .unwrap();
        assert_eq!(posted_text(&mut app, &channel), "no attachment");
    }

    #[test]
    fn invalid_utf8_and_escape_do_not_discard_queued_text() {
        let (mut app, channel, _) = composer();
        start_offer(&mut app);
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        app.bracketed_paste("after invalid".into()).unwrap();
        finish_read(&mut app, TEXT, "/w==");
        assert!(app.composer_paste.is_none());
        assert_eq!(
            clipboard_text(&[0xff]),
            Err("Clipboard text is not valid UTF-8; copy it again as UTF-8 text"),
        );
        start_offer(&mut app);
        app.bracketed_paste("; after cancel".into()).unwrap();
        assert!(app.composer_paste_key(&key("Escape")));
        assert_eq!(
            posted_text(&mut app, &channel),
            "after invalid; after cancel"
        );
    }

    #[test]
    fn a_full_paste_suffix_releases_all_edits_instead_of_dropping_the_new_key() {
        let (mut app, channel, _) = composer();
        start_offer(&mut app);
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        let mut typed = key("KeyA");
        typed.text = "a".into();
        for _ in 0..MAX_SUFFIX_EDITS {
            assert!(app.composer_paste_key(&typed));
        }
        typed.text = "!".into();
        assert!(app.composer_paste_key(&typed));
        assert!(app.composer_paste.is_none());
        assert_eq!(
            posted_text(&mut app, &channel),
            format!("{}!", "a".repeat(MAX_SUFFIX_EDITS))
        );
    }

    #[test]
    fn full_draft_rejects_file_and_binary_offers_before_requesting_data_but_reads_text() {
        let (mut app, _, _) = composer();
        let target = app.chat.draft_target(false).unwrap();
        let mut spool = composer_files::Spool::new().unwrap();
        spool.write_chunk(b"file").unwrap();
        let file = spool
            .finish("file.txt".into(), "text/plain".into())
            .unwrap();
        app.chat
            .stage_files(&target, vec![file; MAX_ATTACHMENTS])
            .unwrap();
        for listing in ["aW1hZ2UvcG5n", "dGV4dC91cmktbGlzdA=="] {
            start_offer(&mut app);
            assert!(finish_offer(&mut app, listing).is_empty());
            assert!(app.composer_paste.is_none());
        }
        start_offer(&mut app);
        assert!(!finish_offer(&mut app, TEXT).is_empty());
        finish_read(&mut app, TEXT, "d29yZA==");
        assert!(app.composer_paste.is_none());
    }

    #[test]
    fn unknown_terminal_paths_wait_for_a_painted_exact_confirmation_before_selection() {
        let (mut app, _, _) = composer();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("confirmed file.txt");
        let uri = url::Url::from_file_path(&path).unwrap();
        let cancel = CancellationToken::new();
        let result = prepare_file_paths(uri.as_str().as_bytes(), || false, &cancel).unwrap();
        let Background::ComposerPastePaths(paths) = &result else {
            panic!("unverified source must not select client-local paths");
        };
        assert_eq!(paths[0].0, path);
        assert!(!path.exists());
        start_offer(&mut app);
        let key = format!("{JOB_PREFIX}path-review");
        app.composer_paste.as_mut().unwrap().phase = Phase::Staging(key.clone());
        app.complete_composer_paste(jobs::Completion {
            key,
            result: Ok(result),
        });
        app.state.form.as_mut().unwrap().confirmed = true;
        app.apply_form(size()).unwrap();
        assert!(matches!(
            app.composer_paste.as_ref().unwrap().phase,
            Phase::Confirming { painted: false }
        ));
        std::fs::write(&path, "selected").unwrap();
        app.composer_paths_presented(true);
        app.apply_form(size()).unwrap();
        assert!(app.state.form.is_none());
        let scope = std::mem::replace(&mut app.jobs, jobs::Scope::new(1).unwrap());
        let receipt = scope.finish().unwrap().into_iter().next().unwrap();
        assert!(
            matches!(&receipt.result, Ok(Background::ComposerPaste(files))
            if files.len() == 1 && files[0].name() == "confirmed file.txt" && files[0].size() == 8)
        );
        app.complete_composer_paste(receipt);
        assert!(app.composer_paste.is_none());
        assert!(matches!(
            prepare_file_paths(uri.as_str().as_bytes(), || true, &cancel).unwrap(),
            Background::ComposerPaste(files) if files.len() == 1,
        ));
    }

    #[test]
    fn unknown_terminal_paths_do_not_prompt_over_a_newly_selected_draft() {
        let (mut app, _, second) = composer();
        start_offer(&mut app);
        let key = format!("{JOB_PREFIX}retired-review");
        app.composer_paste.as_mut().unwrap().phase = Phase::Staging(key.clone());
        select(&mut app, &second);
        let result = prepare_file_paths(
            b"file:///tmp/other-host.txt",
            || false,
            &CancellationToken::new(),
        );
        app.complete_composer_paste(jobs::Completion { key, result });
        assert!(app.state.form.is_none());
        assert!(app.composer_paste.is_none());
    }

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
            Some((
                Format::GnomeFileUris,
                "application/x-gnome-copied-files".into()
            ))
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
