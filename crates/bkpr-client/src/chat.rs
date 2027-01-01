use super::{
    chat_controls,
    chat_draft::{CompletionEdit, Draft, PasteCheckpoint},
    chat_images, transport,
};
use crate::attachment_desktop;
use crate::download_paths;
use crate::keyguide::{self, Action, ChatAction, Context, HistoryAction, Navigation};
use crate::tree::{ChannelAttention, ChatCatalog, ChatLine, ChatLines, attention_posts};
use anyhow::{Result, bail, ensure};
use bkpr_protocol::roles::{RoleGrant, RoleRequest, RoleResponse, WorkspaceRole};
use bkpr_protocol::{KeyAction, KeyEvent, Operation, Payload, channels::*};
use bkpr_tui_framework::dropdown::Dropdown;
use bkpr_tui_framework::{EditAction, UiSurface, safe_text};
use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
};
use tokio_util::sync::{CancellationToken, DropGuard};

#[path = "chat_view.rs"]
mod view;
use view::{Hit, Paint};

#[path = "path_form.rs"]
pub(super) mod path_form;
#[path = "chat_upload.rs"]
mod upload;
pub(super) use upload::DraftTarget;
use upload::{UploadFlight, UploadJob};

/// Presentation of the same client-side file copy on this session's endpoint.
#[derive(Clone, Copy, Default)]
enum CopyAction {
    #[default]
    Save,
    Download,
}

impl CopyAction {
    fn for_endpoint(endpoint: &transport::Endpoint) -> Self {
        if endpoint.is_remote() {
            Self::Download
        } else {
            Self::Save
        }
    }

    fn dialog_title(self) -> &'static str {
        match self {
            Self::Save => "Save attachment",
            Self::Download => "Download attachment",
        }
    }

    fn past_tense(self) -> &'static str {
        match self {
            Self::Save => "Saved",
            Self::Download => "Downloaded",
        }
    }
}

const PAGE: u16 = 32;
const HISTORY_ROWS: usize = 160;
const HISTORY_BYTES: usize = 1024 * 1024;

pub(super) enum ComposerEdit<'a> {
    Insert(Cow<'a, str>, bool),
    Paste(Cow<'a, str>),
    Edit(EditAction),
    Vertical(usize, isize),
    Wheel(usize, usize, isize),
    RemoveFile(uuid::Uuid),
    FocusCompletion(Arc<CompletionEdit<'static>>),
    Complete(Box<CompletionEdit<'static>>),
}

impl ComposerEdit<'_> {
    pub(super) fn byte_len(&self) -> usize {
        match self {
            Self::Insert(text, _) | Self::Paste(text) => text.len(),
            _ => 0,
        }
    }

    pub(super) fn into_owned(self) -> ComposerEdit<'static> {
        match self {
            Self::Insert(text, typed) => ComposerEdit::Insert(text.into_owned().into(), typed),
            Self::Paste(text) => ComposerEdit::Paste(text.into_owned().into()),
            Self::Edit(edit) => ComposerEdit::Edit(edit),
            Self::Vertical(width, delta) => ComposerEdit::Vertical(width, delta),
            Self::Wheel(width, rows, delta) => ComposerEdit::Wheel(width, rows, delta),
            Self::RemoveFile(id) => ComposerEdit::RemoveFile(id),
            Self::FocusCompletion(edit) => ComposerEdit::FocusCompletion(edit),
            Self::Complete(edit) => ComposerEdit::Complete(edit),
        }
    }

    fn apply(&self, draft: &mut Draft) -> Option<usize> {
        match self {
            Self::Insert(text, typed) => {
                draft.insert(text, *typed);
            }
            Self::Paste(text) => draft.paste(text),
            Self::Edit(edit) => draft.edit(*edit),
            Self::Vertical(width, delta) => draft.move_vertical(*width, *delta),
            Self::Wheel(width, rows, delta) => {
                draft.scroll_vertical(*width, *rows, *delta);
            }
            Self::RemoveFile(id) => {
                let index = draft.files.iter().position(|file| file.id == *id)?;
                draft.remove_attachment(index);
                return Some(index);
            }
            Self::FocusCompletion(edit) => draft.focus_completion(edit),
            Self::Complete(edit) => draft.replay_completion(edit),
        }
        None
    }
}

/// Render a path or label losslessly without terminal controls or directional overrides.
fn display_label(bytes: &[u8]) -> String {
    let mut value = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            match ch {
                '\\' => value.push_str("\\\\"),
                ch if ch.is_control() => value.extend(ch.escape_debug()),
                ch if download_paths::unsafe_text_char(ch) => value.extend(ch.escape_unicode()),
                ch => value.push(ch),
            }
        }
        for byte in chunk.invalid() {
            write!(value, "\\x{byte:02x}").expect("writing to a String");
        }
    }
    value
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Anchor {
    sequence: u64,
    line: usize,
}

#[derive(Default)]
struct History {
    entries: VecDeque<view::Entry>,
    bytes: usize,
    old: bool,
    loaded: bool,
    anchor: Option<Anchor>,
    paused_at: Option<u64>,
    load: Option<Load>,
    error: Option<String>,
    visible_through: u64,
    read_failed: Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Load {
    Latest,
    Older(u64),
    Newer(u64),
    Jump {
        message: MessageId,
        sequence: u64,
        known_tail: u64,
    },
}

struct Active {
    id: ChannelId,
    history: History,
    members: Roster,
    invite_choices: Option<Vec<PickerChoice>>,
}

type PickerChoice = (usize, Arc<str>);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RosterScope {
    Members,
    Workspace,
}

struct Roster {
    entries: Vec<ChannelRosterEntry>,
    next: Option<Option<ParticipantId>>,
    error: Option<(String, Option<ParticipantId>)>,
    ready: bool,
    labels: Vec<PickerChoice>,
    label_width: u16,
}

impl Default for Roster {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            next: Some(None),
            error: None,
            ready: false,
            labels: Vec::new(),
            label_width: 0,
        }
    }
}

impl Roster {
    fn retry(&mut self) {
        if let Some((_, after)) = self.error.take() {
            self.next = Some(after);
        }
    }

    fn ready_entries(&self) -> &[ChannelRosterEntry] {
        if self.ready { &self.entries } else { &[] }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Picker {
    Invite,
    Assign,
}

impl Picker {
    fn label(self) -> &'static str {
        match self {
            Self::Invite => "Invite member",
            Self::Assign => "Assign coordinator",
        }
    }

    fn hit(self) -> Hit {
        match self {
            Self::Invite => Hit::Invite,
            Self::Assign => Hit::Assign,
        }
    }

    fn choices<'a>(self, active: &'a Active, candidates: &'a Roster) -> Option<&'a [PickerChoice]> {
        match self {
            Self::Invite => active.invite_choices.as_deref(),
            Self::Assign => candidates.ready.then_some(candidates.labels.as_slice()),
        }
    }

    fn failed(self, active: &Active, candidates: &Roster) -> bool {
        candidates.error.is_some() || self == Self::Invite && active.members.error.is_some()
    }
}

impl Active {
    fn new(id: ChannelId) -> Self {
        Self {
            id,
            history: History {
                load: Some(Load::Latest),
                ..History::default()
            },
            members: Roster::default(),
            invite_choices: None,
        }
    }

    fn mention_roster<'a>(&'a self, candidates: &'a Roster, draft: &Draft) -> &'a Roster {
        if draft.completing_role_target() {
            candidates
        } else {
            &self.members
        }
    }

    fn prepare_invite(&mut self, candidates: &Roster) {
        if self.invite_choices.is_none() && self.members.ready && candidates.ready {
            let members: HashSet<_> = self
                .members
                .entries
                .iter()
                .map(|entry| &entry.participant.id)
                .collect();
            self.invite_choices = Some(
                candidates
                    .labels
                    .iter()
                    .filter(|(index, _)| {
                        let participant = &candidates.entries[*index].participant;
                        participant.kind == ParticipantKind::Agent
                            && !members.contains(&participant.id)
                    })
                    .cloned()
                    .collect(),
            );
        }
    }
}

struct Editor {
    token: u64,
    form: chat_controls::Editor,
}

enum PathTarget {
    Select(DraftTarget),
    Download {
        epoch: u64,
        channel: ChannelId,
        file: AttachmentDescriptor,
        replace: Option<std::path::PathBuf>,
    },
}

impl PathTarget {
    fn editable(&self, read_only: bool) -> bool {
        match self {
            Self::Select(_) => !read_only,
            Self::Download { .. } => true,
        }
    }
}

enum Send {
    Uploading(UploadFlight),
    Pending {
        request: ChannelRequest,
        retry: bool,
    },
    Unknown(ChannelRequest),
    SettingRole,
}

#[derive(PartialEq, Eq)]
pub(super) enum JobKind {
    History {
        epoch: u64,
        load: Load,
    },
    Roster {
        epoch: u64,
        revision: u64,
        scope: RosterScope,
        after: Option<ParticipantId>,
    },
    Invite(ChannelId),
    Mark {
        channel: ChannelId,
        through: u64,
    },
    Send(ChannelId),
    AttachmentSupport,
    RoleSet(ChannelId),
    AssignRole(String),
    EditorRead(u64),
    EditorWrite {
        token: u64,
        /// The channel whose member list this write replaces, if it does.
        members_of: Option<ChannelId>,
    },
    File {
        epoch: u64,
    },
    /// Validate an explicitly selected client-side source for its original draft.
    SelectDraftFile(DraftTarget),
    Image {
        channel: ChannelId,
        attachment: AttachmentId,
        request: chat_images::ImageRequest,
        flight: u64,
    },
}

pub(super) enum Job {
    Upload(UploadJob),
    AttachmentSupport(ChannelId),
    Request(ChannelRequest),
    Role(RoleRequest),
    Image(
        ChannelId,
        AttachmentId,
        chat_images::ImageRequest,
        CancellationToken,
    ),
    File(
        ChannelId,
        AttachmentDescriptor,
        attachment_desktop::Action,
        CancellationToken,
    ),
    /// Select a literal local path without a backend request.
    SelectDraftFile(std::path::PathBuf),
}

pub(super) enum Completion {
    Response(ChannelResponse),
    AttachmentSupport(AttachmentSpanSupport),
    Role(RoleResponse),
    Image(Option<chat_images::Loaded>),
    File(AttachmentId, attachment_desktop::Receipt),
    /// Result of validating an explicitly entered local path.
    DraftFile(super::composer_files::DraftFile),
    History {
        entries: Vec<view::Entry>,
        older: bool,
        supports_attachment_spans: bool,
    },
}

impl Job {
    pub(super) fn run(self, endpoint: &transport::Endpoint, wake: impl Fn()) -> Result<Completion> {
        let request = match self {
            Self::Upload(job) => job.prepare_post(endpoint, wake)?,
            Self::AttachmentSupport(channel_id) => {
                let payload = endpoint.checked_payload(Operation::Channels {
                    request: ChannelRequest::History {
                        channel_id: channel_id.clone(),
                        before: None,
                        after: None,
                        limit: 1,
                        supports_file_attachments: true,
                        supports_attachment_spans: true,
                        supports_events: true,
                    },
                })?;
                let Payload::Channels(ChannelResponse::History {
                    cursor,
                    supports_attachment_spans,
                    ..
                }) = payload
                else {
                    bail!("unexpected attachment support response");
                };
                ensure!(
                    cursor.channel_id == channel_id,
                    "attachment support response was for another channel"
                );
                return Ok(Completion::AttachmentSupport(
                    AttachmentSpanSupport::from_advertisement(supports_attachment_spans),
                ));
            }
            Self::Request(request) => request,
            Self::Role(request) => {
                return super::roles_ui::request(endpoint, request).map(Completion::Role);
            }
            Self::File(channel, file, action, cancel) => {
                let receipt = attachment_desktop::run(endpoint, &channel, &file, action, &cancel)?;
                return Ok(Completion::File(file.id, receipt));
            }
            Self::Image(channel, attachment, request, cancel) => {
                return chat_images::load(endpoint, channel, attachment, request, &cancel)
                    .map(Completion::Image);
            }
            Self::SelectDraftFile(path) => {
                return super::composer_files::DraftFile::select(&path).map(Completion::DraftFile);
            }
        };
        let Payload::Channels(response) =
            endpoint.checked_payload(Operation::Channels { request })?
        else {
            return Err(transport::mark_outcome_unknown(anyhow::anyhow!(
                "endpoint returned a non-channel response"
            )));
        };
        Ok(match response {
            ChannelResponse::History {
                messages,
                next_before,
                supports_attachment_spans,
                ..
            } => Completion::History {
                entries: {
                    let copy = CopyAction::for_endpoint(endpoint);
                    messages
                        .into_iter()
                        .map(|message| view::Entry::new(copy, message))
                        .collect()
                },
                older: next_before.is_some(),
                supports_attachment_spans,
            },
            response => Completion::Response(response),
        })
    }
}
// Input dispatch is stack-only; a submitted request is moved directly into its worker.
#[allow(clippy::large_enum_variant)]
pub(super) enum Effect {
    None,
    Notify(&'static str),
    Submit(JobKind, Job),
    /// Fill the screen with one running widget.
    MaximizeWidget(super::inline_widget::Key),
}

/// An exact channel message to reveal.
pub(super) struct Jump {
    pub workspace: String,
    pub channel: ChannelId,
    pub message: MessageId,
    pub sequence: u64,
}

/// A one-shot completion notification for the app that owns this chat.
pub(super) enum Feedback {
    Toast(String),
    Failure {
        summary: Cow<'static, str>,
        error: anyhow::Error,
        /// Operation-specific wording for a lost receipt, when the default advice doesn't fit.
        unknown_summary: Option<&'static str>,
    },
}

impl Feedback {
    fn failure(summary: &'static str, error: anyhow::Error) -> Self {
        Self::Failure {
            summary: Cow::Borrowed(summary),
            error,
            unknown_summary: None,
        }
    }

    fn coordinator_updated(grant: Option<RoleGrant>) -> Self {
        Self::Toast(match grant {
            Some(grant) => format!("Coordinator set to {}", safe_text(&grant.display_name)),
            None => "Coordinator cleared".into(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum AttachmentSpanSupport {
    #[default]
    Unknown,
    Legacy,
    Supported,
}

impl AttachmentSpanSupport {
    fn from_advertisement(supported: bool) -> Self {
        if supported {
            Self::Supported
        } else {
            Self::Legacy
        }
    }
}

/// The user's Yes to a join request, until it and any save it overlaps are settled.
struct Joining {
    channel: ChannelId,
    overlaps_write: bool,
    answer: Option<(Participant, chat_controls::JoinOutcome)>,
}

#[derive(Default)]
pub(super) struct Chat {
    // A Chat belongs to one App and registered endpoint runtime; reconnect constructs a new App.
    attachment_span_support: AttachmentSpanSupport,
    waiting_attachment_send: Option<(DraftTarget, u64)>,
    catalog: HashMap<ChannelId, ChannelSummary>,
    catalog_ready: bool,
    /// The sidebar lines changed since they were last published.
    lines_changed: bool,
    catalog_error: Option<String>,
    workspace: Option<String>,
    /// Content rows of the composed pane, once known.
    rows: Option<u16>,
    active: Option<Active>,
    recent_history: VecDeque<(ChannelId, History)>,
    selected: HashMap<String, ChannelId>,
    ids: Vec<ChannelId>,
    channel_chooser: bool,
    members_scroll: Option<usize>,
    rail_members_scroll: usize,
    rail_width: Option<u16>,
    channels_height: Option<u16>,
    divider_drag: Option<bkpr_protocol::Axis>,
    picker: Option<(Picker, usize)>,
    candidates: Roster,
    workspace_epoch: u64,
    roster_revision: u64,
    roles_enabled: Option<bool>,
    list_cursor: usize,
    drafts: HashMap<ChannelId, Draft>,
    sends: HashMap<ChannelId, Send>,
    pending: HashMap<String, JobKind>,
    epoch: u64,
    next: u64,
    editor: Option<Editor>,
    joins: Vec<Joining>,
    path_prompt: Option<(PathTarget, path_form::PathForm)>,
    copy_action: CopyAction,
    downloads: Option<&'static download_paths::Directory>,
    file_cursor: Option<usize>,
    paint: Paint,
    images: chat_images::Cache,
    image_cancels: HashMap<u64, CancellationToken>,
    file_guard: Option<DropGuard>,
    existing_destination: Option<(u64, AttachmentId, std::path::PathBuf)>,
    transports: Vec<bkpr_tui_framework::PreparedTransport>,
    images_wanted: Vec<chat_images::ImageWant>,
    mark: Option<(ChannelId, u64)>,
}

impl Chat {
    /// Bind file actions to this session and the physical client's Downloads directory.
    pub(super) fn new(endpoint: &transport::Endpoint) -> Self {
        Self {
            copy_action: CopyAction::for_endpoint(endpoint),
            downloads: download_paths::directory(),
            paint: Paint::with_widget(endpoint),
            ..Self::default()
        }
    }

    fn choose_download_path(&mut self, channel: ChannelId, file: AttachmentDescriptor) {
        let replace = self
            .existing_destination
            .take()
            .filter(|(epoch, id, _)| *epoch == self.epoch && *id == file.id)
            .map(|(_, _, path)| path);
        let (title, button, value, replace) = if let Some(value) = replace
            .as_deref()
            .and_then(|path| download_paths::replacement_text(path, self.downloads))
        {
            (
                "Destination exists on this client",
                "Replace file",
                value.to_owned(),
                replace,
            )
        } else {
            (
                self.copy_action.dialog_title(),
                self.copy_action.button().name,
                download_paths::suggested_name(&file).into(),
                None,
            )
        };
        let mut form = path_form::PathForm::new(title, button, value);
        if let Some(base) = self.downloads {
            form = form.with_base(base.path());
        }
        self.cancel_button_press();
        self.path_prompt = Some((
            PathTarget::Download {
                epoch: self.epoch,
                channel,
                file,
                replace,
            },
            form,
        ));
        self.redraw();
    }

    fn file_job(
        &mut self,
        channel: ChannelId,
        file: AttachmentDescriptor,
        action: attachment_desktop::Action,
    ) -> Effect {
        if self.file_guard.is_some() {
            return Effect::Notify("Another file action is in progress");
        }
        let cancel = CancellationToken::new();
        self.file_guard = Some(cancel.clone().drop_guard());
        self.redraw();
        Effect::Submit(
            JobKind::File { epoch: self.epoch },
            Job::File(channel, file, action, cancel),
        )
    }

    /// Cancel any posted-file operation for this attachment before draining its worker.
    pub(super) fn cancel_file_action(&mut self) {
        self.file_guard.take();
    }

    /// Whether this receipt belongs to a posted-file action rather than a channel write.
    pub(super) fn is_file_action(&self, key: &str) -> bool {
        matches!(self.pending.get(key), Some(JobKind::File { .. }))
    }

    /// Whether a posted card, rather than the composer, owns chat keyboard input.
    pub(super) fn card_focused(&self) -> bool {
        self.file_focused()
    }

    pub(super) fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    pub(super) fn visible(&self) -> bool {
        self.workspace.is_some()
    }

    pub(super) fn dialog_open(&self) -> bool {
        self.editor_open() || self.channel_chooser
    }

    pub(super) fn is_attending(&self) -> bool {
        self.visible() && !self.dialog_open() && self.members_scroll.is_none()
    }

    pub(super) fn channel(&self, workspace: &str, channel: &ChannelId) -> Option<&ChannelSummary> {
        self.catalog
            .get(channel)
            .filter(|entry| entry.workspace_id == workspace)
    }

    pub(super) fn contains_channel(&self, workspace: &str, channel: &ChannelId) -> bool {
        self.channel(workspace, channel).is_some()
    }

    pub(super) fn rendered(&self, channel: &ChannelId, message: &MessageId, sequence: u64) -> bool {
        self.paint.rendered.contains(&sequence)
            && self.active.as_ref().is_some_and(|active| {
                active.id == *channel
                    && active.history.entries.iter().any(|entry| {
                        entry.sequence() == sequence && entry.message.message.id == *message
                    })
            })
    }

    pub(super) fn summary(&self) -> Option<&ChannelSummary> {
        self.catalog.get(&self.active.as_ref()?.id)
    }

    pub(super) fn open(&mut self, workspace: String) {
        if self.workspace.as_ref() == Some(&workspace) {
            self.set_channel_chooser(false);
            self.set_members(false);
            self.redraw();
            return;
        }
        self.close();
        self.workspace = Some(workspace);
        self.refresh_channels();
    }

    pub(super) fn close(&mut self) {
        if self.workspace.is_none() {
            return;
        }
        self.retain_active_history();
        self.picker = None;
        self.workspace = None;
        self.candidates = Roster::default();
        self.workspace_epoch = self.workspace_epoch.wrapping_add(1);
        self.channel_chooser = false;
        self.members_scroll = None;
        self.editor = None;
        self.path_prompt = None;
        self.file_cursor = None;
        self.hide_previews();
        self.cancel_file_action();
        self.mark = None;
        self.hover_channel(None);
        self.paint.invalidate_hits();
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// End the current preview visit without discarding immutable cached results.
    /// Also ends running widgets.
    pub(super) fn hide_previews(&mut self) {
        self.widgets().retire_all();
        self.images.start_frame();
        self.images_wanted.clear();
        self.cancel_stale_image_jobs();
        self.redraw();
    }

    /// Cancel pending image flights that no longer match the painted demand.
    pub(super) fn cancel_stale_image_jobs(&mut self) {
        let active = self.active.as_ref().map(|active| &active.id);
        let stale: Vec<_> = self
            .pending
            .values()
            .filter_map(|kind| {
                let JobKind::Image {
                    channel,
                    attachment,
                    request,
                    flight,
                } = kind
                else {
                    return None;
                };
                let wanted = active == Some(channel)
                    && self
                        .images_wanted
                        .iter()
                        .any(|want| want.attachment == *attachment && want.request == *request);
                (!wanted).then(|| (*flight, channel.clone(), attachment.clone(), *request))
            })
            .collect();
        for (flight, channel, attachment, request) in stale {
            if let Some(cancel) = self.image_cancels.remove(&flight) {
                cancel.cancel();
            }
            self.images
                .cancel(&channel, &attachment, request.class(), flight);
        }
    }

    /// Drop the popups that belong to keyboard focus.
    pub(super) fn dismiss_transients(&mut self) {
        self.set_channel_chooser(false);
        if self.picker.is_some() {
            self.dismiss_picker();
        }
    }

    pub(super) fn jump(&mut self, target: Jump) {
        let Jump {
            workspace,
            channel,
            message,
            sequence,
        } = target;
        self.open(workspace);
        self.select(channel.clone());
        let known_tail = self
            .summary()
            .map_or(sequence, |summary| summary.last_sequence);
        if let Some(active) = &mut self.active
            && active.id == channel
        {
            active.history = History {
                load: Some(Load::Jump {
                    message,
                    sequence,
                    known_tail,
                }),
                ..History::default()
            };
            active.members = Roster::default();
            active.invite_choices = None;
            self.cancel_file_action();
            self.epoch = self.epoch.wrapping_add(1);
            self.paint.invalidate_hits();
        }
    }

    pub(super) fn replace_catalog(&mut self, catalog: HashMap<ChannelId, ChannelSummary>) {
        self.lines_changed = true;
        for entry in catalog.values() {
            self.release_archived_draft_files(entry);
        }
        self.recent_history
            .retain(|(id, _)| catalog.contains_key(id));
        self.catalog = catalog;
        self.catalog_ready = true;
        self.catalog_error = None;
        self.refresh_channels();
        self.redraw();
    }

    pub(super) fn reset_catalog(&mut self) {
        self.invalidate_roster();
        self.replace_catalog(HashMap::new());
        self.catalog_ready = false;
    }

    pub(super) fn catalog_error(&mut self, error: &anyhow::Error) {
        self.catalog_error = Some(error_text(error));
        self.lines_changed = true;
        self.redraw();
    }

    pub(super) fn upsert(&mut self, summary: ChannelSummary) {
        let (rebuild, projected) = self.update_catalog_entry(summary);
        self.refresh_catalog_projection(rebuild, projected);
    }

    /// Apply ordered catalog changes and refresh the channel projection once per page.
    pub(super) fn apply_catalog_changes(&mut self, changes: Vec<ChannelCatalogChange>) {
        let (mut rebuild, mut projected) = (false, false);
        for change in changes {
            match change {
                ChannelCatalogChange::Upsert { channel } => {
                    let (list, visible) = self.update_catalog_entry(channel);
                    rebuild |= list;
                    projected |= visible;
                }
                ChannelCatalogChange::WorkspaceClosed { workspace_id } => {
                    self.workspace_closed(&workspace_id);
                }
            }
        }
        self.refresh_catalog_projection(rebuild, projected);
    }

    fn update_catalog_entry(&mut self, mut summary: ChannelSummary) -> (bool, bool) {
        let old = self.catalog.get(&summary.id);
        if let Some(previous) = old {
            summary.last_sequence = summary.last_sequence.max(previous.last_sequence);
            summary.read_through = summary.read_through.max(previous.read_through);
        }
        let rebuild = old.is_none_or(|old| {
            old.name != summary.name
                || old.workspace_id != summary.workspace_id
                || old.direct != summary.direct
                || old.role_thread != summary.role_thread
        });
        self.lines_changed |= rebuild
            || old.is_none_or(|old| {
                old.unread_attention != summary.unread_attention
                    || old.unread_attention_count != summary.unread_attention_count
            });
        let projected = self.workspace() == Some(summary.workspace_id.as_str());
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.id == summary.id)
            && old.is_some_and(|old| {
                old.membership != summary.membership || old.role_thread != summary.role_thread
            })
        {
            self.picker = None;
            self.invalidate_roster();
        }
        if let Some(form) = self.channel_form(&summary.id) {
            form.mode_changed(summary.membership);
        }
        self.release_archived_draft_files(&summary);
        self.catalog.insert(summary.id.clone(), summary);
        (rebuild && projected, projected)
    }

    fn release_archived_draft_files(&mut self, summary: &ChannelSummary) {
        if summary.role_thread.is_some_and(|thread| thread.archived)
            && let Some(draft) = self.drafts.get_mut(&summary.id)
            && !draft.files.is_empty()
        {
            draft.clear_attachments();
            if self
                .active
                .as_ref()
                .is_some_and(|active| active.id == summary.id)
            {
                self.file_cursor = None;
                self.invalidate_file_buttons();
            }
        }
    }

    fn refresh_catalog_projection(&mut self, rebuild: bool, projected: bool) {
        if rebuild {
            self.refresh_channels();
        }
        if projected {
            self.redraw();
        }
    }

    pub(super) fn workspace_closed(&mut self, workspace: &str) {
        if self.workspace() == Some(workspace) {
            self.close();
        }
        self.selected.remove(workspace);
        self.drafts.retain(|id, _| {
            self.catalog
                .get(id)
                .is_none_or(|entry| entry.workspace_id != workspace)
        });
        self.recent_history.retain(|(id, _)| {
            self.catalog
                .get(id)
                .is_some_and(|entry| entry.workspace_id != workspace)
        });
        self.catalog
            .retain(|_, entry| entry.workspace_id != workspace);
        self.lines_changed = true;
    }

    /// The sidebar line of every workspace with channels, if any changed since
    /// the last call.
    pub(super) fn take_lines(&mut self) -> Option<ChatLines> {
        std::mem::take(&mut self.lines_changed).then(|| self.lines())
    }

    fn lines(&self) -> ChatLines {
        #[derive(Default)]
        struct Unread<'a> {
            attention: Vec<&'a ChannelSummary>,
            first: Option<&'a ChannelSummary>,
        }
        let mut workspaces = HashMap::<&str, Unread>::new();
        for channel in self.catalog.values() {
            let entry = workspaces.entry(&channel.workspace_id).or_default();
            if entry
                .first
                .is_none_or(|first| channel_order(channel) < channel_order(first))
            {
                entry.first = Some(channel);
            }
            if channel.unread_attention {
                entry.attention.push(channel);
            }
        }
        let catalog = match &self.catalog_error {
            Some(error) => ChatCatalog::Unavailable(error.clone()),
            None if self.catalog_ready => ChatCatalog::Ready,
            None => ChatCatalog::Loading,
        };
        let workspaces = workspaces
            .into_iter()
            .map(|(workspace, unread)| {
                let line = if self.catalog_error.is_some() {
                    ChatLine {
                        channel: "Channels unavailable".into(),
                        ..ChatLine::default()
                    }
                } else if unread.attention.is_empty() {
                    let selected = self
                        .selected
                        .get(workspace)
                        .filter(|id| id.0.is_empty() || self.catalog.contains_key(*id));
                    ChatLine {
                        channel: match (selected, unread.first) {
                            (Some(id), _) => view::channel_label(id, self.catalog.get(id)),
                            (None, Some(first)) => view::channel_label(&first.id, Some(first)),
                            (None, None) => String::new(),
                        },
                        ..ChatLine::default()
                    }
                } else {
                    Self::attention_line(unread.attention)
                };
                (workspace.to_owned(), line)
            })
            .collect();
        ChatLines {
            catalog,
            workspaces,
        }
    }

    fn attention_line(mut unread: Vec<&ChannelSummary>) -> ChatLine {
        unread.sort_unstable_by_key(|channel| channel_order(channel));
        let channels: Vec<_> = unread
            .into_iter()
            .map(|channel| ChannelAttention {
                name: view::channel_label(&channel.id, Some(channel)),
                posts: NonZeroU32::new(channel.unread_attention_count),
            })
            .collect();
        let posts = attention_posts(&channels);
        let (channel, attention) = match (channels.as_slice(), posts) {
            ([only], None) => (only.name.clone(), "needs attention".into()),
            ([only], Some(1)) => (only.name.clone(), "1 needs attention".into()),
            ([only], Some(posts)) => (only.name.clone(), format!("{posts} need attention")),
            (several, None) => (
                String::new(),
                format!("{} channels need attention", several.len()),
            ),
            (several, Some(posts)) => (
                String::new(),
                format!("{posts} need attention · {} channels", several.len()),
            ),
        };
        ChatLine {
            channel,
            attention: Some(attention),
            channels,
        }
    }

    fn vacant_id() -> ChannelId {
        ChannelId(String::new())
    }

    fn refresh_channels(&mut self) {
        let Some(workspace) = &self.workspace else {
            return;
        };
        self.ids.clear();
        self.ids.extend(
            self.catalog
                .values()
                .filter(|entry| entry.workspace_id == *workspace)
                .map(|entry| entry.id.clone()),
        );
        self.ids.sort_unstable_by(|left, right| {
            let left = &self.catalog[left];
            let right = &self.catalog[right];
            channel_order(left).cmp(&channel_order(right))
        });
        if !self.ids.iter().any(|id| self.live_coordinator(id)) {
            self.ids.push(Self::vacant_id());
        }
        let selection = self
            .selected
            .get(workspace)
            .filter(|id| id.0.is_empty() || self.catalog.contains_key(*id))
            .or_else(|| self.ids.iter().find(|id| !id.0.is_empty()))
            .cloned();
        if let Some(id) = selection {
            let id = if id.0.is_empty() {
                self.ids
                    .iter()
                    .find(|candidate| self.live_coordinator(candidate))
                    .cloned()
                    .unwrap_or_else(Self::vacant_id)
            } else {
                id
            };
            self.select(id);
        } else {
            self.active = None;
            self.cancel_file_action();
            self.members_scroll = None;
            self.epoch = self.epoch.wrapping_add(1);
            self.paint.invalidate_hits();
        }
    }

    fn live_coordinator(&self, id: &ChannelId) -> bool {
        self.catalog
            .get(id)
            .is_some_and(|channel| channel.role_thread.is_some_and(|thread| !thread.archived))
    }

    fn select(&mut self, id: ChannelId) {
        let Some(workspace) = &self.workspace else {
            return;
        };
        if !id.0.is_empty() && !self.contains_channel(workspace, &id) {
            return;
        }
        if self.active.as_ref().is_some_and(|active| active.id == id) {
            return;
        }
        let selection = if self.live_coordinator(&id) {
            Self::vacant_id()
        } else {
            id.clone()
        };
        if self.selected.insert(workspace.clone(), selection.clone()) != Some(selection) {
            self.lines_changed = true;
        }
        self.retain_active_history();
        self.list_cursor = self
            .ids
            .iter()
            .position(|candidate| *candidate == id)
            .unwrap_or(0);
        let mut active = Active::new(id);
        self.picker = None;
        if let Some(index) = self
            .recent_history
            .iter()
            .position(|(id, _)| *id == active.id)
        {
            active.history = self.recent_history.remove(index).expect("cached history").1;
        }
        self.active = Some(active);
        self.rail_members_scroll = 0;
        self.members_scroll = None;
        self.editor = None;
        self.path_prompt = None;
        self.file_cursor = None;
        self.hide_previews();
        self.cancel_file_action();
        self.mark = None;
        self.paint.invalidate_hits();
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn retain_active_history(&mut self) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        if let Some(draft) = self.drafts.get_mut(&active.id) {
            draft.completion = None;
        }
        if active.history.loaded {
            // In-flight reads belong to the old selection epoch. Catalog catch-up
            // resumes from the retained tail once this channel is selected again.
            active.history.load = None;
            active.history.error = None;
            active.history.visible_through = 0;
            self.recent_history.push_front((active.id, active.history));
            self.recent_history.truncate(3);
        }
    }

    pub(super) fn set_channel_chooser(&mut self, open: bool) {
        if self.channel_chooser == open {
            return;
        }
        self.channel_chooser = open;
        self.picker = None;
        self.hover_channel(None);
        if open {
            self.list_cursor = self
                .active
                .as_ref()
                .and_then(|active| self.ids.iter().position(|id| *id == active.id))
                .unwrap_or(0);
        }
        self.paint.invalidate_hits();
        self.redraw();
    }

    fn set_members(&mut self, open: bool) {
        if self.members_scroll.is_some() == open {
            return;
        }
        if open {
            let Some(active) = &mut self.active else {
                return;
            };
            if let Some(draft) = self.drafts.get_mut(&active.id) {
                draft.completion = None;
            }
            self.set_channel_chooser(false);
        }
        self.picker = None;
        self.members_scroll = open.then_some(0);
        self.paint.invalidate_hits();
        self.redraw();
    }

    pub(super) fn set_roles_enabled(&mut self, enabled: bool) {
        if self.roles_enabled != Some(enabled) {
            self.roles_enabled = Some(enabled);
            self.invalidate_roster();
        }
    }

    pub(super) fn begin_divider_drag(&mut self, point: (u16, u16)) -> bool {
        self.divider_drag = self.divider(point).map(|(_, axis)| axis);
        self.divider_drag.is_some()
    }

    pub(super) fn divider(
        &self,
        point: (u16, u16),
    ) -> Option<(bkpr_tui_framework::Rect, bkpr_protocol::Axis)> {
        if self.visible() {
            self.paint.divider(point)
        } else {
            None
        }
    }

    pub(super) fn update_divider_drag(&mut self, point: (u16, u16), release: bool) {
        let Some(axis) = self.divider_drag else {
            return;
        };
        if release {
            self.divider_drag = None;
        }
        let rect = self.geometry();
        let (slot, value) = match axis {
            bkpr_protocol::Axis::Horizontal => {
                (&mut self.rail_width, point.0.saturating_sub(rect.x))
            }
            bkpr_protocol::Axis::Vertical => {
                (&mut self.channels_height, point.1.saturating_sub(rect.y))
            }
        };
        if *slot != Some(value) {
            *slot = Some(value);
            self.redraw();
        }
    }

    pub(super) fn invalidate_roster(&mut self) {
        self.candidates = Roster::default();
        self.roster_revision = self.roster_revision.wrapping_add(1);
        if let Some(editor) = &mut self.editor {
            editor.form.members_changed();
        }
        if let Some(active) = &mut self.active {
            if let Some(draft) = self.drafts.get_mut(&active.id) {
                draft.invalidate_completion();
            }
            active.members = Roster::default();
            active.invite_choices = None;
            if let Some((_, cursor)) = &mut self.picker {
                *cursor = 0;
            }
            self.invalidate_roster_hits();
            self.redraw();
        }
    }

    fn scroll_members(&mut self, delta: isize) {
        if let Some(scroll) = &mut self.members_scroll {
            *scroll = scroll
                .saturating_add_signed(delta)
                .min(self.paint.members_max_scroll());
            self.redraw();
        }
    }

    fn can_show_members(channel: &ChannelSummary, roles_enabled: Option<bool>) -> bool {
        !channel.direct || roles_enabled == Some(true)
    }

    fn can_manage(channel: &ChannelSummary) -> bool {
        !channel.direct && channel.role_thread.is_none()
    }

    fn can_write(channel: &ChannelSummary) -> bool {
        channel
            .role_thread
            .map_or(!channel.direct, |thread| !thread.archived)
    }

    fn may_write(&self, read_only: bool) -> bool {
        !read_only && self.summary().is_some_and(Self::can_write)
    }

    /// The current channel takes text here, and its composer is on screen.
    fn writable(&self, read_only: bool) -> bool {
        self.may_write(read_only) && self.composer_fits()
    }

    /// Record the height that the next frame gives this chat.
    pub(super) fn observe_rows(&mut self, rows: u16) {
        self.rows = Some(rows);
    }

    /// A notified message is still being loaded into the current channel.
    pub(super) fn jumping(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| matches!(active.history.load, Some(Load::Jump { .. })))
            || self.pending.values().any(|kind| {
                matches!(kind, JobKind::History { epoch, load: Load::Jump { .. } }
                    if *epoch == self.epoch)
            })
    }

    fn draft(&mut self) -> Option<&mut Draft> {
        Some(
            self.drafts
                .entry(self.active.as_ref()?.id.clone())
                .or_default(),
        )
    }

    pub(super) fn accepts_draft_paste(&self, read_only: bool) -> bool {
        self.is_attending()
            && !self.file_focused()
            && self.writable(read_only)
            && self
                .active
                .as_ref()
                .is_some_and(|active| !self.sends.contains_key(&active.id))
    }

    pub(super) fn paste(&mut self, text: &str, read_only: bool) {
        if let Some((target, prompt)) = &mut self.path_prompt {
            if target.editable(read_only) {
                prompt.paste(text);
            }
        } else if let Some(editor) = &mut self.editor {
            if !read_only {
                editor.form.paste(text);
            }
        } else if self.accepts_draft_paste(read_only)
            && let Some(draft) = self.draft()
        {
            draft.paste(text);
        }
    }

    pub(super) fn editor_open(&self) -> bool {
        self.editor.is_some() || self.path_prompt.is_some()
    }

    pub(super) fn path_prompt_size(&self, max: bkpr_protocol::Size) -> Option<bkpr_protocol::Size> {
        let (_, prompt) = self.path_prompt.as_ref()?;
        Some(prompt.preferred_size(max))
    }

    pub(super) fn editor_height(&self, width: u16, read_only: bool) -> Option<u16> {
        Some(
            self.editor
                .as_ref()?
                .form
                .preferred_height(width, !read_only),
        )
    }

    pub(super) fn close_editor(&mut self) {
        if self.editor_open() {
            self.editor = None;
            self.path_prompt = None;
            self.redraw();
        }
    }

    fn channel_form(&mut self, channel: &ChannelId) -> Option<&mut chat_controls::Editor> {
        self.editor
            .as_mut()
            .map(|editor| &mut editor.form)
            .filter(|form| form.channel_id() == Some(channel))
    }

    /// Hold membership saves of any editor on `channel` while the user's Yes is being confirmed.
    pub(super) fn join_started(&mut self, channel: &ChannelId) {
        self.joins.push(Joining {
            channel: channel.clone(),
            overlaps_write: self.membership_write_pending(channel),
            answer: None,
        });
        if let Some(form) = self.channel_form(channel) {
            form.join_started();
        }
    }

    /// Record how the one outstanding Yes ended, then release every hold that is settled.
    pub(super) fn join_finished(
        &mut self,
        participant: Participant,
        outcome: chat_controls::JoinOutcome,
    ) {
        if let Some(join) = self.joins.iter_mut().find(|join| join.answer.is_none()) {
            join.answer = Some((participant, outcome));
            self.settle_joins();
        }
    }

    /// Release a channel's hold once none of its joins waits for an answer or an earlier save.
    fn settle_joins(&mut self) {
        let held: Vec<_> = self
            .joins
            .iter()
            .filter(|join| {
                join.answer.is_none()
                    || join.overlaps_write && self.membership_write_pending(&join.channel)
            })
            .map(|join| join.channel.clone())
            .collect();
        for join in self
            .joins
            .extract_if(.., |join| !held.contains(&join.channel))
            .collect::<Vec<_>>()
        {
            let (participant, mut outcome) = join.answer.expect("answered join");
            if join.overlaps_write {
                // Either of the two could have committed last.
                outcome = chat_controls::JoinOutcome::Unknown;
            }
            if let Some(form) = self.channel_form(&join.channel) {
                form.join_finished(&participant, outcome);
            }
        }
    }

    fn membership_write_pending(&self, channel: &ChannelId) -> bool {
        self.pending.values().any(|kind| {
            matches!(kind, JobKind::EditorWrite { members_of: Some(id), .. } if id == channel)
        })
    }

    pub(super) fn cancel_editor_press(&mut self) {
        if let Some(editor) = &mut self.editor {
            editor.form.cancel_press();
        }
        if let Some((_, prompt)) = &mut self.path_prompt {
            prompt.cancel_press();
        }
    }

    pub(super) fn paint_editor(
        &mut self,
        surfaces: chat_controls::EditorSurfaces<'_>,
        theme: &bkpr_tui_framework::Theme,
        read_only: bool,
        graphics: &crate::chrome_graphics::ChromeGraphics,
    ) -> Option<bkpr_tui_framework::Rect> {
        if let Some((target, prompt)) = &mut self.path_prompt {
            let size = surfaces.effects.size;
            prompt.paint(
                surfaces.surface,
                size,
                theme,
                graphics,
                target.editable(read_only),
            );
            return None;
        }
        self.editor
            .as_mut()?
            .form
            .paint(surfaces, theme, !read_only, Some(graphics))
    }

    pub(super) fn editor_mouse(
        &mut self,
        mouse: termwiz::input::MouseEvent,
        action: bkpr_protocol::MouseAction,
        button: bkpr_protocol::MouseButton,
        read_only: bool,
    ) -> Effect {
        if let Some((target, prompt)) = &mut self.path_prompt {
            let action = prompt.mouse(mouse, action, button, target.editable(read_only));
            return self.path_action(action, read_only);
        }
        let Some(editor) = &mut self.editor else {
            return Effect::None;
        };
        let action = editor.form.mouse(mouse, action, button, !read_only);
        self.editor_action(action)
    }

    fn activate_button(&mut self, hit: Hit, read_only: bool) {
        if self.editor_open() {
            return;
        }
        match hit {
            Hit::Create if self.supports(ChatAction::Create, read_only) => self.start_editor(true),
            Hit::Manage if self.supports(ChatAction::Manage, read_only) => self.start_editor(false),
            Hit::Members if self.supports(ChatAction::Members, read_only) => {
                self.set_members(self.members_scroll.is_none());
            }
            Hit::MemberBack => self.set_members(false),
            Hit::Assign => self.toggle_picker(Picker::Assign, read_only),
            Hit::Invite => self.toggle_picker(Picker::Invite, read_only),
            _ => {}
        }
    }

    fn current_draft(&self) -> Option<&Draft> {
        self.drafts.get(&self.active.as_ref()?.id)
    }

    fn active_file_count(&self) -> usize {
        self.current_draft().map_or(0, |draft| draft.files.len())
    }

    fn move_file_cursor(&mut self, delta: isize) {
        if let Some(last) = self.active_file_count().checked_sub(1) {
            let next = Some(self.file_cursor.map_or_else(
                || if delta < 0 { last } else { 0 },
                |index| index.saturating_add_signed(delta).min(last),
            ));
            if next != self.file_cursor {
                self.file_cursor = next;
                self.cancel_button_press();
                self.redraw();
            }
        }
    }

    fn draft_file_removal(&self, index: usize, read_only: bool) -> Option<ComposerEdit<'static>> {
        if !self.can_target_draft(read_only) {
            return None;
        }
        let file = self.current_draft()?.files.get(index)?;
        Some(ComposerEdit::RemoveFile(file.id))
    }

    fn remove_draft_file(&mut self, index: usize, read_only: bool) {
        if let Some(edit) = self.draft_file_removal(index, read_only)
            && let Some(target) = self.draft_target(read_only)
        {
            self.apply_composer_edits(&target, std::slice::from_ref(&edit));
        }
    }

    fn cancel_composer_upload(&mut self) {
        if self.cancel_upload() {
            self.redraw();
        }
    }

    fn start_attach(&mut self, read_only: bool) {
        if self.supports(ChatAction::Attach, read_only)
            && let Some(target) = self.draft_target(read_only)
        {
            self.cancel_button_press();
            self.path_prompt = Some((
                PathTarget::Select(target),
                path_form::PathForm::new("Attach local file", "Select file", String::new()),
            ));
            self.redraw();
        }
    }

    fn path_action(&mut self, action: path_form::Action, read_only: bool) -> Effect {
        match action {
            path_form::Action::None => Effect::None,
            path_form::Action::Close => {
                self.close_editor();
                Effect::None
            }
            path_form::Action::Submit(path) => {
                let Some((target, mut form)) = self.path_prompt.take() else {
                    return Effect::None;
                };
                self.redraw();
                match target {
                    PathTarget::Select(target) => {
                        if !self.is_current_draft_target(&target, read_only)
                            || !self.begin_stage(&target)
                        {
                            return Effect::None;
                        }
                        Effect::Submit(JobKind::SelectDraftFile(target), Job::SelectDraftFile(path))
                    }
                    PathTarget::Download {
                        epoch,
                        channel,
                        file,
                        replace,
                    } => {
                        if epoch != self.epoch
                            || self
                                .active
                                .as_ref()
                                .is_none_or(|active| active.id != channel)
                        {
                            return Effect::None;
                        }
                        let base = match download_paths::relative_base(&path, self.downloads) {
                            Ok(base) => base,
                            Err(error) => {
                                let value = path.into_os_string().into_string().unwrap_or_default();
                                form.reject(value, error);
                                self.path_prompt = Some((
                                    PathTarget::Download {
                                        epoch,
                                        channel,
                                        file,
                                        replace,
                                    },
                                    form,
                                ));
                                return Effect::None;
                            }
                        };
                        let path = if let Some(base) = base {
                            base.join(&path)
                        } else {
                            path
                        };
                        let overwrite = replace.as_deref() == Some(path.as_path());
                        self.file_job(
                            channel,
                            file,
                            attachment_desktop::Action::Download {
                                path,
                                overwrite,
                                create_base: base.and_then(download_paths::Directory::create_base),
                            },
                        )
                    }
                }
            }
        }
    }

    fn start_editor(&mut self, create: bool) {
        self.cancel_button_press();
        self.picker = None;
        self.redraw();
        self.set_channel_chooser(false);
        let form = if create {
            self.workspace.clone().map(chat_controls::Editor::create)
        } else {
            self.summary().and_then(chat_controls::Editor::manage)
        };
        self.editor = form.map(|mut form| {
            if self
                .joins
                .iter()
                .any(|join| form.channel_id() == Some(&join.channel))
            {
                form.join_started();
            }
            self.next = self.next.wrapping_add(1);
            Editor {
                token: self.next,
                form,
            }
        });
    }

    fn editor_action(&mut self, action: chat_controls::EditorAction) -> Effect {
        match action {
            chat_controls::EditorAction::None => Effect::None,
            chat_controls::EditorAction::Close => {
                self.close_editor();
                Effect::None
            }
            chat_controls::EditorAction::Submit(request) => {
                let editor = self.editor.as_ref().expect("active controls");
                let members_of = match &request {
                    ChannelRequest::SetMembership { channel_id, .. } => Some(channel_id.clone()),
                    _ => None,
                };
                Effect::Submit(
                    JobKind::EditorWrite {
                        token: editor.token,
                        members_of,
                    },
                    Job::Request(request),
                )
            }
        }
    }

    pub(super) fn context(&self) -> Context {
        if self.path_prompt.is_some() {
            Context::LocalPath
        } else if self.editor.is_some() {
            Context::ChatControls
        } else if self.members_scroll.is_some() {
            Context::ChatMembers
        } else if self.channel_chooser {
            Context::ChatChannels
        } else if let Some(action) = self.focused_file_action() {
            Context::ChatAttachment { action }
        } else if self.completing() {
            Context::ChatMention
        } else {
            Context::Chat
        }
    }

    pub(super) fn supports(&self, action: ChatAction, read_only: bool) -> bool {
        let send = self
            .active
            .as_ref()
            .and_then(|active| self.sends.get(&active.id));
        match action {
            ChatAction::Create => !read_only && self.catalog_ready && self.catalog_error.is_none(),
            ChatAction::FocusAttachment => self.files_visible(),
            ChatAction::Choose if self.file_focused() => true,
            ChatAction::Manage => !read_only && self.summary().is_some_and(Self::can_manage),
            ChatAction::Members => {
                !self.paint.has_member_rail()
                    && self
                        .summary()
                        .is_some_and(|channel| Self::can_show_members(channel, self.roles_enabled))
            }
            ChatAction::MarkRead => !read_only && self.active.is_some(),
            ChatAction::Attach => {
                self.can_target_draft(read_only)
                    && self.current_draft().is_none_or(|draft| {
                        draft.staging.is_none() && draft.files.len() < MAX_ATTACHMENTS
                    })
            }
            ChatAction::MoveFile(_) | ChatAction::RemoveFile => {
                self.can_target_draft(read_only)
                    && self.paint.file_rows_visible()
                    && match action {
                        ChatAction::RemoveFile => self
                            .file_cursor
                            .is_some_and(|index| index < self.active_file_count()),
                        _ => self.active_file_count() != 0,
                    }
            }
            ChatAction::CancelUpload => self.can_cancel_upload(read_only, self.upload_progress()),
            ChatAction::ConfirmPath => self
                .path_prompt
                .as_ref()
                .is_some_and(|(target, form)| form.can_submit(target.editable(read_only))),
            ChatAction::Retry => {
                self.may_write(read_only) && matches!(send, Some(Send::Unknown(_)))
            }
            ChatAction::Send => {
                self.can_target_draft(read_only)
                    && !self.completing()
                    && self
                        .current_draft()
                        .is_none_or(|draft| draft.staging.is_none())
            }
            ChatAction::Newline | ChatAction::Edit(_) => self.writable(read_only) && send.is_none(),
            ChatAction::Choose if !self.channel_chooser && self.completing() => {
                self.active.as_ref().is_some_and(|active| {
                    self.drafts.get(&active.id).is_some_and(|draft| {
                        draft
                            .choices(
                                active
                                    .mention_roster(&self.candidates, draft)
                                    .ready_entries(),
                                self.paint.completion_capacity(),
                            )
                            .any(|(_, _, chosen)| chosen)
                    })
                })
            }
            ChatAction::Choose => !self.ids.is_empty(),
            ChatAction::ChannelChooser => true,
            ChatAction::Back => self.context() != Context::Chat,
        }
    }

    fn assignment_pending(&self) -> bool {
        self.workspace.as_ref().is_some_and(|workspace| {
            self.pending
                .values()
                .any(|kind| matches!(kind, JobKind::AssignRole(owner) if owner == workspace))
        })
    }

    pub(super) fn assignment_selected(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.id.0.is_empty())
    }

    fn invite_pending(&self) -> bool {
        self.active.as_ref().is_some_and(|active| {
            self.pending
                .values()
                .any(|kind| matches!(kind, JobKind::Invite(channel) if channel == &active.id))
        })
    }

    fn can_picker(&self, picker: Picker, read_only: bool) -> bool {
        !read_only
            && self.roles_enabled == Some(true)
            && !self.editor_open()
            && !self.channel_chooser
            && self.catalog_ready
            && self.catalog_error.is_none()
            && match picker {
                Picker::Assign => self.assignment_selected() && !self.assignment_pending(),
                Picker::Invite => {
                    self.summary().is_some_and(|channel| {
                        !channel.direct
                            && channel.role_thread.is_none()
                            && channel.membership == MembershipMode::Explicit
                    }) && !self.invite_pending()
                }
            }
    }

    pub(super) fn picker_available(&self, read_only: bool) -> bool {
        let picker = if self.assignment_selected() {
            Picker::Assign
        } else {
            Picker::Invite
        };
        self.can_picker(picker, read_only) && self.paint.has_hit(picker.hit())
    }

    pub(super) fn picker_open(&self) -> bool {
        self.picker
            .is_some_and(|(picker, _)| self.paint.has_hit(picker.hit()))
    }

    fn dismiss_picker(&mut self) {
        self.picker = None;
        self.invalidate_picker_hits();
        self.redraw();
    }

    fn toggle_picker(&mut self, picker: Picker, read_only: bool) {
        if !self.can_picker(picker, read_only) || !self.paint.has_hit(picker.hit()) {
            return;
        }
        if self.picker.is_some_and(|(open, _)| open == picker) {
            self.dismiss_picker();
        } else {
            self.picker = Some((picker, 0));
            let active = self.active.as_mut().expect("picker owner");
            self.candidates.retry();
            if picker == Picker::Invite {
                active.members.retry();
                active.prepare_invite(&self.candidates);
            }
            self.redraw();
        }
    }

    fn move_picker(&mut self, delta: isize) {
        self.cancel_button_press();
        if let Some((picker, cursor)) = &mut self.picker
            && let Some(choices) = self
                .active
                .as_ref()
                .and_then(|active| picker.choices(active, &self.candidates))
        {
            let next = Dropdown::new(choices).move_by(*cursor, delta);
            if next != *cursor {
                *cursor = next;
                self.invalidate_picker_hits();
                self.redraw();
            }
        }
    }

    pub(super) fn cancel_divider_drag(&mut self) {
        self.divider_drag = None;
    }

    fn choose_picker(&mut self, index: usize, read_only: bool) -> Effect {
        let Some((picker, _)) = self.picker else {
            return Effect::None;
        };
        if !self.can_picker(picker, read_only) || !self.paint.has_hit(Hit::PickerOption(index)) {
            return Effect::None;
        }
        let active = self.active.as_mut().expect("picker owner");
        if picker.failed(active, &self.candidates) {
            self.candidates.retry();
            if picker == Picker::Invite {
                active.members.retry();
            }
            self.invalidate_picker_hits();
            self.redraw();
            return Effect::None;
        }
        let Some(target) = picker
            .choices(active, &self.candidates)
            .and_then(|choices| Dropdown::new(choices).value(index))
            .and_then(|index| self.candidates.entries[index].binding.clone())
        else {
            return Effect::None;
        };
        let effect = match picker {
            Picker::Assign => {
                let workspace_id = self.workspace.clone().expect("assignment owner");
                Effect::Submit(
                    JobKind::AssignRole(workspace_id.clone()),
                    Job::Role(RoleRequest::Set {
                        workspace_id,
                        role: WorkspaceRole::Coordinator,
                        target: Some(target),
                    }),
                )
            }
            Picker::Invite => {
                let channel_id = active.id.clone();
                Effect::Submit(
                    JobKind::Invite(channel_id.clone()),
                    Job::Request(ChannelRequest::InviteUser { channel_id, target }),
                )
            }
        };
        self.dismiss_picker();
        effect
    }

    pub(super) fn composer_input_edit<'a>(
        &self,
        event: &'a KeyEvent,
        read_only: bool,
    ) -> Option<ComposerEdit<'a>> {
        let context = self.context();
        if !matches!(context, Context::Chat | Context::ChatMention)
            || !self.can_target_draft(read_only)
        {
            return None;
        }
        match keyguide::lookup(context, event) {
            Some(Action::Chat(ChatAction::Newline)) => {
                Some(ComposerEdit::Insert("\n".into(), false))
            }
            Some(Action::Chat(ChatAction::Edit(edit))) => Some(ComposerEdit::Edit(edit)),
            Some(Action::Chat(ChatAction::RemoveFile))
                if self.supports(ChatAction::RemoveFile, read_only) =>
            {
                self.draft_file_removal(self.file_cursor?, read_only)
            }
            Some(Action::Chat(ChatAction::Choose)) if context == Context::ChatMention => {
                self.composer_completion_edit(None, read_only)
            }
            Some(Action::Navigate(navigation))
                if context == Context::ChatMention && self.paint.completion_capacity() > 0 =>
            {
                let active = self.active.as_ref()?;
                let draft = self.current_draft()?;
                let entries = active
                    .mention_roster(&self.candidates, draft)
                    .ready_entries();
                draft
                    .completion_focus(completion_delta(navigation), entries)
                    .map(ComposerEdit::FocusCompletion)
            }
            None => self.composer_key_edit(event),
            _ => None,
        }
    }

    fn composer_completion_edit(
        &self,
        index: Option<usize>,
        read_only: bool,
    ) -> Option<ComposerEdit<'static>> {
        if !self.can_target_draft(read_only) {
            return None;
        }
        let active = self.active.as_ref()?;
        let draft = self.current_draft()?;
        let entries = active
            .mention_roster(&self.candidates, draft)
            .ready_entries();
        let edit = draft.completion_edit(entries, self.paint.completion_capacity(), index)?;
        Some(ComposerEdit::Complete(Box::new(edit.into_owned())))
    }

    pub(super) fn checkpoint_composer_paste(
        &mut self,
        target: &DraftTarget,
    ) -> Option<PasteCheckpoint> {
        self.matching_draft(target)
            .map(|draft| draft.paste_checkpoint())
    }

    pub(super) fn finish_composer_text(
        &mut self,
        target: &DraftTarget,
        checkpoint: Option<PasteCheckpoint>,
        text: &str,
        edits: &[ComposerEdit<'_>],
    ) -> bool {
        let Some(draft) = self
            .matching_draft(target)
            .filter(|draft| draft.staging.is_some())
        else {
            return false;
        };
        if let Some(checkpoint) = checkpoint {
            draft.restore_paste_checkpoint(checkpoint);
        }
        let Some(anchor) = draft.staging else {
            return false;
        };
        let result = draft.paste_at_anchor(anchor, text);
        self.apply_composer_edits(target, edits);
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.id == target.channel)
        {
            self.invalidate_file_buttons();
            self.redraw();
        }
        if let Err(message) = result
            && self
                .matching_draft(target)
                .is_some_and(|draft| draft.completion_rejection().is_none())
        {
            self.draft_failure(target, message.into());
        }
        true
    }

    pub(super) fn apply_composer_edits(
        &mut self,
        target: &DraftTarget,
        edits: &[ComposerEdit<'_>],
    ) -> bool {
        if edits.is_empty() {
            return true;
        }
        let Some(draft) = self.matching_draft(target) else {
            return false;
        };
        let mut files = draft.files.len();
        let mut removed = false;
        let mut selection = None;
        for edit in edits {
            let slot = edit.apply(draft);
            if draft.files.len() != files {
                files = draft.files.len();
                selection = slot.and_then(|slot| files.checked_sub(1).map(|last| slot.min(last)));
                removed = true;
            }
        }
        if let Some(message) = draft.completion_rejection() {
            draft.error = Some(message.into());
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.id == target.channel)
        {
            if removed {
                self.file_cursor = selection;
                self.invalidate_file_buttons();
                self.redraw();
            } else {
                self.redraw_composer();
            }
        }
        true
    }

    pub(super) fn key(&mut self, event: &KeyEvent, read_only: bool) -> Effect {
        if let Some((target, prompt)) = &mut self.path_prompt {
            let action = prompt.key(event, target.editable(read_only));
            return self.path_action(action, read_only);
        }
        if self.picker_open() {
            match keyguide::lookup(Context::ChatDropdown, event) {
                Some(Action::Chat(ChatAction::Choose)) => {
                    let (_, cursor) = self.picker.expect("open picker");
                    return self.choose_picker(cursor, read_only);
                }
                Some(Action::Chat(ChatAction::Back)) => self.dismiss_picker(),
                Some(Action::Navigate(navigation)) => {
                    let page = self.paint.picker_page().max(1);
                    self.move_picker(match navigation {
                        Navigation::Previous => -1,
                        Navigation::Next => 1,
                        Navigation::First => isize::MIN,
                        Navigation::Last => isize::MAX,
                        Navigation::PagePrevious => -page,
                        Navigation::PageNext => page,
                    });
                }
                _ => {}
            }
            return Effect::None;
        }
        if let context @ Context::ChatAttachment { .. } = self.context() {
            match keyguide::lookup(context, event) {
                Some(Action::Chat(ChatAction::Choose)) => return self.activate_focused_file(),
                Some(Action::Chat(ChatAction::Back)) => self.blur_file(),
                Some(Action::Navigate(Navigation::Next)) => self.focus_file(true),
                Some(Action::Navigate(Navigation::Previous)) => self.focus_file(false),
                _ => {}
            }
            return Effect::None;
        }
        if self.picker_available(read_only) {
            let (picker, context) = if self.assignment_selected() {
                (Picker::Assign, Context::ChatAssignment)
            } else {
                (Picker::Invite, Context::ChatInvite)
            };
            if keyguide::lookup(context, event) == Some(Action::Chat(ChatAction::Choose)) {
                self.toggle_picker(picker, read_only);
                return Effect::None;
            }
        }
        if let Some(editor) = &mut self.editor {
            let action = editor.form.key(event, !read_only);
            return self.editor_action(action);
        }
        let action = keyguide::lookup_with(
            self.context(),
            event,
            |action| !matches!(action, Action::Chat(action) if !self.supports(action, read_only)),
        );
        match action {
            Some(Action::Chat(ChatAction::FocusAttachment)) => self.focus_file(true),
            Some(Action::Chat(ChatAction::ChannelChooser)) => {
                self.set_channel_chooser(!self.channel_chooser);
            }
            Some(Action::Chat(ChatAction::Back)) => {
                if self.members_scroll.is_some() {
                    self.set_members(false);
                    return Effect::None;
                }
                if self.channel_chooser {
                    self.set_channel_chooser(false);
                } else if self.completing() {
                    self.draft().unwrap().completion = None;
                    self.redraw_composer();
                }
            }
            Some(Action::Chat(ChatAction::Create)) => self.start_editor(true),
            Some(Action::Chat(ChatAction::Manage)) => self.start_editor(false),
            Some(Action::Chat(ChatAction::Members)) => {
                self.set_members(self.members_scroll.is_none())
            }
            Some(Action::Chat(ChatAction::MarkRead)) => {
                self.redraw();
                self.explicit_read();
            }
            Some(Action::Chat(ChatAction::Attach)) => self.start_attach(read_only),
            Some(Action::Chat(ChatAction::MoveFile(delta))) => self.move_file_cursor(delta.into()),
            Some(Action::Chat(ChatAction::RemoveFile)) => {
                if let Some(index) = self.file_cursor {
                    self.remove_draft_file(index, read_only);
                }
            }
            Some(Action::Chat(ChatAction::CancelUpload)) => {
                self.cancel_composer_upload();
            }
            Some(Action::Chat(action @ (ChatAction::Retry | ChatAction::Send))) => {
                self.redraw();
                return self.send(action == ChatAction::Retry, read_only);
            }
            Some(Action::Chat(ChatAction::Newline)) => {
                if let Some(draft) = self.draft() {
                    draft.insert("\n", false);
                    self.redraw_composer();
                }
            }
            Some(Action::Chat(ChatAction::Edit(edit))) => {
                if let Some(draft) = self.draft() {
                    let files = draft.files.len();
                    draft.edit(edit);
                    if draft.files.len() != files {
                        self.file_cursor = None;
                        self.invalidate_file_buttons();
                        self.redraw();
                    } else {
                        self.redraw_composer();
                    }
                }
            }
            Some(Action::Chat(ChatAction::Choose)) if !self.channel_chooser => {
                if let Some(active) = &self.active
                    && let Some(draft) = self.drafts.get_mut(&active.id)
                {
                    let entries = active
                        .mention_roster(&self.candidates, draft)
                        .ready_entries();
                    draft.select_mention(entries, self.paint.completion_capacity(), None);
                    self.redraw_composer();
                }
            }
            Some(Action::Chat(ChatAction::Choose)) => {
                if let Some(id) = self.ids.get(self.list_cursor).cloned() {
                    self.select(id);
                }
                self.set_channel_chooser(false);
            }
            Some(Action::History(HistoryAction::PageUp)) => {
                if self.members_scroll.is_some() {
                    self.scroll_members(-(self.paint.member_page_rows() as isize));
                    return Effect::None;
                }
                self.redraw();
                self.scroll(-(self.paint.page_rows().max(1) as isize));
            }
            Some(Action::History(HistoryAction::PageDown)) => {
                if self.members_scroll.is_some() {
                    self.scroll_members(self.paint.member_page_rows() as isize);
                    return Effect::None;
                }
                self.redraw();
                self.scroll(self.paint.page_rows().max(1) as isize);
            }
            Some(Action::History(HistoryAction::Live)) => {
                self.redraw();
                self.live_tail();
            }
            Some(Action::Navigate(navigation)) => self.navigate(navigation),
            _ if !self.channel_chooser
                && self.members_scroll.is_none()
                && self.writable(read_only) =>
            {
                self.composer_key(event)
            }
            _ => {}
        }
        Effect::None
    }

    fn navigate(&mut self, navigation: Navigation) {
        if self.members_scroll.is_some() {
            self.scroll_members(match navigation {
                Navigation::Previous => -1,
                Navigation::Next => 1,
                Navigation::First => isize::MIN,
                Navigation::Last => isize::MAX,
                _ => 0,
            });
            return;
        }
        if !self.channel_chooser {
            if let Some(active) = &self.active
                && self.paint.completion_capacity() > 0
                && let Some(draft) = self.drafts.get_mut(&active.id)
            {
                draft.move_completion(
                    completion_delta(navigation),
                    active
                        .mention_roster(&self.candidates, draft)
                        .ready_entries(),
                );
                self.redraw_composer();
            }
        } else {
            let last = self.ids.len().saturating_sub(1);
            self.list_cursor = match navigation {
                Navigation::Previous => self.list_cursor.saturating_sub(1),
                Navigation::Next => (self.list_cursor + 1).min(last),
                Navigation::First => 0,
                Navigation::Last => last,
                _ => self.list_cursor,
            };
            self.redraw();
        }
    }

    fn completing(&self) -> bool {
        self.active
            .as_ref()
            .and_then(|active| self.drafts.get(&active.id))
            .is_some_and(|draft| draft.completion.is_some())
    }

    pub(super) fn slash_completing(&self) -> bool {
        !self.editor_open() && self.current_draft().is_some_and(Draft::slash_completing)
    }

    fn composer_key(&mut self, event: &KeyEvent) {
        let Some(active) = &mut self.active else {
            return;
        };
        if self.sends.contains_key(&active.id) {
            return;
        }
        if let Some(edit) = self.composer_key_edit(event)
            && let Some(draft) = self.draft()
        {
            let _ = edit.apply(draft);
            self.redraw_composer();
        }
    }

    fn composer_key_edit<'a>(&self, event: &'a KeyEvent) -> Option<ComposerEdit<'a>> {
        let mods = event.modifiers & 15;
        if mods == 0 && matches!(event.key.as_str(), "ArrowUp" | "ArrowDown") {
            let delta = if event.key == "ArrowUp" { -1 } else { 1 };
            Some(ComposerEdit::Vertical(
                usize::from(self.paint.composer_width()),
                delta,
            ))
        } else if mods & !1 == 0 && event.text.chars().any(|ch| !ch.is_control()) {
            Some(ComposerEdit::Insert(
                event.text.as_str().into(),
                event.action == KeyAction::Press,
            ))
        } else {
            None
        }
    }

    fn send(&mut self, retry: bool, read_only: bool) -> Effect {
        self.cancel_button_press();
        let action = if retry {
            ChatAction::Retry
        } else {
            ChatAction::Send
        };
        if !self.supports(action, read_only) {
            return Effect::None;
        }
        let Some(id) = self.active.as_ref().map(|active| active.id.clone()) else {
            return Effect::None;
        };
        let request = match self.sends.get(&id) {
            Some(Send::Unknown(request)) if retry => request.clone(),
            Some(_) => return Effect::None,
            None if retry => return Effect::None,
            None => {
                let draft = self.drafts.entry(id.clone()).or_default();
                if let Some(message) = draft.completion_rejection() {
                    draft.error = Some(message.into());
                    return Effect::None;
                }
                if let Some(target) = draft.role_target() {
                    let target = target.and_then(|target| match self.roles_enabled {
                        Some(true) => Ok(target.cloned()),
                        Some(false) => Err("Workspace roles unavailable on this session"),
                        None => Err("Checking workspace role support; submit again when ready"),
                    });
                    let target = match target {
                        Ok(target) => target,
                        Err(error) => {
                            draft.error = Some(error.into());
                            return Effect::None;
                        }
                    };
                    let workspace_id = self.catalog[&id].workspace_id.clone();
                    self.sends.insert(id.clone(), Send::SettingRole);
                    return Effect::Submit(
                        JobKind::RoleSet(id),
                        Job::Role(RoleRequest::Set {
                            workspace_id,
                            role: WorkspaceRole::Coordinator,
                            target,
                        }),
                    );
                }
                if !draft.files.is_empty()
                    && self.attachment_span_support == AttachmentSpanSupport::Unknown
                {
                    let revision = draft.revision;
                    let target = DraftTarget {
                        channel: id.clone(),
                        id: draft.id,
                    };
                    self.waiting_attachment_send = Some((target, revision));
                    if self
                        .pending
                        .values()
                        .any(|kind| *kind == JobKind::AttachmentSupport)
                    {
                        return Effect::Notify("Checking inline attachment support");
                    }
                    return Effect::Submit(JobKind::AttachmentSupport, Job::AttachmentSupport(id));
                }
                match draft.post(id.clone()) {
                    Ok(request) => request,
                    Err(error) => {
                        draft.error = Some(error.into());
                        return Effect::None;
                    }
                }
            }
        };
        if !retry && let Some(draft) = self.drafts.get(&id).filter(|d| !d.files.is_empty()) {
            let (flight, job) = UploadFlight::start(
                id.clone(),
                &draft.files,
                request,
                self.attachment_span_support == AttachmentSpanSupport::Supported,
            );
            self.sends.insert(id.clone(), Send::Uploading(flight));
            return Effect::Submit(JobKind::Send(id), Job::Upload(job));
        }
        self.sends.insert(
            id.clone(),
            Send::Pending {
                request: request.clone(),
                retry,
            },
        );
        Effect::Submit(JobKind::Send(id), Job::Request(request))
    }

    fn explicit_read(&mut self) {
        let Some(summary) = self.summary() else {
            return;
        };
        if summary.last_sequence > summary.read_through
            && self.should_queue_mark(&summary.id, summary.last_sequence)
        {
            self.mark = Some((summary.id.clone(), summary.last_sequence));
        }
    }

    pub(super) fn attend(&mut self, physical_focus: bool, read_only: bool) {
        if !physical_focus || read_only || !self.is_attending() {
            return;
        }
        let Some(active) = &self.active else { return };
        let Some(summary) = self.catalog.get(&active.id) else {
            return;
        };
        let through = active.history.visible_through;
        if through > summary.read_through
            && active.history.read_failed != Some(through)
            && self.should_queue_mark(&summary.id, through)
        {
            self.mark = Some((summary.id.clone(), through));
        }
    }

    fn should_queue_mark(&self, channel: &ChannelId, through: u64) -> bool {
        !self
            .mark
            .as_ref()
            .is_some_and(|(id, queued)| id == channel && *queued >= through)
            && !self.pending.values().any(|kind| {
                matches!(kind, JobKind::Mark { channel: pending, through: sent }
                if pending == channel && *sent >= through)
            })
    }

    fn live_tail(&mut self) {
        let latest = self.summary().map_or(0, |summary| summary.last_sequence);
        if let Some(active) = &mut self.active {
            active.history.anchor = None;
            active.history.paused_at = None;
            active.history.error = None;
            if !active.history.loaded || active.history.latest() < latest {
                active.history.load = Some(Load::Latest);
            }
        }
    }

    fn scroll(&mut self, delta: isize) {
        let newest = self.summary().map_or(0, |summary| summary.last_sequence);
        let Some(active) = &mut self.active else {
            return;
        };
        let history = &mut active.history;
        let Some((anchor, boundary)) = self.paint.scroll(delta) else {
            return;
        };
        let loaded = history.latest();
        if delta > 0 && boundary && loaded >= newest {
            history.anchor = None;
            history.paused_at = None;
        } else {
            history.anchor = Some(anchor);
            history.paused_at.get_or_insert(loaded);
            if delta > 0 && boundary && loaded < newest {
                history.load = Some(Load::Newer(loaded));
            }
        }
        if boundary
            && delta < 0
            && history.old
            && let Some(front) = history.entries.front()
        {
            history.load = Some(Load::Older(front.sequence()));
        }
        if boundary {
            history.error = None;
        }
    }

    pub(super) fn mouse(
        &mut self,
        mouse: termwiz::input::MouseEvent,
        button: bkpr_protocol::MouseButton,
        action: bkpr_protocol::MouseAction,
        read_only: bool,
    ) -> Effect {
        use bkpr_protocol::{MouseAction as A, MouseButton as B};
        let hit = self.paint.hit(mouse.x, mouse.y);
        let writable = self.writable(read_only);
        if button == B::Left && action == A::Press && !matches!(hit, Some(Hit::FileAction(..))) {
            self.blur_file();
        }
        if self.picker_open() {
            match (button, action, hit) {
                (
                    B::WheelUp | B::WheelDown,
                    _,
                    Some(Hit::PickerOption(_) | Hit::PickerBody | Hit::Invite | Hit::Assign),
                ) => {
                    self.move_picker(if button == B::WheelUp { -3 } else { 3 });
                    return Effect::None;
                }
                (_, _, Some(Hit::PickerOption(_) | Hit::PickerBody)) => return Effect::None,
                (B::Left, A::Press, _) => self.dismiss_picker(),
                _ => {}
            }
        }
        match (button, action, hit) {
            (B::WheelUp | B::WheelDown, _, Some(Hit::MemberRail)) => {
                self.rail_members_scroll = self
                    .rail_members_scroll
                    .saturating_add_signed(if button == B::WheelUp { -3 } else { 3 })
                    .min(self.paint.members_max_scroll());
                self.redraw();
            }
            (B::WheelUp | B::WheelDown, _, _) if self.members_scroll.is_some() => {
                self.scroll_members(if button == B::WheelUp { -3 } else { 3 });
            }
            (B::WheelUp | B::WheelDown, _, Some(Hit::Channel(_) | Hit::List)) => {
                self.list_cursor = self
                    .list_cursor
                    .saturating_add_signed(if button == B::WheelUp { -3 } else { 3 })
                    .min(self.ids.len().saturating_sub(1));
            }
            (
                B::WheelUp | B::WheelDown,
                _,
                Some(
                    Hit::History(_)
                    | Hit::File(_)
                    | Hit::FileAction(..)
                    | Hit::FileReference(_)
                    | Hit::Widget(_)
                    | Hit::WidgetControl { .. }
                    | Hit::WidgetMaximize { .. },
                ),
            ) => self.scroll(if button == B::WheelUp { -3 } else { 3 }),
            (B::Left, A::Press, Some(Hit::File(key))) => self.focus_card(key),
            (B::Left, A::Press, Some(Hit::Channel(index))) => {
                if let Some(id) = self.ids.get(index).cloned() {
                    let viewport = self.list_cursor;
                    self.select(id);
                    if !self.channel_chooser {
                        self.list_cursor = viewport;
                    }
                }
                self.set_channel_chooser(false);
            }
            (B::Left, A::Press, Some(Hit::OpenChannels)) => self.set_channel_chooser(true),
            (B::Left, A::Press, Some(Hit::Mention(index))) if writable => {
                if let Some(active) = &self.active
                    && let Some(draft) = self.drafts.get_mut(&active.id)
                {
                    let entries = active
                        .mention_roster(&self.candidates, draft)
                        .ready_entries();
                    draft.select_mention(entries, self.paint.completion_capacity(), Some(index));
                }
            }
            (B::Left, A::Press, Some(Hit::Latest)) => self.live_tail(),
            (B::Right, A::Press, Some(hit)) if writable => {
                self.reply_to_hit(hit);
            }
            _ => {}
        }
        Effect::None
    }

    fn reply_to_hit(&mut self, hit: Hit) {
        let Some(active) = &self.active else {
            return;
        };
        if self.sends.contains_key(&active.id) {
            return;
        }
        let entry = match hit {
            Hit::History(Some(index)) => active.history.entries.get(index),
            Hit::File(key) | Hit::FileAction(key, _) | Hit::FileReference(key) => active
                .history
                .entries
                .iter()
                .find(|entry| entry.sequence() == key.sequence),
            _ => None,
        };
        if let Some(entry) = entry {
            let draft = self.drafts.entry(active.id.clone()).or_default();
            draft.reply_to = Some(entry.message.message.id.clone());
            draft.revision = draft.revision.wrapping_add(1);
            self.redraw();
        }
    }

    pub(super) fn next_job(&mut self, read_only: bool) -> Option<(JobKind, Job)> {
        if self.attachment_span_support != AttachmentSpanSupport::Unknown
            && let Some((target, revision)) = self.waiting_attachment_send.take()
            && self.is_current_draft_target(&target, read_only)
            && self
                .current_draft()
                .is_some_and(|draft| draft.revision == revision)
            && let Effect::Submit(kind, job) = self.send(false, read_only)
        {
            return Some((kind, job));
        }
        if let Some(editor) = &mut self.editor
            && let Some(request) = editor.form.take_observation()
        {
            return Some((JobKind::EditorRead(editor.token), Job::Request(request)));
        }
        if self.editor.is_none()
            && let Some(job) = self.next_roster_job(read_only)
        {
            return Some(job);
        }
        let active = self.active.as_mut()?;
        let channel = &active.id;
        let summary = self.catalog.get(channel)?;
        let epoch = self.epoch;
        if !self.pending.values().any(
            |kind| matches!(kind, JobKind::History { epoch: pending, .. } if *pending == epoch),
        ) {
            let history = &mut active.history;
            if history.load.is_none()
                && history.error.is_none()
                && history.anchor.is_none()
                && history.latest() < summary.last_sequence
            {
                history.load = Some(if history.entries.is_empty() {
                    Load::Latest
                } else {
                    Load::Newer(history.latest())
                });
            }
            if let Some(load) = history.load.take() {
                let (before, after) = match &load {
                    Load::Latest => (None, None),
                    Load::Older(sequence) => (Some(*sequence), None),
                    Load::Newer(sequence) => (None, Some(*sequence)),
                    Load::Jump { sequence, .. } => (None, Some(sequence.saturating_sub(1))),
                };
                return Some((
                    JobKind::History { epoch, load },
                    Job::Request(ChannelRequest::History {
                        supports_attachment_spans: true,
                        supports_events: true,
                        supports_file_attachments: true,
                        channel_id: channel.clone(),
                        before,
                        after,
                        limit: PAGE,
                    }),
                ));
            }
        }
        if !read_only
            && !self.pending.values().any(
                |kind| matches!(kind, JobKind::Mark { channel: pending, .. } if pending == channel),
            )
            && let Some((selected, through)) = self.mark.take()
            && selected == *channel
            && through > summary.read_through
        {
            return Some((
                JobKind::Mark {
                    channel: selected.clone(),
                    through,
                },
                Job::Request(ChannelRequest::MarkRead {
                    channel_id: selected,
                    through,
                }),
            ));
        }
        if self.pending.values().any(|kind| {
            matches!(kind, JobKind::Image { flight, .. } if self.image_cancels.contains_key(flight))
        }) {
            return None;
        }
        for want in &self.images_wanted {
            if let Some(flight) = self
                .images
                .begin(channel, &want.attachment, want.request.class())
            {
                let cancel = CancellationToken::new();
                self.image_cancels.insert(flight, cancel.clone());
                return Some((
                    JobKind::Image {
                        channel: channel.clone(),
                        attachment: want.attachment.clone(),
                        request: want.request,
                        flight,
                    },
                    Job::Image(
                        channel.clone(),
                        want.attachment.clone(),
                        want.request,
                        cancel,
                    ),
                ));
            }
        }
        None
    }

    fn next_roster_job(&mut self, read_only: bool) -> Option<(JobKind, Job)> {
        let picker = self.picker.and_then(|(picker, _)| {
            (self.can_picker(picker, read_only) && self.paint.has_hit(picker.hit()))
                .then_some(picker)
        });
        let active = self.active.as_mut()?;
        let mention = (!read_only && self.paint.mention_visible())
            .then(|| self.drafts.get(&active.id))
            .flatten()
            .filter(|draft| draft.completion.is_some() && !draft.slash_completing());
        let role_target = mention.is_some_and(Draft::completing_role_target);
        let members = self.paint.member_page_rows() != 0
            || self.paint.unnamed_mention()
            || picker == Some(Picker::Invite)
            || mention.is_some() && !role_target;
        let candidates = picker.is_some() || role_target && self.roles_enabled == Some(true);
        for (scope, needed) in [
            (RosterScope::Members, members),
            (RosterScope::Workspace, candidates),
        ] {
            let (epoch, roster) = match scope {
                RosterScope::Members => (self.epoch, &mut active.members),
                RosterScope::Workspace => (self.workspace_epoch, &mut self.candidates),
            };
            if !needed || self.pending.values().any(|kind| {
                matches!(kind, JobKind::Roster { epoch: pending_epoch, scope: pending_scope, .. }
                    if *pending_epoch == epoch && *pending_scope == scope)
            }) {
                continue;
            }
            let Some(after) = roster.next.take() else {
                continue;
            };
            return Some((
                JobKind::Roster {
                    epoch,
                    revision: self.roster_revision,
                    scope,
                    after: after.clone(),
                },
                Job::Request(ChannelRequest::UserRoster {
                    workspace_id: self.workspace.clone().expect("roster owner"),
                    channel_id: (scope == RosterScope::Members).then(|| active.id.clone()),
                    after,
                    limit: MAX_PAGE_LIMIT,
                }),
            ));
        }
        None
    }

    pub(super) fn track(&mut self, kind: JobKind) -> String {
        self.next = self.next.wrapping_add(1);
        let key = format!("chat:{}", self.next);
        self.pending.insert(key.clone(), kind);
        key
    }

    /// Whether shutdown must drain this job's write receipt.
    pub(super) fn is_shutdown_write(&self, key: &str) -> bool {
        matches!(
            self.pending.get(key),
            Some(
                JobKind::Send(_)
                    | JobKind::RoleSet(_)
                    | JobKind::AssignRole(_)
                    | JobKind::Invite(_)
                    | JobKind::EditorWrite { .. }
                    | JobKind::Mark { .. }
            )
        )
    }

    /// Whether an original post still has an unresolved outcome.
    pub(super) fn has_unknown_send(&self) -> bool {
        self.sends
            .values()
            .any(|send| matches!(send, Send::Unknown(_) | Send::Pending { retry: true, .. }))
    }

    pub(super) fn complete(&mut self, key: &str, result: Result<Completion>) -> Option<Feedback> {
        let kind = self.pending.remove(key)?;
        if let JobKind::File { epoch } = kind {
            if self.epoch == epoch {
                self.cancel_file_action();
            } else if !result.as_ref().is_err_and(transport::outcome_unknown) {
                return None;
            }
            return Some(match result {
                Ok(Completion::File(id, receipt)) => Feedback::Toast(match receipt {
                    attachment_desktop::Receipt::OpenDispatched => {
                        "Sent to the client desktop handler".into()
                    }
                    attachment_desktop::Receipt::DownloadedPath(path) => {
                        format!(
                            "{} to {}",
                            self.copy_action.past_tense(),
                            display_label(path.as_os_str().as_encoded_bytes())
                        )
                    }
                    attachment_desktop::Receipt::DestinationExists(path) => {
                        self.existing_destination = Some((epoch, id, path));
                        format!(
                            "Destination exists. Choose {} again to replace it or enter another path.",
                            self.copy_action.button().name
                        )
                    }
                }),
                result => {
                    let error = result
                        .err()
                        .unwrap_or_else(|| anyhow::anyhow!("unexpected file action receipt"));
                    Feedback::Failure {
                        summary: format!(
                            "Attachment action failed: {}",
                            safe_text(&error.to_string())
                        )
                        .into(),
                        error,
                        unknown_summary: Some(
                            "Attachment action outcome unknown. Check the client before trying again.",
                        ),
                    }
                }
            });
        }
        if kind == JobKind::AttachmentSupport {
            match result {
                Ok(Completion::AttachmentSupport(support)) => {
                    self.attachment_span_support = support
                }
                result if self.attachment_span_support == AttachmentSpanSupport::Unknown => {
                    let (target, _) = self.waiting_attachment_send.take()?;
                    let error = result.err().unwrap_or_else(|| {
                        anyhow::anyhow!("unexpected attachment support response")
                    });
                    self.draft_failure(
                        &target,
                        format!(
                            "Couldn't check inline attachment support: {}",
                            error_text(&error)
                        ),
                    );
                }
                _ => {}
            }
            return None;
        }
        if let JobKind::SelectDraftFile(target) = kind {
            let failed = match result {
                Ok(Completion::DraftFile(file)) => self
                    .stage_files(&target, vec![file])
                    .err()
                    .map(str::to_owned),
                Err(error) => Some(format!("Couldn't select file: {}", error_text(&error))),
                Ok(_) => Some("Couldn't select file: unexpected worker response".into()),
            };
            self.end_stage(&target);
            if let Some(error) = failed {
                self.draft_failure(&target, error);
            }
            return None;
        }
        if let JobKind::History { epoch, load } = kind {
            if epoch == self.epoch
                && let Some(active) = &mut self.active
            {
                // Repeated scrolling can queue the same boundary before this page arrives.
                if active.history.load.as_ref() == Some(&load) {
                    active.history.load = None;
                }
                match result {
                    Ok(Completion::History {
                        entries,
                        older,
                        supports_attachment_spans,
                    }) => {
                        self.attachment_span_support =
                            AttachmentSpanSupport::from_advertisement(supports_attachment_spans);
                        active.history.apply(load, entries, older)
                    }
                    Err(error) => active.history.error = Some(error_text(&error)),
                    _ => active.history.error = Some("Unexpected history response".into()),
                }
            }
            return None;
        }
        if let JobKind::RoleSet(channel) = kind {
            return self.complete_role_set(channel, result);
        }
        if let JobKind::AssignRole(workspace) = kind {
            return match result {
                Ok(Completion::Role(RoleResponse::Updated { grant })) => (self.workspace.as_ref()
                    == Some(&workspace))
                .then(|| Feedback::coordinator_updated(grant)),
                result => {
                    let error = result.err().unwrap_or_else(|| {
                        transport::mark_outcome_unknown(anyhow::anyhow!(
                            "unexpected assignment receipt"
                        ))
                    });
                    Some(Feedback::Failure {
                        summary: "Couldn't confirm the Coordinator assignment.".into(),
                        error,
                        unknown_summary: (self.workspace.as_ref() == Some(&workspace)).then_some(
                            "Coordinator assignment outcome unknown. Check #coordinator before trying again.",
                        ),
                    })
                }
            };
        }
        let result = match kind {
            JobKind::Image {
                channel,
                attachment,
                request,
                flight,
            } => {
                self.image_cancels.remove(&flight);
                let image = result.and_then(|result| match result {
                    Completion::Image(image) => Ok(image),
                    _ => bail!("invalid channel image response"),
                });
                if let Some(transport) =
                    self.images
                        .finish(&channel, &attachment, request.class(), flight, image)
                {
                    self.transports.push(transport);
                }
                return None;
            }
            _ => result.and_then(|result| match result {
                Completion::Response(result) => Ok(result),
                _ => bail!("invalid channel operation response"),
            }),
        };
        match kind {
            JobKind::Roster {
                epoch,
                revision,
                scope,
                after,
            } if revision == self.roster_revision
                && epoch
                    == match scope {
                        RosterScope::Members => self.epoch,
                        RosterScope::Workspace => self.workspace_epoch,
                    } =>
            {
                let roster = match scope {
                    RosterScope::Members => {
                        &mut self.active.as_mut().expect("member roster owner").members
                    }
                    RosterScope::Workspace => &mut self.candidates,
                };
                match result {
                    Ok(ChannelResponse::UserRoster {
                        participants,
                        next_after,
                    }) if participants.len() <= usize::from(MAX_PAGE_LIMIT)
                        && next_after
                            .as_ref()
                            .is_none_or(|next| after.as_ref().is_none_or(|after| next > after)) =>
                    {
                        roster.entries.extend(participants);
                        roster.next = next_after.map(Some);
                        if roster.next.is_none() {
                            roster.ready = true;
                            roster.entries.sort_unstable_by(|a, b| {
                                view::member_group(a)
                                    .cmp(&view::member_group(b))
                                    .then_with(|| {
                                        a.participant.display_name.cmp(&b.participant.display_name)
                                    })
                                    .then_with(|| a.participant.id.cmp(&b.participant.id))
                            });
                            if scope == RosterScope::Workspace {
                                let mut width = 0;
                                roster.labels = roster
                                    .entries
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, entry)| entry.binding.is_some())
                                    .map(|(index, entry)| {
                                        let label = view::assignment_label(entry);
                                        width = width.max(bkpr_tui_framework::text_width(&label));
                                        (index, Arc::from(label))
                                    })
                                    .collect();
                                roster.label_width =
                                    u16::try_from(width.saturating_add(4)).unwrap_or(u16::MAX);
                            }
                            if self
                                .picker
                                .is_some_and(|(picker, _)| picker == Picker::Invite)
                                && let Some(active) = &mut self.active
                            {
                                active.prepare_invite(&self.candidates);
                            }
                        }
                    }
                    Err(error) => roster.error = Some((error_text(&error), after)),
                    _ => roster.error = Some(("Unexpected roster response".into(), after)),
                }
            }
            JobKind::Invite(channel) => match result {
                Ok(ChannelResponse::Channel { channel: updated }) if updated.id == channel => {
                    if self
                        .active
                        .as_ref()
                        .is_some_and(|active| active.id == channel)
                    {
                        self.invalidate_roster();
                    }
                }
                result => {
                    let error = result.err().unwrap_or_else(|| {
                        transport::mark_outcome_unknown(anyhow::anyhow!(
                            "unexpected invite receipt"
                        ))
                    });
                    if transport::outcome_unknown(&error)
                        && self
                            .active
                            .as_ref()
                            .is_some_and(|active| active.id == channel)
                    {
                        self.invalidate_roster();
                    }
                    return Some(Feedback::failure(
                        "Couldn't confirm the channel invitation.",
                        error,
                    ));
                }
            },
            JobKind::Mark { channel, through } => match result {
                Ok(ChannelResponse::ReadPosition { through: applied }) if applied >= through => {
                    if let Some(summary) = self.catalog.get_mut(&channel) {
                        summary.read_through = summary.read_through.max(applied);
                    }
                }
                result => {
                    let visible = self.active.as_mut().filter(|active| active.id == channel);
                    let retry_in_channel = visible.is_some()
                        && self.catalog.get(&channel).is_some_and(|summary| {
                            summary.read_through < through
                                && summary.read_through < summary.last_sequence
                        });
                    if let Some(active) = visible {
                        active.history.read_failed = Some(through);
                    }
                    let error = result.err().unwrap_or_else(|| {
                        transport::mark_outcome_unknown(anyhow::anyhow!(
                            "unexpected mark-read response"
                        ))
                    });
                    return Some(Feedback::Failure {
                        summary: if retry_in_channel {
                            "Could not mark read. Alt-m marks the current channel read."
                        } else {
                            "Couldn't confirm a channel read position."
                        }
                        .into(),
                        error,
                        unknown_summary: Some(if retry_in_channel {
                            "Read marker outcome unknown. To mark the current channel read, press Alt-m."
                        } else {
                            "A channel read marker outcome is unknown."
                        }),
                    });
                }
            },
            JobKind::Send(channel) => {
                let (request, retry) = match self.sends.remove(&channel)? {
                    Send::Pending { request, retry } => (request, retry),
                    Send::Uploading(flight) => match flight.take_post() {
                        Some(request) => (request, false),
                        None => {
                            let error = result
                                .err()
                                .unwrap_or_else(|| anyhow::anyhow!("missing upload result"));
                            if flight.cancel_requested() {
                                if let Some(draft) = self.drafts.get_mut(&channel) {
                                    draft.error = Some(
                                        "Upload canceled · Draft kept · Enter to retry".into(),
                                    );
                                }
                                return None;
                            }
                            if let Some(draft) = self.drafts.get_mut(&channel) {
                                draft.error = Some(
                                    if let Some(file) = draft
                                        .files
                                        .iter()
                                        .map(|attachment| &attachment.file)
                                        .find(|file| file.needs_reselection())
                                    {
                                        format!(
                                            "Remove the file, then use Attach again · {} changed or is unavailable",
                                            safe_text(file.name())
                                        )
                                    } else {
                                        format!(
                                            "No post sent: {} · Enter to try again",
                                            safe_text(&format!("{error:#}"))
                                        )
                                    },
                                );
                            }
                            return Some(Feedback::failure(
                                "Attachment upload did not finish.",
                                error,
                            ));
                        }
                    },
                    _ => return None,
                };
                match result {
                    Ok(ChannelResponse::Posted {
                        channel_id,
                        message,
                        ..
                    }) if channel_id.as_ref().is_none_or(|id| id == &channel) => {
                        self.drafts.remove(&channel);
                        if self
                            .active
                            .as_ref()
                            .is_some_and(|active| active.id == channel)
                        {
                            self.file_cursor = None;
                        }
                        if let Some(summary) = self.catalog.get_mut(&channel) {
                            summary.last_sequence = summary.last_sequence.max(message.sequence);
                        }
                    }
                    result => {
                        let error = result.err().unwrap_or_else(|| {
                            transport::mark_outcome_unknown(anyhow::anyhow!(
                                "unexpected post response"
                            ))
                        });
                        let unknown = transport::outcome_unknown(&error);
                        let draft = self.drafts.entry(channel.clone()).or_default();
                        draft.error = Some(if retry && !unknown {
                            format!(
                                "Retry rejected: {} · Original outcome unknown · Ctrl-r retries the identical post",
                                error_text(&error)
                            )
                        } else if unknown {
                            "Send outcome unknown · Ctrl-r retries the identical post".into()
                        } else {
                            format!("Send rejected: {}", error_text(&error))
                        });
                        if retry || unknown {
                            self.sends.insert(channel, Send::Unknown(request));
                        }
                        return Some(Feedback::failure("Couldn't confirm a channel post.", error));
                    }
                }
            }
            JobKind::EditorRead(token) => {
                if let Some(editor) = &mut self.editor
                    && editor.token == token
                {
                    editor
                        .form
                        .observe(result.map_err(|error| error_text(&error)));
                }
            }
            JobKind::EditorWrite { token, .. } => {
                use chat_controls::EditorResult;
                match result {
                    Ok(ChannelResponse::Channel { channel }) => {
                        let id = channel.id.clone();
                        // An editor reopened during this save started from the mode before it.
                        if let Some(editor) = &mut self.editor
                            && editor.token != token
                            && editor.form.channel_id() == Some(&id)
                        {
                            editor.form.mode_changed(channel.membership);
                        }
                        let select = self
                            .editor
                            .as_mut()
                            .filter(|editor| editor.token == token)
                            .is_some_and(|editor| {
                                editor.form.finish(EditorResult::Applied(&channel));
                                editor.form.is_create()
                            });
                        if select && !self.catalog.contains_key(&id) {
                            let mut provisional = channel;
                            // Let the ordered catalog publish any badge transition.
                            provisional.unread_attention = false;
                            self.upsert(provisional);
                        }
                        if select {
                            self.editor = None;
                            self.select(id);
                        }
                        self.settle_joins();
                    }
                    result => {
                        let error = result.err().unwrap_or_else(|| {
                            transport::mark_outcome_unknown(anyhow::anyhow!(
                                "unexpected channel settings response"
                            ))
                        });
                        if let Some(editor) = &mut self.editor
                            && editor.token == token
                        {
                            let description = error_text(&error);
                            editor.form.finish(if transport::outcome_unknown(&error) {
                                EditorResult::Unknown(&description)
                            } else {
                                EditorResult::Rejected(&description)
                            });
                        }
                        self.settle_joins();
                        return Some(Feedback::failure(
                            "Couldn't confirm a channel change.",
                            error,
                        ));
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn complete_role_set(
        &mut self,
        channel: ChannelId,
        result: Result<Completion>,
    ) -> Option<Feedback> {
        if !matches!(self.sends.remove(&channel), Some(Send::SettingRole)) {
            return None;
        }
        let visible = self
            .active
            .as_ref()
            .is_some_and(|active| active.id == channel);
        let error = match result {
            Ok(Completion::Role(RoleResponse::Updated { grant })) => {
                self.drafts.remove(&channel);
                return visible.then(|| Feedback::coordinator_updated(grant));
            }
            Err(error) => error,
            _ => {
                transport::mark_outcome_unknown(anyhow::anyhow!("unexpected role command receipt"))
            }
        };
        if transport::outcome_unknown(&error) {
            // Unlike chat posts, a role command has no idempotency key.
            self.drafts.remove(&channel);
            return Some(Feedback::Failure {
                summary: "Couldn't confirm the workspace role command.".into(),
                error,
                unknown_summary: visible.then_some(
                    "Coordinator change outcome unknown. Check Members or #coordinator before trying again.",
                ),
            });
        } else if let Some(draft) = self.drafts.get_mut(&channel) {
            draft.error = Some(format!("Role command rejected: {}", error_text(&error)));
        }
        Some(Feedback::failure(
            "Couldn't confirm the workspace role command.",
            error,
        ))
    }

    pub(super) fn transports(&mut self) -> Vec<bkpr_tui_framework::PreparedTransport> {
        std::mem::take(&mut self.transports)
    }

    pub(super) fn surface(&self) -> &UiSurface {
        &self.paint.surface
    }
}

impl History {
    fn latest(&self) -> u64 {
        self.entries.back().map_or(0, view::Entry::sequence)
    }

    /// The view isn't following the live tail.
    fn behind(&self, unread: u64) -> bool {
        self.anchor.is_some() || unread > 0 && self.loaded
    }

    /// Posts newer than the ones the reader has seen.
    fn unread(&self, summary: &ChannelSummary) -> u64 {
        summary
            .last_sequence
            .saturating_sub(self.paused_at.unwrap_or_else(|| self.latest()))
    }

    fn apply(&mut self, load: Load, messages: Vec<view::Entry>, older: bool) {
        self.loaded = true;
        self.error = None;
        let prepend = matches!(load, Load::Older(_));
        if matches!(load, Load::Latest | Load::Jump { .. }) {
            self.entries.clear();
            self.bytes = 0;
            self.anchor = None;
            self.paused_at = None;
        }
        if !matches!(load, Load::Newer(_)) {
            self.old = older;
        }
        if let Load::Jump {
            message,
            sequence,
            known_tail,
        } = load
        {
            if messages.first().is_some_and(|entry| {
                entry.message.message.id == message && entry.sequence() == sequence
            }) {
                self.anchor = Some(Anchor { sequence, line: 0 });
                self.paused_at = Some(known_tail);
                self.old = sequence > 1;
            } else {
                self.error = Some("Original channel message is no longer available".into());
            }
        }
        let mut add = |entry: view::Entry| {
            self.bytes += entry.message.content_bytes();
            if prepend {
                self.entries.push_front(entry);
            } else {
                self.entries.push_back(entry);
            }
        };
        if prepend {
            messages.into_iter().rev().for_each(&mut add);
        } else {
            messages.into_iter().for_each(&mut add);
        }
        while self.entries.len() > HISTORY_ROWS || self.bytes > HISTORY_BYTES {
            let front = !prepend
                && self.anchor.is_none_or(|anchor| {
                    self.entries
                        .front()
                        .is_some_and(|entry| entry.sequence() < anchor.sequence)
                });
            let entry = if front {
                self.entries.pop_front()
            } else {
                self.entries.pop_back()
            }
            .expect("nonempty history above bound");
            self.bytes -= entry.message.content_bytes();
            self.old |= front;
        }
    }
}

fn completion_delta(navigation: Navigation) -> isize {
    if navigation == Navigation::Previous {
        -1
    } else {
        1
    }
}

fn channel_order(channel: &ChannelSummary) -> (u8, &str, &ChannelId) {
    let order = match (channel.role_thread, channel.direct, channel.name.as_str()) {
        (_, false, "#desk") => 0,
        (_, false, "#team") => 1,
        (Some(thread), _, _) if !thread.archived => 2,
        (None, false, "#events" | "events") => 3,
        (None, false, _) => 4,
        (None, true, _) => 5,
        (Some(_), _, _) => 6,
    };
    (order, channel.name.as_str(), &channel.id)
}

fn error_text(error: &anyhow::Error) -> String {
    safe_text(&error.root_cause().to_string())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn channel(id: &str) -> ChannelSummary {
        ChannelSummary {
            id: ChannelId(id.into()),
            workspace_id: "workspace".into(),
            name: format!("#{id}"),
            membership: MembershipMode::WorkspaceWide,
            settings: ChannelSettings::default(),
            last_sequence: 12,
            read_through: 0,
            unread_attention: false,
            direct: false,
            role_thread: None,
            unread_attention_count: 0,
        }
    }

    fn open_chat() -> (Chat, ChannelId) {
        let mut chat = Chat {
            attachment_span_support: AttachmentSpanSupport::Legacy,
            ..Chat::default()
        };
        let summary = channel("desk");
        let id = summary.id.clone();
        chat.replace_catalog(HashMap::from([(id.clone(), summary)]));
        chat.open("workspace".into());
        (chat, id)
    }

    /// A chat managing `id`'s members, with an unsaved removal.
    pub(in crate::app) fn managing(id: &str) -> Chat {
        let mut summary = channel(id);
        summary.membership = MembershipMode::Explicit;
        Chat {
            editor: Some(Editor {
                token: 1,
                form: chat_controls::tests::dirty_editor(&summary),
            }),
            ..Chat::default()
        }
    }

    #[test]
    fn a_reopened_editor_keeps_the_hold_until_the_join_is_answered() {
        let (mut chat, channel) = open_chat();
        chat.catalog.get_mut(&channel).unwrap().membership = MembershipMode::Explicit;
        chat.start_editor(false);
        chat.join_started(&channel);
        chat.close_editor();
        chat.start_editor(false);
        reopened_draft(&mut chat);
        assert_eq!(save_members(&mut chat), None);
        chat.join_finished(joined(), chat_controls::JoinOutcome::Confirmed);
        assert_eq!(
            save_members(&mut chat),
            Some(vec![joined().id, ParticipantId("keep".into())])
        );
    }

    #[test]
    fn a_roster_change_holds_saves_until_the_members_are_read_again() {
        let mut chat = managing("harbor");
        chat.invalidate_roster();
        assert_eq!(save_members(&mut chat), None);
        let form = &mut chat.editor.as_mut().unwrap().form;
        assert!(chat_controls::tests::load_members(
            form,
            &["drop", "joined", "keep"]
        ));
        assert_eq!(
            save_members(&mut chat),
            Some(vec![
                ParticipantId("joined".into()),
                ParticipantId("keep".into())
            ])
        );
    }

    #[test]
    fn an_editor_reopened_during_a_save_takes_its_mode() {
        let (mut chat, channel) = open_chat();
        chat.catalog.get_mut(&channel).unwrap().membership = MembershipMode::Explicit;
        chat.start_editor(false);
        let write = chat.track(editor_write(&chat, Some(&channel)));
        chat.join_started(&channel);
        chat.close_editor();
        chat.start_editor(false);
        reopened_draft(&mut chat);
        chat.join_finished(joined(), chat_controls::JoinOutcome::Confirmed);
        let mut saved = chat.catalog[&channel].clone();
        saved.membership = MembershipMode::WorkspaceWide;
        chat.complete(
            &write,
            Ok(Completion::Response(ChannelResponse::Channel {
                channel: saved,
            })),
        );
        assert_eq!(save_members(&mut chat), None);
        let form = &mut chat.editor.as_mut().unwrap().form;
        assert!(!chat_controls::tests::load_members(form, &[]));
        assert_eq!(save_members(&mut chat), None);
    }

    #[test]
    fn a_join_that_overlaps_a_save_reloads_the_members_once_both_settle() {
        for (outcome, join_first, reopen) in [
            (chat_controls::JoinOutcome::Confirmed, true, false),
            (chat_controls::JoinOutcome::Confirmed, false, false),
            (chat_controls::JoinOutcome::Unknown, true, false),
            (chat_controls::JoinOutcome::Confirmed, true, true),
        ] {
            let (mut chat, channel) = open_chat();
            chat.catalog.get_mut(&channel).unwrap().membership = MembershipMode::Explicit;
            let mut summary = chat.catalog[&channel].clone();
            summary.membership = MembershipMode::Explicit;
            chat.start_editor(false);
            reopened_draft(&mut chat);
            assert!(save_members(&mut chat).is_some());
            let write = chat.track(editor_write(&chat, Some(&channel)));
            chat.join_started(&channel);
            if reopen {
                chat.close_editor();
                chat.start_editor(false);
                reopened_draft(&mut chat);
            }
            let saved = Ok(Completion::Response(ChannelResponse::Channel {
                channel: summary,
            }));
            if join_first {
                chat.join_finished(joined(), outcome);
                assert_eq!(save_members(&mut chat), None);
                chat.complete(&write, saved);
            } else {
                chat.complete(&write, saved);
                assert_eq!(save_members(&mut chat), None);
                chat.join_finished(joined(), outcome);
            }
            assert_eq!(save_members(&mut chat), None);
            let form = &mut chat.editor.as_mut().unwrap().form;
            assert!(chat_controls::tests::load_members(form, &["keep", "other"]));
            chat_controls::tests::toggle_member(form, "other");
            assert_eq!(
                save_members(&mut chat),
                Some(vec![ParticipantId("keep".into())])
            );
        }
    }

    #[test]
    fn a_join_elsewhere_does_not_drop_a_hold_that_waits_for_a_save() {
        for (reopen, second) in [(false, "other"), (true, "other"), (true, "same")] {
            let (mut chat, channel) = open_chat();
            chat.catalog.get_mut(&channel).unwrap().membership = MembershipMode::Explicit;
            let summary = chat.catalog[&channel].clone();
            chat.start_editor(false);
            reopened_draft(&mut chat);
            assert!(save_members(&mut chat).is_some());
            let write = chat.track(editor_write(&chat, Some(&channel)));
            chat.join_started(&channel);
            chat.join_finished(joined(), chat_controls::JoinOutcome::Confirmed);
            let other = if second == "same" {
                channel.clone()
            } else {
                ChannelId(second.into())
            };
            chat.join_started(&other);
            if reopen {
                chat.close_editor();
                chat.start_editor(false);
                reopened_draft(&mut chat);
                assert_eq!(save_members(&mut chat), None);
            }
            let saved = Ok(Completion::Response(ChannelResponse::Channel {
                channel: summary,
            }));
            chat.complete(&write, saved);
            assert_eq!(save_members(&mut chat), None);
            chat.join_finished(joined(), chat_controls::JoinOutcome::Rejected);
            assert_eq!(save_members(&mut chat), None);
            let form = &mut chat.editor.as_mut().unwrap().form;
            assert!(chat_controls::tests::load_members(form, &["keep", "other"]));
            chat_controls::tests::toggle_member(form, "other");
            assert_eq!(
                save_members(&mut chat),
                Some(vec![ParticipantId("keep".into())])
            );
        }
    }

    #[test]
    fn an_unrelated_write_does_not_delay_a_join() {
        let (mut chat, channel) = open_chat();
        chat.catalog.get_mut(&channel).unwrap().membership = MembershipMode::Explicit;
        chat.start_editor(false);
        reopened_draft(&mut chat);
        let elsewhere = ChannelId("other".into());
        for members_of in [None, Some(&elsewhere)] {
            chat.track(editor_write(&chat, members_of));
        }
        chat.join_started(&channel);
        chat.join_finished(joined(), chat_controls::JoinOutcome::Rejected);
        assert_eq!(
            save_members(&mut chat),
            Some(vec![ParticipantId("keep".into())])
        );
    }

    fn editor_write(chat: &Chat, members_of: Option<&ChannelId>) -> JobKind {
        JobKind::EditorWrite {
            token: chat.editor.as_ref().unwrap().token,
            members_of: members_of.cloned(),
        }
    }

    /// Load `drop` and `keep` into the open editor, then untick `drop`.
    fn reopened_draft(chat: &mut Chat) {
        let form = &mut chat.editor.as_mut().unwrap().form;
        assert!(chat_controls::tests::load_members(form, &["drop", "keep"]));
        chat_controls::tests::toggle_member(form, "drop");
    }

    fn joined() -> Participant {
        Participant {
            id: ParticipantId("joined".into()),
            kind: ParticipantKind::Agent,
            display_name: "Joined".into(),
        }
    }

    pub(in crate::app) fn save_members(chat: &mut Chat) -> Option<Vec<ParticipantId>> {
        chat_controls::tests::save_members(&mut chat.editor.as_mut().unwrap().form)
    }

    pub(in crate::app) fn set_mention_members(chat: &mut Chat, entries: Vec<ChannelRosterEntry>) {
        let members = &mut chat.active.as_mut().unwrap().members;
        members.entries = entries;
        members.ready = true;
        members.next = None;
        chat.redraw();
    }

    pub(in crate::app) fn draft_text_and_error(chat: &Chat) -> (&str, Option<&str>) {
        let draft = chat.current_draft().unwrap();
        (&draft.input.value, draft.error.as_deref())
    }

    #[test]
    fn a_draft_rejects_an_attachment_batch_over_the_session_staging_cap() {
        let (mut chat, id) = open_chat();
        chat.paste("keep the draft caption", false);
        let target = chat.draft_target(false).unwrap();
        let large = tempfile::NamedTempFile::new().unwrap();
        large.as_file().set_len(MAX_FILE_ATTACHMENT_BYTES).unwrap();
        let count = (MAX_UNPOSTED_ATTACHMENT_BYTES / MAX_FILE_ATTACHMENT_BYTES) as usize;
        let files = (0..count)
            .map(|_| super::super::composer_files::DraftFile::select(large.path()).unwrap())
            .collect();
        chat.stage_files(&target, files).unwrap();
        let body = chat.drafts[&id].input.value.clone();

        let mut spool = super::super::composer_files::Spool::new().unwrap();
        spool.write_chunk(b"x").unwrap();
        let extra = spool
            .finish("extra.txt".into(), "text/plain".into())
            .unwrap();
        assert!(chat.stage_files(&target, vec![extra]).is_err());
        assert_eq!(chat.drafts[&id].files.len(), count);
        assert_eq!(chat.drafts[&id].input.value, body);
    }

    #[test]
    fn positioned_draft_files_share_exact_caret_edits_and_send_slots() {
        let (mut chat, _) = open_chat();
        chat.attachment_span_support = AttachmentSpanSupport::Supported;
        chat.paste("前:  後 [File 1]", false);
        chat.draft().unwrap().input.cursor = "前: ".len();
        let target = chat.draft_target(false).unwrap();
        assert!(chat.begin_stage(&target));
        chat.draft().unwrap().input.cursor = 0;
        chat.paste("é ", false);
        let file = |name: &str| {
            let mut spool = super::super::composer_files::Spool::new().unwrap();
            spool.write_chunk(b"attachment fixture").unwrap();
            spool.finish(name.into(), "text/plain".into()).unwrap()
        };
        chat.stage_files(&target, vec![file("first"), file("second")])
            .unwrap();
        chat.end_stage(&target);
        let draft = chat.draft().unwrap();
        assert_eq!(draft.input.value, "é 前: [File 1] [File 2] 後 [File 1]");
        assert_eq!(draft.input.cursor, "é ".len());
        draft.input.cursor = draft.files[0].bytes.end;
        draft.edit(EditAction::Backspace);
        assert_eq!(draft.input.value, "é 前:  [File 1] 後 [File 1]");
        assert_eq!(draft.files[0].file.name(), "second");
        let Effect::Submit(_, Job::Upload(job)) = chat.send(false, false) else {
            panic!("expected exactly the surviving attachment to upload");
        };
        let request = job
            .prepare_post_with(
                || {},
                |file, _, _, _| {
                    assert_eq!(file.name(), "second");
                    Ok(AttachmentId("exact-second-file".into()))
                },
            )
            .unwrap();
        let ChannelRequest::PostUser { post, .. } = request else {
            panic!("expected a user post")
        };
        assert_eq!(post.attachments, [AttachmentId("exact-second-file".into())]);
        let [span] = post.attachment_spans.as_slice() else {
            panic!("expected only the real caption to be bound")
        };
        assert_eq!(span.start as usize, "é 前:  ".len());
        assert_eq!(
            &post.text[span.start as usize..span.end as usize],
            "[File 1]"
        );
        assert_eq!(span.attachment_id, post.attachments[0]);
    }

    fn fixture_file(name: &str) -> super::super::composer_files::DraftFile {
        let mut spool = super::super::composer_files::Spool::new().unwrap();
        spool.write_chunk(b"attachment fixture").unwrap();
        spool.finish(name.into(), "text/plain".into()).unwrap()
    }

    #[test]
    fn hover_pins_identity_but_release_uses_current_caret() {
        for (old, new, caret, expected) in [
            ("old longer title", "短", "短".len(), "短[File 1]X"),
            ("abcd", "a界𐍈b", "a界".len(), "a界[File 1]X𐍈b"),
        ] {
            let (mut chat, channel) = open_chat();
            chat.paste(old, false);
            let hover = chat.draft_target(false).unwrap();
            chat.draft().unwrap().edit(EditAction::Clear);
            chat.paste(new, false);
            chat.draft().unwrap().input.cursor = caret;
            assert!(chat.begin_stage(&hover));
            chat.paste("X", false);
            chat.stage_files(&hover, vec![fixture_file("drop.txt")])
                .unwrap();
            chat.end_stage(&hover);
            assert_eq!(chat.current_draft().unwrap().input.value, expected);
            chat.drafts.remove(&channel);
            chat.paste("unrelated replacement", false);
            assert!(!chat.is_current_draft_target(&hover, false));
            assert!(!chat.begin_stage(&hover));
            assert!(
                chat.stage_files(&hover, vec![fixture_file("late.txt")])
                    .is_err()
            );
            assert_eq!(
                chat.current_draft().unwrap().input.value,
                "unrelated replacement"
            );
        }
    }

    #[test]
    fn send_discovers_attachment_support_before_upload_even_without_history() {
        for (supported, history_failed) in [(true, false), (true, true), (false, true)] {
            let (mut chat, channel) = open_chat();
            chat.attachment_span_support = AttachmentSpanSupport::Unknown;
            let history = chat.track(JobKind::History {
                epoch: chat.epoch,
                load: Load::Latest,
            });
            if history_failed {
                chat.complete(&history, Err(anyhow::anyhow!("history unavailable")));
            }
            let target = chat.draft_target(false).unwrap();
            chat.stage_files(&target, vec![fixture_file("body.txt")])
                .unwrap();
            let Effect::Submit(kind, Job::AttachmentSupport(id)) = chat.send(false, false) else {
                panic!("unknown support must not begin uploading or assume legacy");
            };
            assert_eq!(id, channel);
            assert!(chat.sends.is_empty());
            let request = chat.track(kind);
            chat.complete(
                &request,
                Ok(Completion::AttachmentSupport(
                    AttachmentSpanSupport::from_advertisement(supported),
                )),
            );
            let Some((JobKind::Send(id), Job::Upload(job))) = chat.next_job(false) else {
                panic!("a conclusive reply should continue the same Send");
            };
            assert_eq!(id, channel);
            let request = job
                .prepare_post_with(|| {}, |_, _, _, _| Ok(AttachmentId("exact".into())))
                .unwrap();
            let ChannelRequest::PostUser { post, .. } = request else {
                panic!("expected post")
            };
            assert_eq!(post.text, "[File 1]");
            assert_eq!(post.attachments, [AttachmentId("exact".into())]);
            assert_eq!(post.attachment_spans.len(), usize::from(supported));
        }
    }

    #[test]
    fn pending_capability_check_does_not_send_changed_draft_or_block_text() {
        let (mut chat, _) = open_chat();
        chat.attachment_span_support = AttachmentSpanSupport::Unknown;
        let target = chat.draft_target(false).unwrap();
        chat.stage_files(&target, vec![fixture_file("body.txt")])
            .unwrap();
        let Effect::Submit(kind, _) = chat.send(false, false) else {
            panic!("check not queued")
        };
        let request = chat.track(kind);
        chat.draft().unwrap().edit(EditAction::Clear);
        chat.paste("text only", false);
        let Effect::Submit(_, Job::Request(ChannelRequest::PostUser { post, .. })) =
            chat.send(false, false)
        else {
            panic!("text-only Send requires no support check");
        };
        assert_eq!(post.text, "text only");
        chat.complete(
            &request,
            Ok(Completion::AttachmentSupport(
                AttachmentSpanSupport::Supported,
            )),
        );
        assert!(!matches!(chat.next_job(false), Some((JobKind::Send(_), _))));
    }

    #[test]
    fn reverse_caret_insertions_do_not_reorder_upload_slots() {
        let (mut chat, _) = open_chat();
        chat.attachment_span_support = AttachmentSpanSupport::Supported;
        chat.paste("word", false);
        let target = chat.draft_target(false).unwrap();
        chat.stage_files(&target, vec![fixture_file("first")])
            .unwrap();
        chat.draft().unwrap().input.cursor = 0;
        chat.stage_files(&target, vec![fixture_file("second")])
            .unwrap();
        let Effect::Submit(_, Job::Upload(job)) = chat.send(false, false) else {
            panic!("upload")
        };
        let ChannelRequest::PostUser { post, .. } = job
            .prepare_post_with(
                || {},
                |file, _, _, _| Ok(AttachmentId(file.name().to_owned())),
            )
            .unwrap()
        else {
            panic!("post")
        };
        assert_eq!(post.text, "[File 2]word[File 1]");
        assert_eq!(
            post.attachments,
            [AttachmentId("first".into()), AttachmentId("second".into())]
        );
        assert_eq!(
            post.attachment_spans
                .iter()
                .map(|span| span.attachment_id.as_ref())
                .collect::<Vec<_>>(),
            ["second", "first"]
        );
    }

    #[test]
    fn only_a_confirmed_coordinator_archive_releases_its_draft_files() {
        for baseline in [false, true] {
            let (mut chat, other_id) = open_chat();
            let mut coordinator = channel("coordinator-tenure");
            let coordinator_id = coordinator.id.clone();
            coordinator.role_thread = Some(bkpr_protocol::roles::RoleThread {
                role: WorkspaceRole::Coordinator,
                archived: false,
            });
            let other = chat.catalog[&other_id].clone();
            chat.upsert(coordinator.clone());
            for (id, caption) in [
                (&other_id, "other draft"),
                (&coordinator_id, "coordinator caption"),
            ] {
                chat.select(id.clone());
                chat.paste(caption, false);
                let target = chat.draft_target(false).unwrap();
                let mut spool = super::super::composer_files::Spool::new().unwrap();
                spool.write_chunk(b"staged").unwrap();
                let file = spool
                    .finish("staged.txt".into(), "text/plain".into())
                    .unwrap();
                chat.stage_files(&target, vec![file]).unwrap();
            }
            let Effect::Submit(kind, Job::Upload(job)) = chat.send(false, false) else {
                panic!("expected an upload before posting the Coordinator draft");
            };
            let key = chat.track(kind);
            let request = job
                .prepare_post_with(|| {}, |_, _, _, _| Ok(AttachmentId("staged-id".into())))
                .unwrap();
            chat.complete(
                &key,
                Err(transport::mark_outcome_unknown(anyhow::anyhow!(
                    "post receipt lost"
                ))),
            );
            chat.reset_catalog();
            assert_eq!(chat.drafts[&coordinator_id].files.len(), 1);
            assert_eq!(chat.drafts[&other_id].files.len(), 1);

            coordinator.role_thread.as_mut().unwrap().archived = true;
            if baseline {
                chat.replace_catalog(HashMap::from([
                    (coordinator_id.clone(), coordinator),
                    (other_id.clone(), other),
                ]));
            } else {
                chat.apply_catalog_changes(vec![ChannelCatalogChange::Upsert {
                    channel: coordinator,
                }]);
            }
            assert!(chat.drafts[&coordinator_id].files.is_empty());
            assert_eq!(
                chat.drafts[&coordinator_id].input.value,
                "coordinator caption"
            );
            assert_eq!(chat.drafts[&other_id].files.len(), 1);
            assert_eq!(chat.drafts[&other_id].input.value, "other draft[File 1]");
            assert!(matches!(
                &chat.sends[&coordinator_id],
                Send::Unknown(original) if original == &request
            ));
        }
    }

    fn download_fixture() -> (Chat, ChannelId, AttachmentDescriptor) {
        static DOWNLOADS: std::sync::LazyLock<download_paths::Directory> =
            std::sync::LazyLock::new(|| {
                download_paths::Directory::new("/client/Downloads".into(), true).unwrap()
            });
        let (mut chat, channel) = open_chat();
        chat.downloads = Some(&DOWNLOADS);
        let file = AttachmentDescriptor {
            id: AttachmentId("image".into()),
            media_type: AttachmentMediaType::Png,
            alt_text: None,
            byte_len: 4096,
            file: None,
        };
        (chat, channel, file)
    }

    #[test]
    fn download_prefills_a_literal_basename_and_rejects_relative_parent_components() {
        let (mut chat, channel, file) = download_fixture();
        chat.choose_download_path(channel.clone(), file.clone());
        let enter = KeyEvent {
            key: "Enter".into(),
            modifiers: 0,
            text: String::new(),
            action: KeyAction::Press,
            unshifted_codepoint: 0,
        };
        let Effect::Submit(
            _,
            Job::File(
                owner,
                selected,
                attachment_desktop::Action::Download {
                    path,
                    overwrite: false,
                    create_base: Some(base),
                },
                _,
            ),
        ) = chat.key(&enter, true)
        else {
            panic!("confirm should save a new copy in client Downloads");
        };
        assert_eq!(owner, channel);
        assert_eq!(selected.id, file.id);
        assert_eq!(base, std::path::Path::new("/client/Downloads"));
        assert_eq!(path, base.join("attachment.png"));

        let (mut chat, channel, file) = download_fixture();
        chat.choose_download_path(channel, file);
        assert!(matches!(
            chat.path_action(
                path_form::Action::Submit("sub/../../escape.png".into()),
                true
            ),
            Effect::None
        ));
        assert!(!chat.path_prompt.as_ref().unwrap().1.can_submit(true));
        assert!(matches!(chat.key(&enter, true), Effect::None));
    }

    #[test]
    fn download_confirmation_is_read_only_safe_and_bound_to_the_exact_local_path() {
        use std::path::{Path, PathBuf};
        let existing = PathBuf::from("/client/Downloads/existing.png");
        for (entered, expected, expected_overwrite, expected_base) in [
            (
                "existing.png",
                "/client/Downloads/existing.png",
                true,
                Some("/client/Downloads"),
            ),
            (
                "different.png",
                "/client/Downloads/different.png",
                false,
                Some("/client/Downloads"),
            ),
            (
                "/client/Downloads/existing.png",
                "/client/Downloads/existing.png",
                true,
                None,
            ),
            (
                "/client/elsewhere.png",
                "/client/elsewhere.png",
                false,
                None,
            ),
        ] {
            let (mut chat, channel, file) = download_fixture();
            let Effect::Submit(kind, _) = chat.file_job(
                channel.clone(),
                file.clone(),
                attachment_desktop::Action::Download {
                    path: existing.clone(),
                    overwrite: false,
                    create_base: None,
                },
            ) else {
                panic!("expected a non-replacing download");
            };
            let key = chat.track(kind);
            let collision = Completion::File(
                file.id.clone(),
                attachment_desktop::Receipt::DestinationExists(existing.clone()),
            );
            assert!(matches!(
                chat.complete(&key, Ok(collision)),
                Some(Feedback::Toast(message)) if message.starts_with("Destination exists.")
            ));
            chat.choose_download_path(channel.clone(), file.clone());
            let (target, _) = chat.path_prompt.as_ref().expect("explicit Save form");
            assert!(target.editable(true));
            let result = chat.path_action(path_form::Action::Submit(entered.into()), true);
            let Effect::Submit(
                _,
                Job::File(
                    owner,
                    selected,
                    attachment_desktop::Action::Download {
                        path: actual,
                        overwrite,
                        create_base,
                    },
                    _,
                ),
            ) = result
            else {
                panic!("a client-local read-only download should be submitted");
            };
            assert_eq!(owner, channel);
            assert_eq!(selected.id, file.id);
            assert_eq!(actual, Path::new(expected));
            assert_eq!(overwrite, expected_overwrite);
            assert_eq!(create_base, expected_base.map(Path::new));
        }
        let (mut chat, channel, file) = download_fixture();
        chat.choose_download_path(channel, file);
        chat.close();
        assert!(matches!(
            chat.path_action(path_form::Action::Submit(existing), true),
            Effect::None
        ));
    }

    #[test]
    fn retired_file_actions_do_not_report_or_clear_the_replacement_flight() {
        let (mut chat, original, file) = download_fixture();
        let other = channel("other");
        let other_id = other.id.clone();
        chat.apply_catalog_changes(vec![ChannelCatalogChange::Upsert { channel: other }]);
        let Effect::Submit(kind, Job::File(_, _, _, cancel)) =
            chat.file_job(original, file.clone(), attachment_desktop::Action::Open)
        else {
            panic!("expected the first attachment action");
        };
        let old = chat.track(kind);
        chat.select(other_id.clone());
        assert!(cancel.is_cancelled());

        let Effect::Submit(kind, Job::File(_, _, _, cancel)) = chat.file_job(
            other_id.clone(),
            file.clone(),
            attachment_desktop::Action::Open,
        ) else {
            panic!("the new channel owns an independent attachment action");
        };
        let current = chat.track(kind);
        assert!(
            chat.complete(&old, Err(anyhow::anyhow!("cancelled")))
                .is_none()
        );
        assert!(!cancel.is_cancelled());
        assert!(matches!(
            chat.file_job(other_id, file.clone(), attachment_desktop::Action::Open),
            Effect::Notify(_)
        ));
        let receipt = Completion::File(file.id, attachment_desktop::Receipt::OpenDispatched);
        assert!(matches!(
            chat.complete(&current, Ok(receipt)),
            Some(Feedback::Toast(message)) if message == "Sent to the client desktop handler"
        ));
    }

    #[test]
    fn shutdown_cancels_a_queued_open_but_keeps_an_unknown_dispatch_receipt() {
        use super::super::{Background, finish_chat_write, jobs};

        let (mut chat, channel, file) = download_fixture();
        let Effect::Submit(kind, queued) = chat.file_job(
            channel.clone(),
            file.clone(),
            attachment_desktop::Action::Open,
        ) else {
            panic!("expected an Open action");
        };
        let key = chat.track(kind);
        chat.cancel_file_action();
        let endpoint = transport::Endpoint::unmanaged(std::path::Path::new("/unused-file-test"));
        let Err(error) = queued.run(&endpoint, || {}) else {
            panic!("cancelled Open must not dispatch");
        };
        assert_eq!(error.to_string(), "Attachment action cancelled");
        assert!(
            finish_chat_write(
                &mut chat,
                jobs::Completion {
                    key,
                    result: Ok(Background::Chat(Box::new(Err(error)))),
                },
            )
            .is_ok()
        );

        let Effect::Submit(kind, _) =
            chat.file_job(channel, file, attachment_desktop::Action::Open)
        else {
            panic!("expected an independent Open action");
        };
        let key = chat.track(kind);
        chat.cancel_file_action();
        let error = transport::mark_outcome_unknown(anyhow::anyhow!("cancelled after spawn"));
        let reported = finish_chat_write(
            &mut chat,
            jobs::Completion {
                key,
                result: Ok(Background::Chat(Box::new(Err(error)))),
            },
        )
        .unwrap_err();
        assert!(transport::outcome_unknown(&reported));
        assert_eq!(
            reported.to_string(),
            "Attachment action outcome unknown. Check the client before trying again."
        );
    }

    #[test]
    fn a_pending_selection_gates_send_and_completes_in_its_original_draft() {
        let (mut chat, id) = open_chat();
        let other = channel("other");
        let other_id = other.id.clone();
        chat.apply_catalog_changes(vec![ChannelCatalogChange::Upsert { channel: other }]);
        let target = chat.draft_target(false).unwrap();
        assert!(chat.begin_stage(&target));
        chat.paste("with attachment", false);
        assert!(matches!(chat.send(false, false), Effect::None));
        chat.select(other_id.clone());
        chat.paste("untouched", false);
        let mut spool = super::super::composer_files::Spool::new().unwrap();
        spool.write_chunk(b"\0sample\xff").unwrap();
        let file = spool
            .finish("sample.bin".into(), "application/octet-stream".into())
            .unwrap();
        chat.end_stage(&target);
        chat.stage_files(&target, vec![file]).unwrap();
        assert_eq!(chat.drafts[&id].files[0].file.size(), 8);
        assert!(chat.drafts[&other_id].files.is_empty());
        assert_eq!(chat.drafts[&other_id].input.value, "untouched");
        chat.select(id.clone());
        assert!(matches!(
            chat.send(false, false),
            Effect::Submit(JobKind::Send(_), Job::Upload(_))
        ));
        assert!(!chat.finish_composer_text(&target, None, "late", &[]));
        assert!(chat.cancel_upload());
    }

    #[test]
    fn a_role_command_cannot_fall_back_to_a_post_or_retry_an_unknown_write() {
        let (mut chat, id) = open_chat();
        chat.drafts
            .entry(id.clone())
            .or_default()
            .paste("/role coordinator none");
        assert!(matches!(chat.send(false, false), Effect::None));
        chat.set_roles_enabled(true);
        let Effect::Submit(
            kind,
            Job::Role(RoleRequest::Set {
                workspace_id,
                role: WorkspaceRole::Coordinator,
                target: None,
            }),
        ) = chat.send(false, false)
        else {
            panic!("the reserved command should be a role mutation");
        };
        assert_eq!(workspace_id, "workspace");
        let key = chat.track(kind);
        let error = transport::mark_outcome_unknown(anyhow::anyhow!("receipt lost"));
        assert!(matches!(
            chat.complete(&key, Err(error)),
            Some(Feedback::Failure { error, unknown_summary: Some(summary), .. })
                if transport::outcome_unknown(&error)
                    && summary.contains("outcome unknown")
                    && summary.contains("Check Members")
        ));
        assert!(matches!(chat.send(true, false), Effect::None));
        assert!(matches!(chat.send(false, false), Effect::None));
    }

    #[test]
    fn coordinator_success_follows_the_command_channel_and_clears_its_draft() {
        for channel_visible in [true, false] {
            let (mut chat, id) = open_chat();
            chat.drafts
                .entry(id.clone())
                .or_default()
                .paste("/role coordinator none");
            chat.set_roles_enabled(true);
            let Effect::Submit(kind, Job::Role(_)) = chat.send(false, false) else {
                panic!("expected a coordinator clear command");
            };
            let key = chat.track(kind);
            if !channel_visible {
                chat.close();
            }
            let result = chat.complete(
                &key,
                Ok(Completion::Role(RoleResponse::Updated { grant: None })),
            );
            if channel_visible {
                assert!(matches!(
                    result,
                    Some(Feedback::Toast(message)) if message == "Coordinator cleared"
                ));
            } else {
                assert!(result.is_none());
            }
            assert!(!chat.drafts.contains_key(&id));
        }
    }

    fn posted(sequence: u64) -> MessageSummary {
        MessageSummary {
            id: MessageId(format!("message-{sequence}")),
            sequence,
            author: Participant {
                id: ParticipantId("user".into()),
                kind: ParticipantKind::User,
                display_name: "User".into(),
            },
            posted_at_ms: 0,
            intent: PostIntent::default(),
            mentions: Vec::new(),
            reply_to: None,
            attachments: Vec::new(),
            mention_spans: Vec::new(),
            coordinator_addressee: None,
            event: None,
            source: None,
            role: None,
        }
    }

    pub(in crate::app) fn posted_file(chat: &mut Chat) -> MessageId {
        let file = AttachmentDescriptor {
            id: AttachmentId("posted-file".into()),
            media_type: AttachmentMediaType::Png,
            alt_text: Some("example".into()),
            byte_len: 64,
            file: None,
        };
        let mut message = posted(42);
        let id = message.id.clone();
        message.attachments.push(file.id.clone());
        let history = &mut chat.active.as_mut().unwrap().history;
        history.entries.push_back(view::Entry::new(
            CopyAction::Save,
            ChannelMessage {
                attachment_spans: Vec::new(),
                message,
                text: "original message".into(),
                attachments: vec![file],
                current_delegation: None,
                author_harness: None,
                author_model: None,
            },
        ));
        id
    }

    pub(in crate::app) fn card_point(
        chat: &Chat,
        area: bkpr_tui_framework::Rect,
        action: Option<usize>,
    ) -> (u16, u16) {
        for y in 0..area.height {
            for x in 0..area.width {
                match (action, chat.paint.hit(x, y)) {
                    (None, Some(Hit::File(_))) => return (area.x + x, area.y + y),
                    (Some(index), Some(Hit::FileAction(_, hit))) if index == hit => {
                        return (area.x + x, area.y + y);
                    }
                    _ => {}
                }
            }
        }
        panic!("posted card target was not painted");
    }

    #[test]
    fn right_click_on_card_body_or_button_replies_to_the_original_message_without_dispatch() {
        use bkpr_protocol::{ColorSource, MouseAction, MouseButton};
        use bkpr_tui_framework::{Rect, Theme};
        use termwiz::input::{Modifiers, MouseButtons, MouseEvent};

        let size = super::super::tests::size();
        let area = Rect {
            x: 0,
            y: 0,
            width: size.cols,
            height: size.rows,
        };
        for read_only in [false, true] {
            for action in [None, Some(0), Some(1)] {
                let (mut chat, _) = open_chat();
                let original = posted_file(&mut chat);
                let paint = |chat: &mut Chat| {
                    chat.paint(
                        area,
                        size,
                        &Theme::default(),
                        read_only,
                        false,
                        true,
                        [ColorSource::Default; 3],
                    );
                };
                paint(&mut chat);
                if action.is_some() {
                    let body = card_point(&chat, area, None);
                    chat.update_button_pointer(Some(body));
                    paint(&mut chat);
                }
                let (x, y) = card_point(&chat, area, action);
                // A history result can shift row indices before the next paint.
                chat.active
                    .as_mut()
                    .unwrap()
                    .history
                    .entries
                    .push_front(view::Entry::new(
                        CopyAction::Save,
                        ChannelMessage {
                            attachment_spans: Vec::new(),
                            message: posted(41),
                            text: "different message".into(),
                            attachments: Vec::new(),
                            current_delegation: None,
                            author_harness: None,
                            author_model: None,
                        },
                    ));
                let mouse = MouseEvent {
                    x,
                    y,
                    mouse_buttons: MouseButtons::RIGHT,
                    modifiers: Modifiers::empty(),
                };
                assert!(matches!(
                    chat.mouse(mouse, MouseButton::Right, MouseAction::Press, read_only),
                    Effect::None
                ));
                assert!(!chat.editor_open());
                assert!(!chat.card_focused());
                chat.paste("reply", false);
                let Effect::Submit(_, Job::Request(ChannelRequest::PostUser { post, .. })) =
                    chat.send(false, false)
                else {
                    panic!("expected a channel post");
                };
                assert_eq!(post.reply_to, (!read_only).then_some(original));
            }
        }
    }

    #[test]
    fn preview_retries_current_demand_while_an_old_canceled_attempt_stays_pending() {
        let (mut chat, channel) = open_chat();
        let attachment = AttachmentId("preview".into());
        let mut message = posted(12);
        message.attachments.push(attachment.clone());
        let (kind, Job::Request(ChannelRequest::History { .. })) = chat.next_job(true).unwrap()
        else {
            panic!("expected initial history");
        };
        let key = chat.track(kind);
        assert!(
            chat.complete(
                &key,
                Ok(Completion::History {
                    entries: vec![view::Entry::new(
                        CopyAction::Save,
                        ChannelMessage {
                            attachment_spans: Vec::new(),
                            message,
                            text: "Preview".into(),
                            attachments: vec![AttachmentDescriptor {
                                id: attachment.clone(),
                                media_type: AttachmentMediaType::Png,
                                alt_text: None,
                                byte_len: 113,
                                file: None,
                            }],
                            current_delegation: None,
                            author_harness: None,
                            author_model: None,
                        }
                    )],
                    older: false,
                    supports_attachment_spans: false,
                }),
            )
            .is_none()
        );
        let size = bkpr_protocol::Size {
            cols: 40,
            rows: 18,
            cell_width: 8,
            cell_height: 16,
        };
        let theme = bkpr_tui_framework::Theme::default();
        let paint = |chat: &mut Chat| {
            chat.paint(
                bkpr_tui_framework::Rect {
                    width: size.cols,
                    height: size.rows,
                    ..Default::default()
                },
                size,
                &theme,
                true,
                true,
                true,
                [bkpr_protocol::ColorSource::Default; 3],
            );
        };
        let request = |chat: &mut Chat| {
            let (kind, Job::Image(owner, image, request, cancel)) = chat.next_job(true).unwrap()
            else {
                panic!("expected a preview job");
            };
            assert!(!cancel.is_cancelled());
            assert_eq!(owner, channel);
            assert_eq!(image, attachment);
            assert_eq!(request, chat_images::ImageRequest::Thumbnail);
            chat.track(kind)
        };
        let reenter = |chat: &mut Chat| {
            chat.set_channel_chooser(true);
            paint(chat);
            assert!(chat.next_job(true).is_none());
            chat.set_channel_chooser(false);
            paint(chat);
        };

        paint(&mut chat);
        let first = request(&mut chat);
        reenter(&mut chat);
        let current = request(&mut chat);
        assert!(
            chat.complete(
                &first,
                Ok(Completion::Image(Some(chat_images::test_loaded(10, 10))))
            )
            .is_none()
        );
        assert!(chat.transports.is_empty());
        assert!(chat.next_job(true).is_none());
        assert!(
            chat.complete(&current, Err(anyhow::anyhow!("preview workers busy")))
                .is_none()
        );

        let point = (0..size.rows)
            .flat_map(|y| (0..size.cols).map(move |x| (x, y)))
            .find(|&(x, y)| matches!(chat.paint.hit(x, y), Some(Hit::File(_))))
            .expect("visible attachment");
        for pointer in [Some(point), None, Some(point)] {
            chat.update_button_pointer(pointer);
            paint(&mut chat);
            assert!(chat.next_job(true).is_none());
        }

        reenter(&mut chat);
        let retry = request(&mut chat);
        assert!(chat.complete(&retry, Ok(Completion::Image(None))).is_none());
        reenter(&mut chat);
        assert!(chat.next_job(true).is_none());
    }

    #[test]
    fn disabling_graphics_cancels_the_pending_inline_flight_and_fences_late_bytes() {
        let (mut chat, channel) = open_chat();
        let attachment = AttachmentId("diagram".into());
        let message = ChannelMessage {
            message: posted(12),
            text: "![diagram](attachment:diagram)".into(),
            attachments: vec![AttachmentDescriptor {
                id: attachment.clone(),
                media_type: AttachmentMediaType::Png,
                alt_text: None,
                byte_len: 113,
                file: None,
            }],
            attachment_spans: Vec::new(),
            current_delegation: None,
            author_harness: None,
            author_model: None,
        };
        let history = &mut chat.active.as_mut().unwrap().history;
        history
            .entries
            .push_back(view::Entry::new(CopyAction::Save, message));
        history.loaded = true;
        history.load = None;
        let size = bkpr_protocol::Size {
            cols: 40,
            rows: 18,
            cell_width: 8,
            cell_height: 16,
        };
        let theme = bkpr_tui_framework::Theme::default();
        let paint = |chat: &mut Chat, graphics: bool| {
            chat.paint(
                bkpr_tui_framework::Rect {
                    width: size.cols,
                    height: size.rows,
                    ..Default::default()
                },
                size,
                &theme,
                true,
                graphics,
                true,
                [bkpr_protocol::ColorSource::Default; 3],
            );
        };

        paint(&mut chat, true);
        let (kind, Job::Image(owner, image, request, cancel)) = chat.next_job(true).unwrap() else {
            panic!("expected an inline image job");
        };
        assert_eq!(owner, channel);
        assert_eq!(image, attachment);
        assert_eq!(request, chat_images::ImageRequest::InlineLegacy);
        assert!(!cancel.is_cancelled());
        let old_key = chat.track(kind);

        paint(&mut chat, false);
        assert!(cancel.is_cancelled());
        assert!(chat.next_job(true).is_none());

        paint(&mut chat, true);
        let (kind, Job::Image(owner, image, request, current_cancel)) =
            chat.next_job(true).unwrap()
        else {
            panic!("expected a replacement inline image job");
        };
        assert_eq!(owner, channel);
        assert_eq!(image, attachment);
        assert_eq!(request, chat_images::ImageRequest::InlineLegacy);
        assert!(!current_cancel.is_cancelled());
        let current_key = chat.track(kind);

        assert!(
            chat.complete(
                &old_key,
                Ok(Completion::Image(Some(chat_images::test_loaded(10, 10))))
            )
            .is_none()
        );
        assert!(chat.transports.is_empty());
        assert_eq!(chat.images.inline_dimensions(&channel, &attachment), None);

        assert!(
            chat.complete(
                &current_key,
                Ok(Completion::Image(Some(chat_images::test_loaded(10, 10))))
            )
            .is_none()
        );
        assert_eq!(chat.transports.len(), 1);
        assert_eq!(
            chat.images.inline_dimensions(&channel, &attachment),
            Some((10, 10))
        );
    }

    #[test]
    fn a_rejected_retry_does_not_unlock_an_unknown_original_post() {
        let (mut chat, id) = open_chat();
        chat.drafts
            .entry(id.clone())
            .or_default()
            .insert("hello", false);
        let Effect::Submit(kind, Job::Request(original)) = chat.send(false, false) else {
            panic!("expected an original post");
        };
        let key = chat.track(kind);
        let error = transport::mark_outcome_unknown(anyhow::anyhow!("lost receipt"));
        assert!(chat.complete(&key, Err(error)).is_some());

        for error in ["not admitted", "binding changed"] {
            let Effect::Submit(kind, Job::Request(retry)) = chat.send(true, false) else {
                panic!("expected an idempotent retry");
            };
            assert_eq!(retry, original);
            let key = chat.track(kind);
            assert!(chat.is_shutdown_write(&key));
            assert!(chat.has_unknown_send());
            assert!(
                chat.complete(&key, Err(anyhow::anyhow!("{error}")))
                    .is_some()
            );
            assert!(matches!(chat.send(false, false), Effect::None));
            assert!(chat.has_unknown_send());
        }

        let Effect::Submit(kind, Job::Request(retry)) = chat.send(true, false) else {
            panic!("expected an idempotent retry");
        };
        assert_eq!(retry, original);
        let key = chat.track(kind);
        let response = ChannelResponse::Posted {
            channel_id: Some(id.clone()),
            message: posted(13),
            wake_count: 0,
            attention: false,
            reply_ack: None,
        };
        assert!(
            chat.complete(&key, Ok(Completion::Response(response)))
                .is_none()
        );
        assert!(!chat.has_unknown_send());
        assert!(!chat.drafts.contains_key(&id));
    }

    #[test]
    fn management_receipt_cannot_replace_ordered_policy_or_consume_a_badge_transition() {
        let (mut chat, id) = open_chat();
        chat.start_editor(false);
        let key = chat.track(editor_write(&chat, None));
        let mut latest = channel("desk");
        latest.membership = MembershipMode::Explicit;
        latest.settings.attention_reports = !latest.settings.attention_reports;
        chat.take_lines();
        chat.apply_catalog_changes(vec![ChannelCatalogChange::Upsert {
            channel: latest.clone(),
        }]);
        assert!(chat.take_lines().is_none(), "policy isn't in the sidebar");

        let mut stale = channel("desk");
        stale.unread_attention = true;
        let receipt = Completion::Response(ChannelResponse::Channel { channel: stale });
        assert!(chat.complete(&key, Ok(receipt)).is_none());
        assert_eq!(chat.catalog[&id], latest);
        assert!(chat.take_lines().is_none());

        latest.unread_attention = true;
        chat.apply_catalog_changes(vec![ChannelCatalogChange::Upsert { channel: latest }]);
        assert!(
            chat.take_lines().unwrap().workspaces["workspace"]
                .attention
                .is_some()
        );
    }

    #[test]
    fn the_sidebar_line_shows_the_last_channel_until_one_needs_attention() {
        let mut chat = Chat::default();
        let mut elsewhere = channel("elsewhere");
        elsewhere.workspace_id = "other".into();
        chat.replace_catalog(
            [channel("desk"), channel("review"), elsewhere]
                .into_iter()
                .map(|entry| (entry.id.clone(), entry))
                .collect(),
        );
        let line = |chat: &mut Chat| {
            let lines = chat.take_lines().expect("the line changed").workspaces;
            assert_eq!(lines["other"].channel, "#elsewhere");
            assert_eq!(lines["other"].attention, None);
            let line = &lines["workspace"];
            (line.channel.clone(), line.attention.clone())
        };
        let unread = |name: &str, count| {
            let mut entry = channel(name);
            entry.unread_attention = true;
            entry.unread_attention_count = count;
            entry
        };
        assert_eq!(line(&mut chat), ("#desk".into(), None));
        assert!(chat.take_lines().is_none());

        chat.open("workspace".into());
        chat.select(channel("review").id);
        chat.close();
        assert_eq!(line(&mut chat), ("#review".into(), None));

        for (count, text) in [
            (1, "1 needs attention"),
            (2, "2 need attention"),
            // An older daemon only says that something is unread.
            (0, "needs attention"),
        ] {
            chat.upsert(unread("desk", count));
            assert_eq!(line(&mut chat), ("#desk".into(), Some(text.into())));
        }
        chat.upsert(unread("review", 1));
        let several = "2 channels need attention";
        assert_eq!(line(&mut chat), (String::new(), Some(several.into())));
        chat.upsert(unread("desk", 2));
        let several = "3 need attention · 2 channels";
        assert_eq!(line(&mut chat), (String::new(), Some(several.into())));

        chat.upsert(channel("desk"));
        chat.upsert(channel("review"));
        assert_eq!(line(&mut chat), ("#review".into(), None));
    }

    #[test]
    fn chat_lines_detail_every_channel_that_needs_attention() {
        let mut chat = Chat::default();
        assert!(chat.take_lines().is_none());
        chat.reset_catalog();
        assert_eq!(chat.take_lines().unwrap().catalog, ChatCatalog::Loading);

        let entry = |name: &str, workspace: &str, count: Option<u32>| {
            let mut entry = channel(name);
            entry.workspace_id = workspace.into();
            entry.unread_attention = count.is_some();
            entry.unread_attention_count = count.unwrap_or(0);
            (entry.id.clone(), entry)
        };
        chat.replace_catalog(HashMap::from([
            entry("review", "workspace", Some(12)),
            entry("team", "workspace", Some(1)),
            entry("desk", "workspace", Some(2)),
            // Ordinary unread posts, up to sequence 12, aren't attention.
            entry("quiet", "workspace", None),
            entry("elsewhere", "other", Some(7)),
        ]));
        let attention = |name: &str, posts| ChannelAttention {
            name: name.into(),
            posts: NonZeroU32::new(posts),
        };
        let lines = chat.take_lines().unwrap();
        assert_eq!(lines.catalog, ChatCatalog::Ready);
        let channels = &lines.workspaces["workspace"].channels;
        assert_eq!(
            *channels,
            [
                attention("#desk", 2),
                attention("#team", 1),
                attention("#review", 12),
            ]
        );
        assert_eq!(attention_posts(channels), Some(15));
        assert_eq!(
            lines.workspaces["other"].channels,
            [attention("#elsewhere", 7)]
        );

        let (_, legacy) = entry("team", "workspace", Some(0));
        chat.upsert(legacy);
        let lines = chat.take_lines().unwrap();
        let channels = &lines.workspaces["workspace"].channels;
        assert_eq!(channels[1], attention("#team", 0));
        assert_eq!(channels[1].posts, None);
        assert_eq!(attention_posts(channels), None);

        chat.catalog_error(&anyhow::anyhow!("stream closed"));
        let lines = chat.take_lines().unwrap();
        assert_eq!(
            lines.catalog,
            ChatCatalog::Unavailable("stream closed".into())
        );
        assert!(lines.workspaces["workspace"].channels.is_empty());
    }

    #[test]
    fn create_receipt_only_seeds_missing_entry_without_publishing_attention() {
        let (mut chat, _) = open_chat();
        chat.start_editor(true);
        let key = chat.track(editor_write(&chat, None));
        let mut created = channel("created");
        created.unread_attention = true;
        let receipt = Completion::Response(ChannelResponse::Channel {
            channel: created.clone(),
        });
        assert!(chat.complete(&key, Ok(receipt)).is_none());
        assert_eq!(chat.summary().map(|entry| &entry.id), Some(&created.id));
        assert_eq!(
            chat.take_lines().unwrap().workspaces["workspace"].attention,
            None
        );
        chat.upsert(created.clone());
        assert!(
            chat.take_lines().unwrap().workspaces["workspace"]
                .attention
                .is_some()
        );

        chat.start_editor(true);
        let key = chat.track(editor_write(&chat, None));
        let receipt = Completion::Response(ChannelResponse::Channel {
            channel: channel("created"),
        });
        assert!(chat.complete(&key, Ok(receipt)).is_none());
        assert_eq!(chat.summary(), Some(&created));
    }

    #[test]
    fn repeated_history_boundary_does_not_request_the_same_page_twice() {
        let (mut chat, _) = open_chat();
        let boundary = Load::Older(6);
        let history = &mut chat.active.as_mut().unwrap().history;
        history.anchor = Some(Anchor {
            sequence: 6,
            line: 0,
        });
        history.load = Some(boundary.clone());
        let (kind, _) = chat.next_job(false).unwrap();
        let key = chat.track(kind);
        chat.active.as_mut().unwrap().history.load = Some(boundary);
        assert!(chat.next_job(false).is_none());
        let entry = view::Entry::new(
            CopyAction::Save,
            ChannelMessage {
                attachment_spans: Vec::new(),
                message: posted(5),
                text: "older".into(),
                attachments: Vec::new(),
                current_delegation: None,
                author_harness: None,
                author_model: None,
            },
        );
        let page = Completion::History {
            entries: vec![entry],
            older: true,
            supports_attachment_spans: false,
        };
        assert!(chat.complete(&key, Ok(page)).is_none());
        assert!(chat.next_job(false).is_none());
    }

    #[test]
    fn same_mark_read_is_not_requeued_behind_its_in_flight_request() {
        let (mut chat, _) = open_chat();
        let history = &mut chat.active.as_mut().unwrap().history;
        history.load = None;
        history.anchor = Some(Anchor {
            sequence: 12,
            line: 0,
        });
        history.visible_through = 12;
        chat.attend(true, false);
        let (kind, _) = chat.next_job(false).unwrap();
        let key = chat.track(kind);
        chat.attend(true, false);
        chat.explicit_read();
        assert!(matches!(
            chat.complete(&key, Err(anyhow::anyhow!("rejected"))),
            Some(Feedback::Failure { summary, .. }) if summary.contains("Alt-m")
        ));
        chat.attend(true, false);
        assert!(chat.next_job(false).is_none());
        chat.explicit_read();
        assert!(matches!(
            chat.next_job(false),
            Some((JobKind::Mark { through: 12, .. }, _))
        ));
    }

    #[test]
    fn mention_roster_follows_empty_and_over_membership_cap_pages() {
        let (mut chat, id) = open_chat();
        let draft = chat.drafts.entry(id.clone()).or_default();
        assert!(draft.insert("@", true));
        let active = chat.active.as_mut().unwrap();
        active.history.load = None;
        active.history.anchor = Some(Anchor {
            sequence: 12,
            line: 0,
        });
        let size = bkpr_protocol::Size {
            cols: 40,
            rows: 12,
            cell_width: 8,
            cell_height: 16,
        };
        chat.paint(
            bkpr_tui_framework::Rect {
                width: size.cols,
                height: size.rows,
                ..Default::default()
            },
            size,
            &bkpr_tui_framework::Theme::default(),
            false,
            false,
            true,
            [bkpr_protocol::ColorSource::Default; 3],
        );

        let limit = usize::from(MAX_PAGE_LIMIT);
        let bound_pages = MAX_MEMBERS.div_ceil(limit);
        let mut cursor = None;
        for page in 0..=bound_pages + 1 {
            let (kind, Job::Request(ChannelRequest::UserRoster { after, limit, .. })) =
                chat.next_job(false).unwrap()
            else {
                panic!("expected a roster continuation");
            };
            assert_eq!(after, cursor);
            assert_eq!(limit, MAX_PAGE_LIMIT);
            let key = chat.track(kind);
            let participants = if page == 0 {
                Vec::new()
            } else {
                (0..usize::from(limit))
                    .map(|index| {
                        let id = ParticipantId(format!("p-{page:04}-{index:04}"));
                        let live = page <= bound_pages || index == 0;
                        ChannelRosterEntry {
                            model: None,
                            participant: Participant {
                                id: id.clone(),
                                kind: if live || index == 1 {
                                    ParticipantKind::Agent
                                } else {
                                    ParticipantKind::User
                                },
                                display_name: id.0.clone(),
                            },
                            binding: live.then(|| ChannelMentionBinding {
                                participant_id: id,
                                launch_id: "launch".into(),
                                binding_generation: 1,
                            }),
                            role: None,
                        }
                    })
                    .collect()
            };
            cursor = (page <= bound_pages).then(|| ParticipantId(format!("p-{page:04}-zzzz")));
            let response = ChannelResponse::UserRoster {
                participants,
                next_after: cursor.clone(),
            };
            assert!(
                chat.complete(&key, Ok(Completion::Response(response)))
                    .is_none()
            );
            assert_eq!(
                chat.active.as_ref().unwrap().members.ready,
                cursor.is_none()
            );
        }
        let roster = &chat.active.as_ref().unwrap().members.entries;
        let choices: Vec<_> = chat.drafts[&id]
            .choices(roster, usize::MAX)
            .filter_map(|(_, entry, _)| match entry {
                crate::app::chat_draft::Choice::Agent(entry) => Some(entry),
                _ => None,
            })
            .collect();
        assert_eq!(choices.len(), bound_pages * limit + 1);
        assert_eq!(
            choices.last().unwrap().participant.id.0,
            format!("p-{:04}-0000", bound_pages + 1)
        );
        assert!(chat.next_job(false).is_none());
    }

    #[test]
    fn revisiting_a_channel_keeps_its_anchor_but_catalog_reset_retires_history() {
        let mut chat = Chat::default();
        let catalog = [channel("desk"), channel("team")].map(|entry| (entry.id.clone(), entry));
        let [(desk, _), (team, _)] = &catalog;
        chat.replace_catalog(catalog.clone().into_iter().collect());
        chat.open("workspace".into());
        let history = &mut chat.active.as_mut().unwrap().history;
        history.loaded = true;
        history.anchor = Some(Anchor {
            sequence: 6,
            line: 2,
        });
        chat.select(team.clone());
        assert!(!chat.active.as_ref().unwrap().history.loaded);
        chat.select(desk.clone());
        assert!(
            chat.active
                .as_ref()
                .unwrap()
                .history
                .anchor
                .is_some_and(|anchor| { anchor.sequence == 6 && anchor.line == 2 })
        );
        chat.reset_catalog();
        chat.replace_catalog(catalog.into_iter().collect());
        assert!(!chat.active.as_ref().unwrap().history.loaded);
    }
}
