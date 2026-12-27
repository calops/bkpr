mod composer;
mod images;

use super::{Catalog, Page, PaneBrowser};
use crate::EndpointRequest;
use bkpr_foreground_transport::{
    AttachmentDescriptor, AttachmentId, ChannelEntry, ChannelId, ChannelPage, ChannelUpdate,
    DownloadedAttachment, HistoryBound, HistoryPage, MAX_ATTACHMENT_BYTES, MessageEntry,
    PostIntent, download_attachment_with_progress, find_workspace_channel, list_workspace_channels,
    new_post_key, read_channel_history, upload_channel_file, watch_channel,
};
pub(super) use bkpr_mobile_core::chat_reader::ChatTarget;
use bkpr_mobile_core::{
    chat_history::{self, LiveChange, Post, PostRows},
    chat_reader::{self, CatalogLookup, CatalogNext, LookupState, Retry, TargetStep, WatchState},
};
use bkpr_mobile_preview::{
    ChannelChoice, ChatAttachment, ChatIntent, ChatPage, ChatPreview, ChatRow, Styled, chat_blocks,
};
pub(super) use composer::Composer;
use slint::{Model, ModelRc, VecModel};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

const LOOKUP_DEADLINE: Duration = Duration::from_secs(30);
const UPLOAD_DEADLINE: Duration = Duration::from_secs(600);
static NEXT_TRANSFER: AtomicU64 = AtomicU64::new(1);

type Export = dyn Fn(u64, &DownloadedAttachment) -> anyhow::Result<()>;

pub use bkpr_mobile_core::platform::AttachmentExportObserver;
use bkpr_mobile_core::platform::ExportTransfer;

struct NoopObserver;

impl AttachmentExportObserver for NoopObserver {
    fn started(&self, _: u64, _: &str) {}
    fn progress(&self, _: u64, _: u64, _: u64) {}
    fn ended(&self, _: u64) {}
}

struct DownloadedExport {
    attachment: DownloadedAttachment,
    transfer: ExportTransfer,
}

pub(super) struct AttachmentExport {
    directory: PathBuf,
    publish: Box<Export>,
    observer: Arc<dyn AttachmentExportObserver>,
}

#[derive(Clone)]
struct AttachmentTarget {
    host: String,
    endpoint: Arc<EndpointRequest>,
    panes: Arc<crate::PaneCatalog>,
    channel: ChannelEntry,
}

struct PendingUpload {
    target: AttachmentTarget,
    upload_id: u64,
    temp: RemoveFile,
    name: String,
    mime: String,
}

struct PendingPick {
    pick_id: i32,
    target: AttachmentTarget,
    caret: i32,
    draft_revision: u64,
}

#[derive(Default)]
pub(super) struct AttachmentFlow {
    picker: Option<Rc<dyn Fn(i32) -> anyhow::Result<()>>>,
    next_pick: i32,
    pending_pick: Option<PendingPick>,
    pending_upload: Option<PendingUpload>,
    active_upload: Option<(AttachmentTarget, u64)>,
}

struct RemoveFile(PathBuf);
impl Drop for RemoveFile {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

fn discard_temp(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Foreground work to restart after a lifecycle pause, independent of manual retries.
#[derive(Clone, Copy)]
pub(super) enum ResumeChat {
    Channels,
    Watch,
}

#[derive(Clone, Copy)]
pub(super) struct Anchor {
    y: f32,
    follows: bool,
}

pub(super) struct RetainedChat {
    workspace: String,
    chat: Chat,
    anchor: Anchor,
}

impl Catalog {
    fn retain_chat(&mut self, anchor: Anchor) {
        let Some(workspace) = self
            .panes
            .as_ref()
            .and_then(|panes| panes.workspaces.get(self.workspace?))
        else {
            return;
        };
        if self.chat.channels.is_none() {
            return;
        }
        let mut chat = std::mem::take(&mut self.chat);
        chat.retain();
        self.retained_chat = Some(RetainedChat {
            workspace: workspace.workspace_id.clone(),
            chat,
            anchor,
        });
    }

    fn take_retained_chat(&mut self, workspace: &str) -> Option<RetainedChat> {
        if self
            .retained_chat
            .as_ref()
            .is_some_and(|c| c.workspace == workspace)
        {
            self.retained_chat.take()
        } else {
            None
        }
    }
}

impl RetainedChat {
    pub(super) fn workspace(&self) -> &str {
        &self.workspace
    }
}

pub(super) type Chat = chat_reader::Reader<Rows, Anchor, images::Images>;
type History = chat_history::History<Rows>;

/// Slint's rows of one history page.
#[derive(Clone, Default)]
pub(super) struct Rows(Rc<VecModel<ChatRow>>);

impl PostRows for Rows {
    fn extend(&mut self, messages: impl Iterator<Item = MessageEntry>) {
        self.0
            .extend(messages.map(|message| chat_row(message.into())));
    }

    fn count(&self) -> usize {
        self.0.row_count()
    }
}

impl Rows {
    fn page(&self) -> ChatPage {
        ChatPage {
            rows: self.0.clone().into(),
        }
    }

    fn contains(&self, id: &str) -> bool {
        !id.is_empty() && self.0.iter().any(|row| row.id.as_str() == id)
    }
}

fn chat_row(post: Post<Styled>) -> ChatRow {
    let attachments = post
        .attachments
        .into_iter()
        .map(|attachment| ChatAttachment {
            id: attachment.id.into(),
            name: attachment.name.into(),
            description: attachment.description.into(),
            size: attachment.size.into(),
            glyph: attachment.glyph.into(),
            previewable: attachment.previewable,
            byte_len: i32::try_from(attachment.byte_len).unwrap_or(i32::MAX),
            inline_action: attachment.inline_action.into(),
        });
    ChatRow {
        id: post.id.into(),
        author: post.author.into(),
        timestamp: post.timestamp.into(),
        body: chat_blocks(post.body),
        intent: match post.intent {
            PostIntent::Note => ChatIntent::Note,
            PostIntent::Report => ChatIntent::Report,
            PostIntent::Question => ChatIntent::Question,
        },
        reply: post.reply,
        source: post.source,
        coordinator: post.coordinator,
        backend: post.backend,
        attachments: ModelRc::new(attachments.collect::<VecModel<_>>()),
    }
}

fn posts(history: &History) -> impl Iterator<Item = ChatRow> {
    history.pages.iter().flat_map(|page| page.rows.0.iter())
}

impl PaneBrowser {
    pub(super) fn bind_chat(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner.view.on_dismiss_chat_post_toast(move || {
            if let Some(owner) = weak.upgrade() {
                owner.view.set_chat_post_toast(Default::default());
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_open_workspace_chat(move |id| {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && owner.page.get() == Page::Workspaces
                && owner.select_workspace(&id)
            {
                owner.open_workspace_chat();
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_choose_chat_channel(move |id| {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && owner.page.get() == Page::History
            {
                owner.open_channel_user(&id);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_page_chat_channels(move || {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && owner.page.get() == Page::History
            {
                owner.load_channels(CatalogLookup::Page);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_read_page(move |direction| {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && owner.view.get_chat_live()
                && owner.page.get() == Page::History
            {
                let bound = owner.remotes.borrow().selected().and_then(|catalog| {
                    let chat = &catalog.chat;
                    if matches!(chat.history_lookup, LookupState::Idle) {
                        chat.history.bound(direction)
                    } else {
                        None
                    }
                });
                if let Some(bound) = bound {
                    owner.load_history(bound);
                }
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_retry_chat(move || {
            if let Some(owner) = weak.upgrade()
                && owner.view.get_can_connect()
                && owner.page.get() == Page::History
            {
                owner.retry_chat();
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_preview_attachment(move |channel, post, id| {
            if let Some(owner) = weak.upgrade()
                && owner.is_channel(&channel)
                && owner.view.get_chat_live()
            {
                if let Some(action) = id.strip_prefix(":styled:") {
                    owner.activate_inline_attachment(&post, action);
                } else {
                    owner.preview_attachment(&post, &id, false);
                }
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_open_link(move |channel, url| {
            if let Some(owner) = weak.upgrade() {
                owner.open_external_link(&channel, &url);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_save_attachment(move |channel, post, id| {
            if let Some(owner) = weak.upgrade()
                && owner.is_channel(&channel)
                && owner.view.get_chat_live()
            {
                owner.save_attachment(&post, &id);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_attach_chat(move || {
            if let Some(owner) = weak.upgrade() {
                owner.request_attachment_picker();
            }
        });
        let weak = Rc::downgrade(owner);
        owner
            .view
            .on_attachment_picked(move |path, name, mime, error, pick_id| {
                if let Some(owner) = weak.upgrade() {
                    owner.attachment_picked(
                        pick_id,
                        path.to_string(),
                        name.to_string(),
                        mime.to_string(),
                        error.to_string(),
                    );
                }
            });
        Self::bind_chat_images(owner);
        Self::bind_composer(owner);
    }

    /// Bind the native host's OS document picker. The callback runs on the event
    /// thread and must launch the picker without blocking; its result returns through
    /// the window's `attachment-picked` callback with a private readable path.
    pub fn configure_attachment_picker(
        &self,
        launch: impl Fn(i32) -> anyhow::Result<()> + 'static,
    ) {
        self.attachment.borrow_mut().picker = Some(Rc::new(launch));
        self.view.set_chat_attachments_supported(true);
        self.publish_selected_composer();
    }

    pub(super) fn attachment_picker_configured(&self) -> bool {
        self.attachment.borrow().picker.is_some()
    }

    pub(super) fn attachment_pick_pending(&self) -> bool {
        self.attachment.borrow().pending_pick.is_some()
    }

    fn publish_selected_composer(&self) {
        let remotes = self.remotes.borrow();
        if let Some(catalog) = remotes.selected() {
            self.publish_composer(catalog);
        }
    }

    fn attachment_target_current(&self, target: &AttachmentTarget) -> bool {
        if self.page.get() != Page::History {
            return false;
        }
        let remotes = self.remotes.borrow();
        let Some(catalog) = remotes.selected() else {
            return false;
        };
        catalog.row.id.as_str() == target.host
            && Arc::ptr_eq(&catalog.endpoint, &target.endpoint)
            && catalog
                .panes
                .as_ref()
                .is_some_and(|panes| Arc::ptr_eq(panes, &target.panes))
            && catalog.chat.selected.as_ref().is_some_and(|channel| {
                channel.id == target.channel.id
                    && channel.workspace_id == target.channel.workspace_id
                    && channel.can_post
                    && !channel.direct
            })
    }

    fn request_attachment_picker(self: &Rc<Self>) {
        if self.page.get() != Page::History
            || !self.view.get_can_connect()
            || !self.view.get_chat_live()
        {
            return;
        }
        let (target, draft_revision) = {
            let remotes = self.remotes.borrow();
            let Some(catalog) = remotes.selected() else {
                return;
            };
            if catalog.endpoint.identity.uses_visit_password() {
                return;
            }
            let Some(panes) = catalog.panes.clone() else {
                return;
            };
            let Some(channel) = catalog.chat.selected.clone() else {
                return;
            };
            if !channel.can_post || channel.direct {
                return;
            }
            let draft = composer::Target::new(&panes.session, &channel);
            if !catalog.composer.can_upload(draft) {
                return;
            }
            (
                AttachmentTarget {
                    host: catalog.row.id.to_string(),
                    endpoint: catalog.endpoint.clone(),
                    panes,
                    channel,
                },
                catalog.composer.draft_revision(),
            )
        };
        let caret = self.view.get_chat_caret_byte_offset();
        let (launch, pick_id) = {
            let mut flow = self.attachment.borrow_mut();
            if flow.pending_pick.is_some() || flow.pending_upload.is_some() {
                return;
            }
            let Some(launch) = flow.picker.clone() else {
                return;
            };
            flow.next_pick = flow.next_pick.wrapping_add(1);
            if flow.next_pick == 0 {
                flow.next_pick = 1;
            }
            let pick_id = flow.next_pick;
            flow.pending_pick = Some(PendingPick {
                pick_id,
                target,
                caret,
                draft_revision,
            });
            (launch, pick_id)
        };
        self.publish_selected_composer();
        if let Err(error) = launch(pick_id) {
            let mut flow = self.attachment.borrow_mut();
            if flow
                .pending_pick
                .as_ref()
                .is_some_and(|pending| pending.pick_id == pick_id)
            {
                flow.pending_pick = None;
            }
            drop(flow);
            self.publish_selected_composer();
            self.set_post_status(slint::format!("Could not open file picker: {error:#}"));
        }
    }

    fn attachment_picked(
        self: &Rc<Self>,
        pick_id: i32,
        path: String,
        name: String,
        mime: String,
        error: String,
    ) {
        let pending = {
            let mut flow = self.attachment.borrow_mut();
            match flow.pending_pick.as_ref() {
                Some(pending) if pending.pick_id == pick_id => flow.pending_pick.take(),
                _ => None,
            }
        };
        let Some(PendingPick {
            target,
            caret,
            draft_revision,
            ..
        }) = pending
        else {
            if !path.is_empty() {
                discard_temp(Path::new(&path));
            }
            return;
        };
        if !error.is_empty() {
            if !path.is_empty() {
                discard_temp(Path::new(&path));
            }
            if self.attachment_target_current(&target) {
                self.publish_selected_composer();
                self.set_post_status(slint::format!("Attachment picker failed: {error}"));
            }
            return;
        }
        if path.is_empty() {
            self.publish_selected_composer();
            return;
        }
        if !self.attachment_target_current(&target) {
            discard_temp(Path::new(&path));
            return;
        }
        let name = if name.is_empty() {
            "attachment".to_owned()
        } else {
            name
        };
        let mime = if mime.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            mime
        };
        let stage = {
            let mut remotes = self.remotes.borrow_mut();
            let Some(catalog) = remotes.selected_mut() else {
                discard_temp(Path::new(&path));
                return;
            };
            if self.view.get_chat_draft_edit_unsettled()
                || catalog.composer.draft_revision() != draft_revision
            {
                Err("Draft changed while choosing the attachment; choose it again.".into())
            } else {
                let draft = composer::Target::new(&target.panes.session, &target.channel);
                catalog
                    .composer
                    .begin_upload(draft, name.clone(), caret, &mime)
                    .map(|(id, after)| {
                        self.restore_composer_text_at(catalog, after, after);
                        id
                    })
            }
        };
        let upload_id = match stage {
            Ok(id) => id,
            Err(error) => {
                discard_temp(Path::new(&path));
                self.publish_selected_composer();
                self.set_post_status(error.into());
                return;
            }
        };
        self.attachment.borrow_mut().pending_upload = Some(PendingUpload {
            target,
            upload_id,
            temp: RemoveFile(PathBuf::from(path)),
            name,
            mime,
        });
        self.publish_selected_composer();
        self.start_pending_attachment_upload();
    }

    fn start_pending_attachment_upload(self: &Rc<Self>) {
        if self.page.get() != Page::History || !self.view.get_can_connect() {
            return;
        }
        if self.runtime.borrow().chat_upload_busy() {
            return;
        }
        let pending = {
            let mut flow = self.attachment.borrow_mut();
            let current = flow
                .pending_upload
                .as_ref()
                .is_some_and(|pending| self.attachment_target_current(&pending.target));
            if !current {
                let had_pending = flow.pending_upload.take().is_some();
                drop(flow);
                if had_pending {
                    self.publish_selected_composer();
                }
                return;
            }
            flow.pending_upload.take().expect("pending upload checked")
        };
        let still_uploading = {
            let remotes = self.remotes.borrow();
            remotes.selected().is_some_and(|catalog| {
                let (Some(panes), Some(channel)) =
                    (catalog.panes.as_deref(), catalog.chat.selected.as_ref())
                else {
                    return false;
                };
                catalog.composer.is_uploading(
                    composer::Target::new(&panes.session, channel),
                    pending.upload_id,
                )
            })
        };
        if !still_uploading {
            drop(pending);
            self.publish_selected_composer();
            return;
        }
        let path = pending.temp.0.clone();
        let cleanup = pending.temp;
        let target = pending.target.clone();
        let upload_id = pending.upload_id;
        self.attachment.borrow_mut().active_upload = Some((target.clone(), upload_id));
        let endpoint = pending.target.endpoint;
        let panes = pending.target.panes;
        let channel = pending.target.channel;
        let name = pending.name;
        let mime = pending.mime;
        let weak = Rc::downgrade(self);
        let completed_target = target.clone();
        let started = self.runtime.borrow_mut().start_chat_upload(
            move |cancelled| async move {
                let _cleanup = cleanup;
                let key = new_post_key()?;
                upload_channel_file(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    &channel,
                    &path,
                    &name,
                    &mime,
                    key,
                    UPLOAD_DEADLINE,
                    async move {
                        let _ = cancelled.await;
                    },
                )
                .await
            },
            move |result| {
                if let Some(owner) = weak.upgrade() {
                    owner.complete_attachment_upload(completed_target, upload_id, result);
                    owner.start_pending_attachment_upload();
                }
            },
        );
        if let Err(error) = started {
            self.complete_attachment_upload(target, upload_id, Err(error));
        }
    }

    fn complete_attachment_upload(
        self: &Rc<Self>,
        target: AttachmentTarget,
        upload_id: u64,
        result: anyhow::Result<AttachmentDescriptor>,
    ) {
        let mut flow = self.attachment.borrow_mut();
        if flow.active_upload.as_ref().is_some_and(|(active, id)| {
            *id == upload_id
                && active.host == target.host
                && Arc::ptr_eq(&active.endpoint, &target.endpoint)
        }) {
            flow.active_upload = None;
        }
        drop(flow);
        let visible = self.attachment_target_current(&target);
        let authority_changed = result
            .as_ref()
            .err()
            .is_some_and(|error| error.is::<bkpr_foreground_transport::AuthorityChanged>());
        let error = result.as_ref().err().map(|error| format!("{error:#}"));
        let mut remotes = self.remotes.borrow_mut();
        let Some(catalog) = remotes
            .get_mut(&target.host)
            .filter(|catalog| Arc::ptr_eq(&catalog.endpoint, &target.endpoint))
        else {
            return;
        };
        let draft = composer::Target::new(&target.panes.session, &target.channel);
        if visible
            && !authority_changed
            && self.view.get_chat_draft_edit_unsettled()
            && let Some(error) = error
        {
            catalog
                .composer
                .defer_upload_failure(draft, upload_id, error);
            return;
        }
        let completion = catalog.composer.finish_upload(
            draft,
            upload_id,
            result.map_err(|error| format!("{error:#}")),
        );
        if matches!(completion, composer::UploadCompletion::Stale) {
            return;
        }
        if authority_changed {
            drop(remotes);
            let message = slint::format!(
                "Connection authority changed: {}",
                error.unwrap_or_default()
            );
            if self.is_selected_remote(&target.host) {
                self.selected_authority_failed(message, "");
            } else {
                self.host_failed(&target.host, message, true);
            }
            return;
        }
        if visible {
            if let composer::UploadCompletion::Removed(range) = completion {
                self.restore_composer_after_marker_removal(catalog, range);
            }
            self.publish_composer(catalog);
            if let Some(error) = error {
                self.set_post_status(slint::format!("Attachment upload failed: {error}"));
            }
        }
    }

    fn cancel_composer_upload(&self, host: &str, endpoint: &Arc<EndpointRequest>, id: u64) {
        let same_target = |target: &AttachmentTarget| {
            target.host == host && Arc::ptr_eq(&target.endpoint, endpoint)
        };
        let mut flow = self.attachment.borrow_mut();
        if flow
            .pending_upload
            .as_ref()
            .is_some_and(|pending| pending.upload_id == id && same_target(&pending.target))
        {
            flow.pending_upload = None;
        }
        let active = flow
            .active_upload
            .as_ref()
            .is_some_and(|(target, active_id)| *active_id == id && same_target(target));
        drop(flow);
        if active {
            self.runtime.borrow_mut().stop_chat_upload();
        }
    }

    pub(super) fn cancel_attachment_work(&self, clear_picker: bool) {
        self.runtime.borrow_mut().stop_chat_upload();
        if clear_picker {
            let mut flow = self.attachment.borrow_mut();
            flow.pending_upload.take();
            flow.pending_pick = None;
        }
        if !clear_picker {
            return;
        }
        let mut remotes = self.remotes.borrow_mut();
        if let Some(catalog) = remotes.selected_mut() {
            let selected = catalog
                .panes
                .as_deref()
                .zip(catalog.chat.selected.as_ref())
                .filter(|(_, channel)| {
                    self.view.get_chat_channel_id().as_str() == channel.id.as_ref()
                })
                .map(|(panes, channel)| composer::Target::new(&panes.session, channel));
            let defer = selected.is_some() && self.view.get_chat_draft_edit_unsettled();
            if let Some(range) = catalog.composer.cancel_uploading(selected, defer) {
                self.restore_composer_after_marker_removal(catalog, range);
            }
            self.publish_composer(catalog);
        }
    }

    pub(super) fn resume_pending_attachment_upload(self: &Rc<Self>) {
        self.start_pending_attachment_upload();
    }

    /// Configure an explicit user-facing file export. The directory must be
    /// app-private. `publish` may retain a duplicate of the verified file handle
    /// for a platform worker but must return without copying file contents.
    pub fn configure_attachment_export(
        &self,
        directory: PathBuf,
        publish: impl Fn(&DownloadedAttachment) -> anyhow::Result<()> + 'static,
    ) {
        self.configure_attachment_export_with_observer(
            directory,
            move |_, attachment| publish(attachment),
            NoopObserver,
        );
    }

    /// Configure an explicit user-facing file export and observe its download
    /// lifecycle before platform handoff. `publish` receives the transfer identity
    /// so the platform can continue the same transfer while copying the handled file.
    pub fn configure_attachment_export_with_observer(
        &self,
        directory: PathBuf,
        publish: impl Fn(u64, &DownloadedAttachment) -> anyhow::Result<()> + 'static,
        observer: impl AttachmentExportObserver + 'static,
    ) {
        self.attachment_export.replace(Some(AttachmentExport {
            directory,
            publish: Box::new(publish),
            observer: Arc::new(observer),
        }));
        self.view.set_attachment_export_supported(true);
    }

    fn activate_inline_attachment(self: &Rc<Self>, post: &str, action: &str) {
        if action.is_empty() {
            return;
        }
        let attachment = self.remotes.borrow().selected().and_then(|catalog| {
            let row = catalog
                .chat
                .history
                .pages
                .iter()
                .flat_map(|page| page.rows.0.iter())
                .find(|row| row.id == post)?;
            row.attachments
                .iter()
                .find(|attachment| attachment.inline_action == action)
        });
        if let Some(attachment) = attachment {
            if attachment.previewable {
                self.preview_attachment(post, &attachment.id, true);
            } else {
                self.save_attachment(post, &attachment.id);
            }
        }
    }

    fn attachment_target(
        &self,
        post: &str,
        id: &str,
        preview: bool,
    ) -> Option<(
        Arc<crate::EndpointRequest>,
        Arc<bkpr_foreground_transport::PaneCatalog>,
        ChannelEntry,
    )> {
        let remotes = self.remotes.borrow();
        let catalog = remotes.selected()?;
        let row = catalog
            .chat
            .history
            .pages
            .iter()
            .flat_map(|page| page.rows.0.iter())
            .find(|row| row.id == post)?;
        row.attachments
            .iter()
            .any(|attachment| attachment.id == id && (!preview || attachment.previewable))
            .then_some(())?;
        Some((
            catalog.endpoint.clone(),
            catalog.panes.clone()?,
            catalog.chat.selected.clone()?,
        ))
    }

    fn attachment_name(&self, post: &str, id: &str) -> Option<String> {
        let remotes = self.remotes.borrow();
        let catalog = remotes.selected()?;
        let row = catalog
            .chat
            .history
            .pages
            .iter()
            .flat_map(|page| page.rows.0.iter())
            .find(|row| row.id == post)?;
        row.attachments
            .iter()
            .find(|attachment| attachment.id == id)
            .map(|attachment| attachment.name.as_str().to_owned())
    }

    fn save_attachment(self: &Rc<Self>, post: &str, id: &str) {
        let current = self.view.get_chat_preview();
        if current.saving && current.busy {
            return;
        }
        let Some((directory, observer)) = self
            .attachment_export
            .borrow()
            .as_ref()
            .map(|export| (export.directory.clone(), export.observer.clone()))
        else {
            self.set_post_status("Saving files is not available on this device.".into());
            return;
        };
        let Some((endpoint, panes, channel)) = self.attachment_target(post, id, false) else {
            return;
        };
        let Some(name) = self.attachment_name(post, id) else {
            return;
        };
        let pending = ChatPreview {
            post: post.into(),
            attachment: id.into(),
            busy: true,
            saving: true,
            ..Default::default()
        };
        self.retire_attachment_preview_pin();
        self.view.set_chat_preview(pending.clone());
        let transfer = NEXT_TRANSFER.fetch_add(1, Ordering::Relaxed);
        let export = ExportTransfer::start(transfer, &name, observer.clone());
        let progress_observer = observer;
        let attachment = AttachmentId(id.to_owned());
        let weak = Rc::downgrade(self);
        let started = self.runtime.borrow_mut().lookup_chat_attachment(
            move || async move {
                let file = tempfile::tempfile_in(directory)?;
                let attachment = download_attachment_with_progress(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    &channel,
                    attachment,
                    file,
                    Duration::from_secs(600),
                    MAX_ATTACHMENT_BYTES,
                    move |copied, total| {
                        progress_observer.progress(transfer, copied, total);
                    },
                )
                .await?;
                Ok(DownloadedExport {
                    attachment,
                    transfer: export,
                })
            },
            {
                let pending = pending.clone();
                move |result| {
                    if let Some(owner) = weak.upgrade() {
                        owner.complete_attachment_export(pending, result);
                    }
                }
            },
        );
        if let Err(error) = started {
            self.complete_attachment_export(pending, Err(error));
        }
    }

    fn complete_attachment_export(
        &self,
        mut pending: ChatPreview,
        result: anyhow::Result<DownloadedExport>,
    ) {
        if !self.attachment_is_current(&pending) {
            return;
        }
        let exported = result.and_then(|download| {
            let handler = self.attachment_export.borrow();
            let export = handler
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("File export unavailable"))?;
            let transfer = download.transfer.id();
            (export.publish)(transfer, &download.attachment)?;
            Ok(download.transfer)
        });
        match exported {
            Ok(transfer) => {
                transfer.hand_off();
                self.view.set_chat_preview(ChatPreview::default());
            }
            Err(error) => {
                pending.busy = false;
                pending.saving = false;
                pending.status = slint::format!("Could not save file: {error:#}");
                let post = pending.post.clone();
                let attachment = pending.attachment.clone();
                self.view.set_chat_preview(pending);
                self.view.invoke_reveal_chat_preview(post, attachment);
            }
        }
    }

    fn attachment_is_current(&self, pending: &ChatPreview) -> bool {
        let current = self.view.get_chat_preview();
        self.view.get_can_connect()
            && self.view.get_chat_live()
            && self.page.get() == Page::History
            && current.post == pending.post
            && current.attachment == pending.attachment
            && current.saving == pending.saving
    }

    fn reader_anchor(&self) -> Anchor {
        Anchor {
            y: self.view.get_chat_anchor(),
            follows: self.view.get_chat_following_latest(),
        }
    }

    pub(super) fn retain_reader(&self) {
        self.retain_chat_images();
        let anchor = self.reader_anchor();
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.retain_chat(anchor);
        }
    }

    pub(super) fn pause_reader_watch(&self) -> bool {
        self.clear_attachment_preview();
        self.view.set_chat_live(false);
        self.pause_chat_images();
        let mut borrowed = self.remotes.borrow_mut();
        let Some(catalog) = borrowed.selected_mut() else {
            return false;
        };
        let watch_active = catalog.chat.watch.active();
        let target_search = catalog.chat.target.is_some()
            && catalog.chat.selected.is_none()
            && catalog.chat.catalog_lookup.pending();
        if watch_active {
            catalog.chat.watch = WatchState::Stopped;
        }
        catalog.chat.cancel_pending_lookups();
        self.publish_watch_state(catalog);
        watch_active || target_search
    }

    pub(super) fn pause_channel_catalog(&self) {
        self.page.set(Page::History);
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.catalog_lookup =
                LookupState::Failed(CatalogLookup::Initial, "Channel lookup paused.".into());
            self.publish_chat_activity(&catalog.chat);
        }
    }

    fn retry_chat(self: &Rc<Self>) {
        let retry = self
            .remotes
            .borrow()
            .selected()
            .and_then(|catalog| catalog.chat.retry().map(|(retry, _)| retry));
        match retry {
            Some(Retry::Watch) => self.watch_history(),
            Some(Retry::Catalog(CatalogLookup::Target)) => self.resolve_target_channel(),
            Some(Retry::Catalog(lookup)) => self.load_channels(lookup),
            Some(Retry::History(bound)) => self.load_history(bound),
            None => (),
        }
    }

    pub(super) fn resume_reader(self: &Rc<Self>, resume: ResumeChat) {
        match resume {
            ResumeChat::Channels => self.load_channels(CatalogLookup::Initial),
            ResumeChat::Watch => {
                let state = self.remotes.borrow().selected().map(|catalog| {
                    (
                        catalog.chat.channels.is_some(),
                        catalog.chat.watch.active() || catalog.chat.selected.is_some(),
                        catalog.chat.target.is_some(),
                    )
                });
                match state {
                    Some((false, _, _)) => self.load_channels(CatalogLookup::Initial),
                    Some((true, true, _)) => self.watch_history(),
                    Some((true, false, true)) => self.resolve_target_channel(),
                    _ => (),
                }
            }
        }
        self.resume_chat_images();
    }

    fn set_chat_error(&self, message: slint::SharedString, can_retry: bool) {
        self.view.set_chat_error(message);
        self.view.set_chat_can_retry(can_retry);
    }

    pub(super) fn set_post_status(&self, status: slint::SharedString) {
        if !status.is_empty() && !self.view.get_chat_post_toast().is_empty() {
            self.view.set_chat_post_toast(Default::default());
        }
        self.view.set_chat_post_status(status);
    }

    fn show_post_toast(&self, text: slint::SharedString) {
        let serial = self.view.get_chat_post_toast_serial().wrapping_add(1);
        self.view.set_chat_post_toast(text);
        self.view.set_chat_post_toast_serial(serial);
    }

    pub(super) fn clear_reader(&self) {
        self.leave_reader();
        self.clear_reader_projection();
    }

    pub(super) fn leave_reader(&self) {
        self.clear_attachment_preview();
        self.reset_chat_viewer_props();
        self.cancel_post();
        self.cancel_attachment_work(true);
        self.resume_chat.set(None);
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat = Chat::default();
        }
        self.view.set_reading_chat(false);
    }

    pub(super) fn clear_reader_projection(&self) {
        self.view.set_chat_channels(Default::default());
        self.view.set_chat_channels_action_label("".into());
        self.view.set_chat_history(Default::default());
        self.view.set_chat_inserted(Default::default());
        self.view.set_chat_busy(false);
        self.view.set_chat_channels_busy(false);
        self.view.set_chat_history_busy(false);
        self.view.set_chat_history_failed(false);
        self.view.set_chat_live(false);
        self.view.set_chat_writable(false);
        self.view
            .invoke_restore_chat_draft(Default::default(), -1, -1);
        self.view.set_chat_post_status(Default::default());
        self.view.set_chat_post_toast(Default::default());
        self.view.set_chat_can_send(false);
        self.view.set_chat_can_attach(false);
        self.view.set_chat_draft_files(Default::default());
        self.view.set_chat_can_discard(false);
        self.view.set_chat_cached(false);
        self.set_chat_error("".into(), false);
        self.view.set_chat_channel_id("".into());
        self.view.set_chat_channel(-1);
        self.view.set_chat_target_post("".into());
        self.view.set_chat_session("".into());
        self.view.set_chat_workspace("".into());
        self.view.set_chat_older(false);
        self.view.set_chat_newer(false);
        self.reset_chat_viewer_props();
        self.clear_chat_image_projection();
    }

    fn open_workspace_chat(self: &Rc<Self>) {
        self.open_workspace_chat_target(None);
    }

    pub(super) fn open_workspace_chat_target(self: &Rc<Self>, target: Option<ChatTarget>) {
        let names = self.remotes.borrow().selected().and_then(|c| {
            let panes = c.panes.as_ref()?;
            let workspace = panes.workspaces.get(c.workspace?)?;
            Some((
                panes.session.name.as_str().into(),
                workspace.workspace_name.as_str().into(),
                workspace.workspace_id.clone(),
            ))
        });
        let Some((session, workspace, workspace_id)) = names else {
            return;
        };
        if target.is_some()
            && let Some(catalog) = self.remotes.borrow_mut().selected_mut()
            && catalog
                .retained_chat
                .as_ref()
                .is_some_and(|chat| chat.workspace() == workspace_id)
        {
            catalog.retained_chat = None;
        }
        self.clear_reader();
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.target = target;
        }
        self.view.set_chat_session(session);
        self.view.set_chat_workspace(workspace);
        let restored = self.remotes.borrow_mut().selected_mut().and_then(|c| {
            let retained = c.take_retained_chat(&workspace_id)?;
            let selected = retained.chat.selected.is_some();
            c.chat = retained.chat;
            Some((retained.anchor, selected))
        });
        if let Some((anchor, selected)) = restored {
            self.page.set(Page::History);
            self.view.set_reading_chat(true);
            if selected {
                self.show_channel(Some(anchor));
            } else {
                self.publish_channels();
                self.view.set_chat_cached(true);
                self.page.set(Page::LoadingChannels);
                self.load_channels(CatalogLookup::Initial);
            }
            return;
        }
        self.set_loading(Page::LoadingChannels, "Reading workspace channels…");
        self.view.set_reading_chat(true);
        self.load_channels(CatalogLookup::Initial);
    }

    fn load_channels(self: &Rc<Self>, lookup: CatalogLookup) {
        let initial = lookup == CatalogLookup::Initial;
        let selected = self.remotes.borrow().selected().and_then(|c| {
            if c.chat.catalog_lookup.pending() {
                return None;
            }
            let after = if initial {
                None
            } else {
                c.chat.channels.as_ref()?.current().next_after.clone()
            };
            Some((
                c.row.id.clone(),
                c.endpoint.clone(),
                c.panes.clone()?,
                c.workspace?,
                after,
            ))
        });
        let Some((host, endpoint, panes, workspace, after)) = selected else {
            return;
        };
        let first = after.is_none();
        if initial {
            self.page.set(Page::LoadingChannels);
        }
        self.begin_catalog_lookup();
        let weak = Rc::downgrade(self);
        let operation = move || async move {
            list_workspace_channels(
                &endpoint.config,
                &endpoint.pin,
                &endpoint.identity,
                &panes.session,
                &panes.workspaces[workspace].workspace_id,
                after,
                LOOKUP_DEADLINE,
            )
            .await
        };
        let completed = move |result| {
            if let Some(owner) = weak.upgrade()
                && owner.is_selected_remote(&host)
            {
                owner.complete_channels(result, first, lookup);
            }
        };
        let result = if initial {
            self.runtime.borrow_mut().lookup(operation, completed)
        } else {
            self.runtime
                .borrow_mut()
                .lookup_chat_catalog(operation, completed)
        };
        if let Err(error) = result {
            self.complete_channels(Err(error), first, lookup);
        }
    }

    fn complete_channels(
        self: &Rc<Self>,
        result: anyhow::Result<ChannelPage>,
        first: bool,
        lookup: CatalogLookup,
    ) {
        if !matches!(self.page.get(), Page::LoadingChannels | Page::History) {
            return;
        }
        self.page.set(Page::History);
        let initial = lookup == CatalogLookup::Initial;
        match result {
            Ok(page) => {
                let next = {
                    let mut borrowed = self.remotes.borrow_mut();
                    let Some(c) = borrowed.selected_mut() else {
                        return;
                    };
                    let next = c.chat.catalog_read(page, first, lookup);
                    self.publish_chat_activity(&c.chat);
                    next
                };
                if initial {
                    self.view.set_chat_cached(false);
                }
                self.publish_channels();
                match next {
                    CatalogNext::Open(id) => self.open_channel(id.as_ref()),
                    CatalogNext::FindTarget => self.resolve_target_channel(),
                    CatalogNext::Stay => (),
                }
            }
            Err(error) => {
                if !self.retire_changed_chat_authority(&error)
                    && let Some(catalog) = self.remotes.borrow_mut().selected_mut()
                {
                    catalog.chat.catalog_lookup =
                        LookupState::Failed(lookup, format!("Channels unavailable: {error:#}"));
                    self.publish_chat_activity(&catalog.chat);
                }
            }
        }
    }

    fn resolve_target_channel(self: &Rc<Self>) {
        let selected = self.remotes.borrow().selected().and_then(|catalog| {
            if catalog.chat.catalog_lookup.pending() {
                return None;
            }
            let target = catalog.chat.target.clone()?;
            Some((
                catalog.row.id.clone(),
                catalog.endpoint.clone(),
                catalog.panes.clone()?,
                catalog.workspace?,
                target,
                catalog.chat.channels.is_some(),
                catalog
                    .chat
                    .channels
                    .as_ref()
                    .and_then(|channels| channels.current().next_after.clone()),
            ))
        });
        let Some((host, endpoint, panes, workspace, target, has_catalog, after)) = selected else {
            return;
        };
        if !has_catalog {
            self.load_channels(CatalogLookup::Initial);
            return;
        }
        let Some(after) = after else {
            self.complete_target_channel(&target.channel_id, Ok(None));
            return;
        };
        let Some(workspace_id) = panes
            .workspaces
            .get(workspace)
            .map(|workspace| workspace.workspace_id.clone())
        else {
            return;
        };
        self.begin_catalog_lookup();
        let expected = target.channel_id.clone();
        let lookup_channel = bkpr_protocol::channels::ChannelId(expected.clone());
        let weak = Rc::downgrade(self);
        let completion = expected.clone();
        let result = self.runtime.borrow_mut().lookup_chat_catalog(
            move || async move {
                find_workspace_channel(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    &workspace_id,
                    &lookup_channel,
                    Some(after.clone()),
                    LOOKUP_DEADLINE,
                )
                .await
            },
            move |result| {
                if let Some(owner) = weak.upgrade()
                    && owner.is_selected_remote(&host)
                {
                    owner.complete_target_channel(&completion, result);
                }
            },
        );
        if let Err(error) = result {
            self.complete_target_channel(&expected, Err(error));
        }
    }

    fn complete_target_channel(
        self: &Rc<Self>,
        expected: &str,
        result: anyhow::Result<Option<ChannelEntry>>,
    ) {
        if result
            .as_ref()
            .is_err_and(|error| self.retire_changed_chat_authority(error))
        {
            return;
        }
        let mut borrowed = self.remotes.borrow_mut();
        let Some(c) = borrowed.selected_mut() else {
            return;
        };
        if c.chat
            .target
            .as_ref()
            .is_none_or(|target| target.channel_id != expected)
        {
            return;
        }
        match result {
            Ok(Some(channel)) => {
                if let Some(channels) = &mut c.chat.channels {
                    channels.insert(channel);
                    c.chat.catalog_lookup = LookupState::Idle;
                    self.publish_chat_activity(&c.chat);
                    drop(borrowed);
                    self.publish_channels();
                    self.open_channel(expected);
                } else {
                    c.chat.catalog_lookup = LookupState::Idle;
                    self.publish_chat_activity(&c.chat);
                    drop(borrowed);
                    self.load_channels(CatalogLookup::Initial);
                }
            }
            Ok(None) => {
                c.chat.target_channel_gone();
                self.publish_chat_activity(&c.chat);
            }
            Err(error) => {
                c.chat.catalog_lookup = LookupState::Failed(
                    CatalogLookup::Target,
                    format!("Channel lookup failed: {error:#}"),
                );
                self.publish_chat_activity(&c.chat);
            }
        }
    }

    fn publish_channels(&self) {
        let borrowed = self.remotes.borrow();
        let Some(chat) = borrowed.selected().map(|c| &c.chat) else {
            return;
        };
        let Some(channels) = chat.channels.as_ref() else {
            return;
        };
        let len = channels.choices().count();
        let selected = chat.selected.as_ref().and_then(|selected| {
            channels
                .choices()
                .position(|channel| channel.id == selected.id)
        });
        let model = self.view.get_chat_channels();
        if model.row_count() != len
            || model.iter().zip(channels.choices()).any(|(row, channel)| {
                row.id.as_str() != channel.id.as_ref()
                    || row.label.as_str() != channel.name.as_str()
            })
        {
            self.view.set_chat_channels(ModelRc::new(VecModel::from(
                channels
                    .choices()
                    .map(|channel| ChannelChoice {
                        id: channel.id.as_ref().into(),
                        label: channel.name.as_str().into(),
                    })
                    .collect::<Vec<_>>(),
            )));
        }
        self.view
            .set_chat_channel(selected.map_or(-1, |index| index as i32));
        self.view
            .set_chat_channels_action_label(channels.page_action().unwrap_or_default().into());
    }

    fn open_channel_user(self: &Rc<Self>, id: &str) {
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut()
            && catalog
                .chat
                .target
                .as_ref()
                .is_some_and(|target| target.channel_id != id)
        {
            catalog.chat.target = None;
            catalog.chat.catalog_lookup = LookupState::Idle;
        }
        self.open_channel(id);
    }

    fn open_channel(self: &Rc<Self>, id: &str) {
        let anchor = self.reader_anchor();
        let restored_anchor = {
            let mut borrowed = self.remotes.borrow_mut();
            let Some(catalog) = borrowed.selected_mut() else {
                return;
            };
            let Some(restored) = catalog.chat.open(id, anchor) else {
                return;
            };
            restored
        };
        self.view.set_chat_target_post("".into());
        self.runtime.borrow_mut().cancel_chat_lookups();
        self.cancel_attachment_work(true);
        self.clear_attachment_preview();
        self.reset_chat_viewer_props();
        self.clear_chat_images();
        self.show_channel(restored_anchor);
    }

    fn show_channel(self: &Rc<Self>, anchor: Option<Anchor>) {
        self.publish_chat_image_projection();
        self.view.set_chat_post_toast(Default::default());
        let channel_id = {
            let borrowed = self.remotes.borrow();
            let Some(catalog) = borrowed.selected() else {
                return;
            };
            let chat = &catalog.chat;
            let Some(channel) = &chat.selected else {
                return;
            };
            self.view.set_chat_channel_id(channel.id.as_ref().into());
            self.publish_history(&chat.history, false);
            self.publish_history_controls(&chat.history);
            self.restore_composer_text(catalog);
            channel.id.clone()
        };
        self.apply_composer_removals(channel_id.as_ref());
        if let Some(anchor) = anchor {
            self.view
                .invoke_restore_chat_anchor(anchor.y, anchor.follows);
        }
        self.publish_channels();
        self.watch_history();
    }

    fn watch_history(self: &Rc<Self>) {
        let selected = self.remotes.borrow().selected().and_then(|c| {
            Some((
                c.row.id.clone(),
                c.endpoint.clone(),
                c.panes.clone()?,
                c.chat.selected.clone()?,
            ))
        });
        let Some((host, endpoint, panes, channel)) = selected else {
            return;
        };
        let expected = channel.id.clone();
        let finished = expected.clone();
        let completion_host = host.clone();
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.watch = WatchState::Opening;
            self.publish_watch_state(catalog);
        }
        let weak = Rc::downgrade(self);
        let completion_owner = weak.clone();
        let started = self.runtime.borrow_mut().watch_chat(
            move |stop, updates| async move {
                watch_channel(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    &channel,
                    stop,
                    updates,
                )
                .await
            },
            move |update| {
                if let Some(owner) = weak.upgrade()
                    && owner.is_selected_remote(&host)
                    && owner.is_channel(expected.as_ref())
                {
                    owner.apply_channel_update(update);
                }
            },
            move |result| {
                if let Some(owner) = completion_owner.upgrade()
                    && owner.is_selected_remote(&completion_host)
                {
                    owner.complete_channel_watch(&finished, result);
                }
            },
        );
        if let Err(error) = started {
            self.watch_failed(error);
        }
    }

    pub(super) fn is_channel(&self, id: &str) -> bool {
        self.view.get_can_connect() && self.is_presented_channel(id)
    }

    fn is_presented_channel(&self, id: &str) -> bool {
        self.page.get() == Page::History && self.view.get_chat_channel_id().as_str() == id
    }

    fn complete_channel_watch(self: &Rc<Self>, id: &ChannelId, result: anyhow::Result<()>) {
        let Err(error) = result else { return };
        if self.page.get() != Page::History || !self.view.get_can_connect() {
            return;
        }
        // The generation-owned task drains Closed before delivering its result.
        let same_channel = self.view.get_chat_channel_id().as_str() == id.as_ref()
            || self.remotes.borrow().selected().is_some_and(
                |catalog| matches!(&catalog.chat.watch, WatchState::Closed(closed) if closed == id),
            );
        if same_channel {
            self.watch_failed(error);
        }
    }

    fn watch_failed(self: &Rc<Self>, error: anyhow::Error) {
        if !self.retire_changed_chat_authority(&error)
            && let Some(catalog) = self.remotes.borrow_mut().selected_mut()
            && catalog.chat.watch.active()
        {
            catalog.chat.watch = WatchState::Failed(format!("Live updates stopped: {error:#}"));
            self.publish_watch_state(catalog);
        }
    }

    fn begin_catalog_lookup(&self) {
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.catalog_lookup = LookupState::Pending;
            self.publish_chat_activity(&catalog.chat);
        }
    }

    fn begin_history_lookup(&self) {
        if let Some(catalog) = self.remotes.borrow_mut().selected_mut() {
            catalog.chat.history_lookup = LookupState::Pending;
            self.publish_chat_activity(&catalog.chat);
        }
    }

    fn retire_changed_chat_authority(self: &Rc<Self>, error: &anyhow::Error) -> bool {
        if !error.is::<bkpr_foreground_transport::AuthorityChanged>() {
            return false;
        }
        self.selected_authority_failed(
            slint::format!("Connection authority changed: {error:#}"),
            "",
        );
        true
    }

    fn publish_chat_activity(&self, chat: &Chat) {
        let history_busy = chat.history_busy();
        let channels_busy = chat.catalog_lookup.pending();
        self.view.set_chat_busy(history_busy || channels_busy);
        self.view.set_chat_history_busy(history_busy);
        self.view.set_chat_channels_busy(channels_busy);
        self.view
            .set_chat_history_failed(matches!(chat.history_lookup, LookupState::Failed(..)));
        let (error, retry) = chat.failure().unwrap_or_default();
        self.set_chat_error(error.into(), retry);
    }

    fn publish_watch_state(&self, catalog: &Catalog) {
        let live = matches!(catalog.chat.watch, WatchState::Current);
        self.view.set_chat_live(live);
        self.view
            .set_chat_cached(!live && catalog.chat.history.loaded);
        self.publish_chat_activity(&catalog.chat);
        self.publish_composer(catalog);
    }

    fn apply_channel_update(self: &Rc<Self>, update: ChannelUpdate) {
        let mut borrowed = self.remotes.borrow_mut();
        let Some(catalog) = borrowed.selected_mut() else {
            return;
        };
        let chat = &mut catalog.chat;
        let (page, snapshot) = match update {
            ChannelUpdate::Snapshot(page) => (page, true),
            ChannelUpdate::Appended(page) => (page, false),
            ChannelUpdate::Retrying => {
                if matches!(chat.watch, WatchState::Current) {
                    chat.watch = WatchState::Recovering;
                    self.publish_watch_state(catalog);
                }
                return;
            }
            ChannelUpdate::Current => {
                chat.watch = WatchState::Current;
                self.publish_watch_state(catalog);
                return;
            }
            ChannelUpdate::Closed => {
                let Some(closed) = chat.close() else {
                    return;
                };
                self.clear_attachment_preview();
                if let Some(panes) = catalog.panes.as_deref()
                    && catalog.composer.close(&panes.session, &closed)
                {
                    self.runtime.borrow_mut().cancel_chat_post();
                }
                self.runtime.borrow_mut().cancel_chat_history();
                self.publish_history(&chat.history, false);
                self.publish_history_controls(&chat.history);
                self.restore_composer_text(catalog);
                self.publish_watch_state(catalog);
                drop(borrowed);
                self.reset_chat_viewer_props();
                self.clear_chat_images();
                self.cancel_attachment_work(true);
                self.view.set_chat_post_toast(Default::default());
                self.view.set_chat_channel_id("".into());
                self.view.set_chat_target_post("".into());
                self.publish_channels();
                return;
            }
        };
        let change = chat.live_page(page, snapshot, self.view.get_chat_following_latest());
        let history = &chat.history;
        match change {
            LiveChange::None => (),
            LiveChange::Page => {
                let model = self.view.get_chat_history();
                model
                    .insert_row(model.row_count(), history.pages.back().unwrap().rows.page())
                    .expect("chat history model supports appending");
            }
            LiveChange::Replace => self.publish_history(history, false),
        }
        let rebuilt = change == LiveChange::Replace;
        self.publish_history_controls(history);
        let present = rebuilt.then(|| present_posts(history));
        if snapshot && !matches!(chat.watch, WatchState::Current) {
            self.view.set_chat_cached(history.loaded);
        }
        if chat.clear_obsolete_history_failure() {
            self.publish_chat_activity(chat);
        }
        drop(borrowed);
        if let Some(present) = present {
            self.reconcile_chat_images(&present);
            self.rebuild_chat_image_projection();
        } else {
            self.publish_chat_image_visit();
        }
        self.advance_message_target();
    }

    fn advance_message_target(self: &Rc<Self>) {
        let step = {
            let mut borrowed = self.remotes.borrow_mut();
            let Some(catalog) = borrowed.selected_mut() else {
                return;
            };
            let step = catalog.chat.advance_target(Rows::contains);
            if matches!(step, TargetStep::Found(_) | TargetStep::Gone) {
                self.publish_chat_activity(&catalog.chat);
            }
            step
        };
        match step {
            TargetStep::Found(target) => self.view.set_chat_target_post(target.message_id.into()),
            TargetStep::Read(bound) => self.load_history(bound),
            TargetStep::Wait | TargetStep::Gone => (),
        }
    }

    fn publish_history_controls(&self, history: &History) {
        self.view.set_chat_older(history.older.is_some());
        self.view.set_chat_newer(history.newer);
    }

    fn load_history(self: &Rc<Self>, bound: HistoryBound) {
        let selected = self.remotes.borrow().selected().and_then(|c| {
            if !c.chat.may_read(bound) {
                return None;
            }
            Some((
                c.row.id.clone(),
                c.endpoint.clone(),
                c.panes.clone()?,
                c.chat.selected.clone()?,
                c.chat.history.last(),
            ))
        });
        let Some((host, endpoint, panes, channel, requested_tail)) = selected else {
            return;
        };
        let expected = channel.id.clone();
        self.begin_history_lookup();
        let weak = Rc::downgrade(self);
        let result = self.runtime.borrow_mut().lookup_chat_history(
            move || async move {
                read_channel_history(
                    &endpoint.config,
                    &endpoint.pin,
                    &endpoint.identity,
                    &panes.session,
                    &channel,
                    bound,
                    LOOKUP_DEADLINE,
                )
                .await
            },
            move |result| {
                let Some(owner) = weak.upgrade() else { return };
                if !owner.is_selected_remote(&host) || !owner.is_channel(expected.as_ref()) {
                    return;
                }
                owner.complete_history(result, bound, requested_tail);
            },
        );
        if let Err(error) = result {
            self.complete_history(Err(error), bound, requested_tail);
        }
    }

    fn complete_history(
        self: &Rc<Self>,
        result: anyhow::Result<HistoryPage>,
        bound: HistoryBound,
        requested_tail: u64,
    ) {
        if result
            .as_ref()
            .is_err_and(|error| self.retire_changed_chat_authority(error))
        {
            return;
        }
        let mut borrowed = self.remotes.borrow_mut();
        let Some(chat) = borrowed.selected_mut().map(|c| &mut c.chat) else {
            return;
        };
        let read = result.is_ok();
        let changed = chat.history_read(
            result.map_err(|error| format!("{error:#}")),
            bound,
            requested_tail,
        );
        let present = changed.map(|inserted| {
            self.publish_history(&chat.history, inserted);
            present_posts(&chat.history)
        });
        if read {
            self.publish_history_controls(&chat.history);
        }
        self.publish_chat_activity(chat);
        drop(borrowed);
        if let Some(present) = present {
            self.reconcile_chat_images(&present);
            self.rebuild_chat_image_projection();
        }
        self.advance_message_target();
    }

    fn publish_history(&self, history: &History, inserted: bool) {
        self.view.set_chat_inserted(if inserted {
            history.pages[0].rows.page().rows
        } else {
            Default::default()
        });
        self.view.set_chat_history(ModelRc::new(VecModel::from(
            history
                .pages
                .iter()
                .skip(usize::from(inserted))
                .map(|page| page.rows.page())
                .collect::<Vec<_>>(),
        )));
        self.view
            .set_chat_history_revision(self.view.get_chat_history_revision().wrapping_add(1));
    }
}

fn present_posts(history: &History) -> HashSet<String> {
    posts(history)
        .map(|row| row.id.as_str().to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_mobile_core::chat_reader::Channels;
    use std::collections::VecDeque;

    fn messages(sequences: std::ops::RangeInclusive<u64>) -> Vec<MessageEntry> {
        sequences
            .map(|sequence| MessageEntry {
                author: "Agent".into(),
                text: sequence.to_string(),
                sequence,
                presentation: Default::default(),
                attachments: Vec::new(),
                attachment_spans: Vec::new(),
            })
            .collect()
    }

    fn identified_history_page(
        sequences: std::ops::RangeInclusive<u64>,
        next_before: Option<u64>,
    ) -> HistoryPage {
        let mut page = history_page(sequences.clone(), next_before);
        for (offset, message) in sequences.enumerate() {
            let sequence = message;
            let entry = &mut page.messages[offset];
            entry.presentation.id = Some(bkpr_protocol::channels::MessageId(format!(
                "message-{sequence}"
            )));
        }
        page
    }

    fn body(row: ChatRow) -> slint::StyledText {
        row.body.row_data(0).expect("one fixture paragraph").text
    }

    fn expected(text: impl IntoIterator<Item = &'static str>) -> Vec<slint::StyledText> {
        text.into_iter()
            .map(|line| slint::StyledText::from_markdown(line).unwrap())
            .collect()
    }

    fn bodies(history: &History) -> Vec<slint::StyledText> {
        posts(history).map(body).collect()
    }

    fn selected_chat() -> (Rc<PaneBrowser>, slint::SharedString) {
        let owner = crate::browser::reconnect::tests::browser();
        let (host, _, _) = crate::browser::reconnect::tests::workspace_visit(&owner);
        owner.publish_remotes();
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::History);
        owner.view.set_chat_channel_id("desk".into());
        let channel = ChannelEntry {
            workspace_id: "workspace".into(),
            id: bkpr_protocol::channels::ChannelId("desk".into()),
            name: "#desk".into(),
            direct: false,
            can_post: true,
        };
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().expect("selected visit");
            catalog.chat.channels = Some(Channels {
                first: ChannelPage {
                    channels: vec![channel.clone()],
                    next_after: Some(channel.id.clone()),
                },
                page: None,
                recent: VecDeque::new(),
            });
            catalog.chat.selected = Some(channel);
            catalog.chat.watch = WatchState::Opening;
            owner.publish_watch_state(catalog);
        }
        owner.publish_channels();
        (owner, host)
    }

    #[test]
    fn paused_chat_keeps_the_native_draft_commit_but_cannot_submit_it() {
        let (owner, _) = selected_chat();
        owner.view.set_chat_live(true);
        owner.view.set_can_connect(false);
        let committed =
            owner
                .view
                .invoke_edit_chat_draft("desk".into(), "新 candidate".into(), 0, 0, 13, 13);
        assert!(committed.accepted);
        assert_eq!(committed.text, "新 candidate");
        assert!(
            !owner
                .view
                .invoke_edit_chat_draft("team".into(), "late".into(), 0, 0, 4, 4)
                .accepted
        );

        owner.view.invoke_submit_chat_post("desk".into());
        let retained =
            owner
                .view
                .invoke_edit_chat_draft("desk".into(), "new text".into(), 13, 13, 8, 8);
        assert_eq!(retained.text, "new text");
        assert!(retained.accepted);
    }

    fn history_page(
        sequences: std::ops::RangeInclusive<u64>,
        next_before: Option<u64>,
    ) -> HistoryPage {
        let sequence = *sequences.end();
        HistoryPage {
            messages: messages(sequences),
            next_before,
            next_after: None,
            cursor: bkpr_protocol::channels::ChannelCursor {
                channel_id: bkpr_protocol::channels::ChannelId("desk".into()),
                sequence,
            },
        }
    }

    #[test]
    fn refused_watch_keeps_the_transcript_cached_and_retries_the_same_channel() {
        let (owner, host) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        let revision = owner.view.get_chat_history_revision();
        assert!(owner.view.get_chat_busy());
        assert!(owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_live());
        assert!(!owner.view.get_chat_can_send());

        owner.apply_channel_update(ChannelUpdate::Current);
        assert!(owner.view.get_chat_live());
        assert!(!owner.view.get_chat_cached());

        owner.watch_failed(anyhow::anyhow!(
            "native request failed: \"channel store busy\""
        ));

        assert!(!owner.view.get_chat_busy());
        assert!(owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_live());
        assert!(!owner.view.get_chat_can_send());
        assert_eq!(owner.view.get_chat_history_revision(), revision);
        assert!(owner.view.get_chat_can_retry());
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "desk");
        assert!(
            owner
                .view
                .get_chat_error()
                .as_str()
                .contains("channel store busy")
        );
        assert_eq!(owner.view.get_connected_hosts().row_count(), 1);
        let remotes = owner.remotes.borrow();
        let catalog = remotes.get(host.as_str()).expect("remote retained");
        assert_eq!(bodies(&catalog.chat.history), expected(["1", "2", "3"]));
    }

    #[test]
    fn focus_resumes_the_watch_after_channel_pagination_failed() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.complete_channels(
            Err(anyhow::anyhow!("catalog unavailable")),
            false,
            CatalogLookup::Page,
        );
        assert!(owner.view.get_chat_can_retry());

        // The headless fixture refuses SSH job scheduling. The resulting notice
        // distinguishes which operation was attempted without reaching a server.
        owner.view.invoke_retry_chat();
        let retry = owner.view.get_chat_error();
        assert!(retry.as_str().starts_with("Channels unavailable:"));
        assert!(!retry.as_str().contains("catalog unavailable"));

        owner.pause_focus();
        assert!(owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_can_send());
        owner.resume_focus();
        assert!(
            owner
                .view
                .get_chat_error()
                .as_str()
                .starts_with("Live updates stopped:")
        );
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "desk");
        assert!(owner.view.get_chat_cached());
        let remotes = owner.remotes.borrow();
        let chat = &remotes.selected().unwrap().chat;
        assert!(matches!(
            chat.catalog_lookup,
            LookupState::Failed(CatalogLookup::Page, _)
        ));
        assert_eq!(bodies(&chat.history), expected(["1", "2", "3"]));
    }

    #[test]
    fn following_history_replaces_a_gap_while_more_channels_is_pending() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.view.invoke_restore_chat_anchor(0.0, true);
        owner.begin_catalog_lookup();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(10..=12, Some(10))));
        owner.apply_channel_update(ChannelUpdate::Current);

        assert!(!owner.view.get_chat_newer());
        assert_eq!(
            bodies(&owner.remotes.borrow().selected().unwrap().chat.history),
            expected(["10", "11", "12"])
        );
        // Catalog work still owns its pending receipt, but the transcript can page.
        owner.view.invoke_read_page(-1);
        let error = owner.view.get_chat_error();
        assert!(error.as_str().starts_with("History unavailable:"));
        assert!(owner.view.get_chat_channels_busy());
    }

    #[test]
    fn jump_to_latest_retry_disappears_when_live_history_catches_up() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.apply_channel_update(ChannelUpdate::Appended(history_page(5..=5, None)));
        assert!(owner.view.get_chat_newer());
        owner.begin_history_lookup();
        owner.complete_history(
            Err(anyhow::anyhow!("latest page refused")),
            HistoryBound::Latest,
            3,
        );
        assert!(owner.view.get_chat_can_retry());

        owner.apply_channel_update(ChannelUpdate::Appended(history_page(4..=5, None)));
        assert!(!owner.view.get_chat_newer());
        assert!(!owner.view.get_chat_can_retry());
        assert!(owner.view.get_chat_error().is_empty());
        assert_eq!(
            bodies(&owner.remotes.borrow().selected().unwrap().chat.history),
            expected(["1", "2", "3", "4", "5"])
        );
    }

    #[test]
    fn replacing_an_older_bound_keeps_the_independent_catalog_error() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(3..=4, Some(3))));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.view.invoke_restore_chat_anchor(0.0, true);
        owner.complete_channels(
            Err(anyhow::anyhow!("catalog refused")),
            false,
            CatalogLookup::Page,
        );
        let catalog_error = owner.view.get_chat_error();
        owner.begin_history_lookup();
        owner.complete_history(
            Err(anyhow::anyhow!("older page refused")),
            HistoryBound::Before(3),
            4,
        );
        let error = owner.view.get_chat_error();
        assert!(error.as_str().contains("older page refused"));

        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(10..=11, Some(10))));
        assert!(owner.view.get_chat_older());
        assert!(owner.view.get_chat_can_retry());
        assert_eq!(owner.view.get_chat_error(), catalog_error);

        owner.view.invoke_read_page(-1);
        let error = owner.view.get_chat_error();
        assert!(error.as_str().starts_with("History unavailable:"));
        assert!(!error.as_str().contains("older page refused"));
    }

    #[test]
    fn more_channels_failure_after_close_retries_the_catalog() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.show_post_toast("Message sent".into());
        owner.begin_catalog_lookup();
        owner.apply_channel_update(ChannelUpdate::Closed);
        assert!(owner.view.get_chat_post_toast().is_empty());
        assert!(owner.view.get_chat_channels_busy());
        assert!(!owner.view.get_chat_can_retry());
        assert_eq!(
            owner.view.get_chat_error().as_str(),
            "Channel is no longer available."
        );

        owner.complete_channels(
            Err(anyhow::anyhow!("catalog refused")),
            false,
            CatalogLookup::Page,
        );
        assert!(owner.view.get_chat_can_retry());
        let error = owner.view.get_chat_error();
        assert!(error.as_str().contains("catalog refused"));
        owner.view.invoke_retry_chat();
        let retry = owner.view.get_chat_error();
        assert!(retry.as_str().starts_with("Channels unavailable:"));
        assert!(!retry.as_str().contains("catalog refused"));
        assert!(owner.view.get_chat_channel_id().is_empty());
        assert_eq!(owner.view.get_chat_channels().row_count(), 0);
    }

    #[test]
    fn paging_after_close_cannot_restore_the_closed_channel() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        let mut page = owner
            .remotes
            .borrow()
            .selected()
            .unwrap()
            .chat
            .channels
            .as_ref()
            .unwrap()
            .first
            .clone();
        page.channels.push(ChannelEntry {
            id: ChannelId("other".into()),
            name: "#other".into(),
            ..page.channels[0].clone()
        });
        owner.begin_catalog_lookup();
        owner.apply_channel_update(ChannelUpdate::Closed);
        owner.complete_channels(Ok(page), true, CatalogLookup::Page);
        let choices = owner.view.get_chat_channels();
        assert_eq!(choices.row_count(), 1);
        assert_eq!(choices.row_data(0).unwrap().id.as_str(), "other");
    }

    #[test]
    fn closed_watch_preserves_typed_authority_loss_for_its_own_channel() {
        let (owner, host) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.apply_channel_update(ChannelUpdate::Closed);

        let desk = ChannelId("desk".into());
        owner.complete_channel_watch(&desk, Err(anyhow::anyhow!("end of stream")));
        let other = ChannelId("other".into());
        let lost = || bkpr_foreground_transport::AuthorityChanged("session changed").into();
        owner.complete_channel_watch(&other, Err(lost()));
        assert!(owner.remotes.borrow().get(host.as_str()).is_some());
        assert!(!owner.view.get_chat_can_retry());

        owner.complete_channel_watch(&desk, Err(lost()));
        assert!(owner.remotes.borrow().get(host.as_str()).is_none());
    }

    #[test]
    fn history_retry_keeps_its_direction_while_the_watch_recovers() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(3..=4, Some(3))));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.begin_history_lookup();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        owner.complete_history(
            Err(anyhow::anyhow!("older page refused")),
            HistoryBound::Before(3),
            4,
        );

        owner.view.invoke_retry_chat();
        let retry = owner.view.get_chat_error();
        assert!(retry.as_str().starts_with("History unavailable:"));
        assert!(!retry.as_str().contains("older page refused"));
        assert!(owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_can_send());

        owner.apply_channel_update(ChannelUpdate::Current);
        assert!(owner.view.get_chat_live());
        assert!(owner.view.get_chat_can_retry());
        assert_eq!(owner.view.get_chat_error(), retry);
    }

    fn lookup_and_recovery(current_first: bool) {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(3..=4, Some(3))));
        owner.apply_channel_update(ChannelUpdate::Current);
        let draft = "unsent draft";
        let caret = draft.len() as i32;
        owner
            .view
            .invoke_edit_chat_draft("desk".into(), draft.into(), 0, 0, caret, caret);
        assert!(owner.view.get_chat_can_send());

        owner.begin_history_lookup();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        owner.apply_channel_update(ChannelUpdate::Appended(history_page(5..=5, None)));
        assert!(owner.view.get_chat_busy());
        assert!(owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_live());
        assert!(!owner.view.get_chat_can_send());

        let finish_lookup = || {
            owner.complete_history(Ok(history_page(1..=2, None)), HistoryBound::Before(3), 4);
        };
        if current_first {
            owner.apply_channel_update(ChannelUpdate::Appended(history_page(6..=6, None)));
            assert!(!owner.view.get_chat_can_send());
            owner.apply_channel_update(ChannelUpdate::Current);
            assert!(owner.view.get_chat_live());
            assert!(owner.view.get_chat_busy());
            finish_lookup();
        } else {
            finish_lookup();
            assert!(!owner.view.get_chat_busy());
            assert!(owner.view.get_chat_cached());
            owner.apply_channel_update(ChannelUpdate::Appended(history_page(6..=6, None)));
            assert!(!owner.view.get_chat_can_send());
            owner.apply_channel_update(ChannelUpdate::Current);
        }

        assert!(!owner.view.get_chat_busy());
        assert!(!owner.view.get_chat_cached());
        assert!(owner.view.get_chat_can_send());
        let remotes = owner.remotes.borrow();
        assert_eq!(
            bodies(&remotes.selected().unwrap().chat.history),
            expected(["1", "2", "3", "4", "5", "6"])
        );
    }

    #[test]
    fn watch_becoming_current_does_not_finish_a_pending_lookup() {
        lookup_and_recovery(true);
    }

    #[test]
    fn lookup_completion_does_not_make_a_recovering_watch_current() {
        lookup_and_recovery(false);
    }

    #[test]
    fn channel_closure_clears_the_selected_history_and_pending_lookup() {
        let (owner, _) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.begin_history_lookup();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        assert_eq!(owner.view.get_chat_channels().row_count(), 1);
        owner.apply_channel_update(ChannelUpdate::Closed);

        assert!(!owner.view.get_chat_busy());
        assert!(!owner.view.get_chat_live());
        assert!(!owner.view.get_chat_cached());
        assert!(!owner.view.get_chat_can_retry());
        assert!(!owner.view.get_chat_can_send());
        assert!(owner.view.get_chat_channel_id().is_empty());
        assert_eq!(owner.view.get_chat_history().row_count(), 0);
        assert_eq!(owner.view.get_chat_channels().row_count(), 0);
        assert_eq!(owner.view.get_connected_hosts().row_count(), 1);
    }

    #[test]
    fn watch_authority_failure_retires_the_visit_during_recovery() {
        let (owner, host) = selected_chat();
        owner.apply_channel_update(ChannelUpdate::Snapshot(history_page(1..=3, None)));
        owner.apply_channel_update(ChannelUpdate::Current);
        owner.begin_history_lookup();
        owner.apply_channel_update(ChannelUpdate::Retrying);
        owner.watch_failed(bkpr_foreground_transport::AuthorityChanged("session changed").into());

        assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
        assert_eq!(owner.view.get_chat_history().row_count(), 0);
        assert!(!owner.view.get_chat_busy());
        assert!(!owner.view.get_chat_can_send());
        assert!(owner.remotes.borrow().get(host.as_str()).is_none());
    }

    #[test]
    fn quick_access_stays_put_until_an_overflow_channel_is_opened() {
        let entry = |name: &str| ChannelEntry {
            workspace_id: "workspace".into(),
            id: bkpr_protocol::channels::ChannelId(name.into()),
            name: name.into(),
            direct: false,
            can_post: true,
        };
        let mut channels = Channels {
            first: ChannelPage {
                channels: ["desk", "team", "coordinator", "extra", "another"]
                    .map(entry)
                    .into(),
                next_after: None,
            },
            page: None,
            recent: VecDeque::new(),
        };
        let names = |channels: &Channels| {
            channels
                .choices()
                .map(|channel| channel.name.clone())
                .collect::<Vec<_>>()
        };

        for name in ["desk", "team", "coordinator", "desk"] {
            channels.visit(entry(name));
            assert_eq!(
                names(&channels),
                ["desk", "team", "coordinator", "extra", "another"]
            );
        }

        channels.page = Some(ChannelPage {
            channels: vec![entry("later")],
            next_after: None,
        });
        assert_eq!(names(&channels), ["desk", "team", "coordinator", "later"]);
        channels.page = None;

        channels.visit(entry("extra"));
        assert_eq!(
            names(&channels),
            ["extra", "desk", "team", "coordinator", "another"]
        );
        for name in ["team", "desk", "extra"] {
            channels.visit(entry(name));
            assert_eq!(
                names(&channels),
                ["extra", "desk", "team", "coordinator", "another"]
            );
        }

        channels.visit(entry("coordinator"));
        assert_eq!(
            names(&channels),
            ["coordinator", "extra", "desk", "team", "another"]
        );
    }

    #[test]
    fn file_export_failure_surfaces_inline_status_without_retiring_chat() {
        let (owner, _) = selected_chat();
        owner.view.set_chat_live(true);
        let pending = ChatPreview {
            post: "export-post".into(),
            attachment: "report".into(),
            busy: true,
            saving: true,
            ..Default::default()
        };
        owner.view.set_chat_preview(pending.clone());
        owner.complete_attachment_export(pending, Err(anyhow::anyhow!("disk full")));
        let failed = owner.view.get_chat_preview();
        assert_eq!(failed.status.as_str(), "Could not save file: disk full");
        assert!(!failed.busy && !failed.saving);
        assert_eq!(failed.post.as_str(), "export-post");
        assert_eq!(failed.attachment.as_str(), "report");
        assert!(owner.view.get_chat_live());
    }

    #[test]
    fn file_caption_reports_an_unavailable_export_without_retiring_chat() {
        use bkpr_foreground_transport::{ChannelAttachmentSpan, MessageAttachment};
        use bkpr_protocol::channels::MessageId;

        let (owner, _) = selected_chat();
        let id = AttachmentId("report".into());
        let mut post = messages(1..=1).pop().unwrap();
        post.text = "[File 1]".into();
        post.presentation.id = Some(MessageId("export-post".into()));
        post.attachments.push(MessageAttachment {
            id: id.clone(),
            name: "report.txt".into(),
            description: None,
            mime_type: "text/plain".into(),
            byte_len: 4,
            previewable: false,
        });
        post.attachment_spans.push(ChannelAttachmentSpan {
            start: 0,
            end: 8,
            attachment_id: id,
        });
        {
            let mut remotes = owner.remotes.borrow_mut();
            remotes
                .selected_mut()
                .unwrap()
                .chat
                .history
                .latest(vec![post], None);
        }
        owner.view.set_chat_live(true);
        owner.view.invoke_preview_attachment(
            "desk".into(),
            "export-post".into(),
            ":styled:bkpr-inline:export-post:0".into(),
        );
        assert_eq!(
            owner.view.get_chat_post_status().as_str(),
            "Saving files is not available on this device."
        );
        assert!(owner.view.get_chat_live());
    }

    #[test]
    fn external_links_validate_and_open_only_from_the_presented_channel() {
        let (owner, _) = selected_chat();
        let opened = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let capture = opened.clone();
        owner.configure_external_links(move |url| {
            capture.borrow_mut().push(url.to_owned());
            Ok(())
        });
        owner.view.invoke_open_link(
            "desk".into(),
            "https://example.test/checks/303?view=1".into(),
        );
        assert_eq!(
            opened.borrow().as_slice(),
            ["https://example.test/checks/303?view=1"]
        );
        owner
            .view
            .invoke_open_link("team".into(), "https://example.test/other".into());
        for target in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "content://com.example/file",
            "mailto:someone@example.test",
            "bkpr-inline:export-post:0",
            "https://example.test/a\nb",
            "https:///missing-host",
        ] {
            owner.view.invoke_open_link("desk".into(), target.into());
        }
        assert_eq!(
            opened.borrow().as_slice(),
            ["https://example.test/checks/303?view=1"]
        );
        owner.view.set_backend_prompt_open(true);
        owner
            .view
            .invoke_open_link("desk".into(), "https://example.test/prompt".into());
        assert_eq!(
            opened.borrow().as_slice(),
            ["https://example.test/checks/303?view=1"]
        );
    }

    #[test]
    fn applied_chat_target_keeps_message_identity_after_channel_selection() {
        let mut chat = Chat::default();
        let target = ChatTarget {
            channel_id: "channel".into(),
            message_id: "message".into(),
            sequence: 3,
        };
        chat.target = Some(target.clone());
        chat.selected = Some(ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("channel".into()),
            name: "#desk".into(),
            direct: false,
            can_post: true,
        });
        chat.apply_target();
        assert!(chat.target.is_none());
        assert_eq!(chat.message_target.as_ref(), Some(&target));
    }

    #[test]
    fn notification_target_selects_its_channel() {
        let owner = super::super::reconnect::tests::browser();
        let (_host, _endpoint, _panes) = super::super::reconnect::tests::workspace_visit(&owner);
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::LoadingChannels);
        let other = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("other".into()),
            name: "#other".into(),
            direct: false,
            can_post: true,
        };
        let target = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("target".into()),
            name: "#zebra".into(),
            direct: false,
            can_post: true,
        };
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
        }
        owner.complete_channels(
            Ok(ChannelPage {
                channels: vec![other.clone(), target],
                next_after: None,
            }),
            true,
            CatalogLookup::Initial,
        );
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "target");
        {
            let remotes = owner.remotes.borrow();
            let chat = &remotes.selected().unwrap().chat;
            assert!(chat.target.as_ref().is_none());
            assert_eq!(
                chat.message_target
                    .as_ref()
                    .map(|target| target.message_id.as_str()),
                Some("message")
            );
        }
        owner.suspend();
    }

    #[test]
    fn notification_message_target_reveals_present_and_reports_missing_messages() {
        let (owner, _host) = selected_chat();
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.message_target = Some(ChatTarget {
                channel_id: "desk".into(),
                message_id: "message-2".into(),
                sequence: 2,
            });
        }
        owner.apply_channel_update(ChannelUpdate::Snapshot(identified_history_page(
            1..=3,
            None,
        )));
        assert_eq!(owner.view.get_chat_target_post().as_str(), "message-2");
        {
            let remotes = owner.remotes.borrow();
            assert!(
                remotes
                    .selected()
                    .unwrap()
                    .chat
                    .message_target
                    .as_ref()
                    .is_none()
            );
        }

        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.message_target = Some(ChatTarget {
                channel_id: "desk".into(),
                message_id: "message-missing".into(),
                sequence: 2,
            });
        }
        owner.apply_channel_update(ChannelUpdate::Snapshot(identified_history_page(
            1..=3,
            None,
        )));
        owner.apply_channel_update(ChannelUpdate::Current);
        assert!(
            owner
                .view
                .get_chat_error()
                .as_str()
                .contains("no longer available")
        );
        assert!(!owner.view.get_chat_can_retry());
        {
            let remotes = owner.remotes.borrow();
            assert!(
                remotes
                    .selected()
                    .unwrap()
                    .chat
                    .message_target
                    .as_ref()
                    .is_none()
            );
        }
        owner.suspend();
    }

    #[test]
    fn notification_message_target_jumps_directly_to_the_anchored_history_window() {
        let (owner, _host) = selected_chat();
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.message_target = Some(ChatTarget {
                channel_id: "desk".into(),
                message_id: "message-2".into(),
                sequence: 2,
            });
        }
        owner.apply_channel_update(ChannelUpdate::Snapshot(identified_history_page(
            5..=6,
            Some(5),
        )));
        // The headless fixture cannot schedule the anchored read; its refused
        // completion must be the exact After(target - 1) lookup, not a walk
        // through every older page.
        {
            let remotes = owner.remotes.borrow();
            let chat = &remotes.selected().unwrap().chat;
            assert!(matches!(
                chat.history_lookup,
                LookupState::Failed(HistoryBound::After(1), _)
            ));
        }
        let page = identified_history_page(2..=4, Some(2));
        owner.complete_history(Ok(page), HistoryBound::After(1), 6);
        assert_eq!(owner.view.get_chat_target_post().as_str(), "message-2");
        {
            let remotes = owner.remotes.borrow();
            let chat = &remotes.selected().unwrap().chat;
            assert!(chat.message_target.as_ref().is_none());
            assert_eq!(bodies(&chat.history), expected(["2", "3", "4"]));
            assert_eq!(chat.history.older, Some(2));
        }
        owner.suspend();
    }

    #[test]
    fn back_clears_notification_targeting_before_retaining_the_chat() {
        let (owner, _) = selected_chat();
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
            catalog.chat.message_target = Some(ChatTarget {
                channel_id: "desk".into(),
                message_id: "message-2".into(),
                sequence: 2,
            });
            catalog.chat.catalog_lookup =
                LookupState::Failed(CatalogLookup::Target, "paused".into());
            catalog.chat.history_lookup =
                LookupState::Failed(HistoryBound::After(1), "history unavailable".into());
        }
        owner.retain_reader();
        owner.open_workspace_chat_target(None);
        let remotes = owner.remotes.borrow();
        let chat = &remotes.selected().unwrap().chat;
        assert!(chat.target.as_ref().is_none());
        assert!(chat.message_target.as_ref().is_none());
        assert!(matches!(chat.catalog_lookup, LookupState::Idle));
        assert!(matches!(chat.history_lookup, LookupState::Idle));
        assert_eq!(chat.selected.as_ref().map(|c| c.id.as_ref()), Some("desk"));
    }

    #[test]
    fn notification_target_authority_loss_retires_the_visit() {
        let (owner, host) = selected_chat();
        owner.complete_target_channel(
            "target",
            Err(bkpr_foreground_transport::AuthorityChanged("session changed").into()),
        );
        assert!(owner.remotes.borrow().get(host.as_str()).is_none());
        assert_eq!(owner.view.get_connected_hosts().row_count(), 0);
        assert!(!owner.view.get_chat_busy());
    }

    #[test]
    fn repeated_pauses_during_initial_channel_loading_preserve_the_catalog_resume() {
        let owner = super::super::reconnect::tests::browser();
        let (_host, _endpoint, _panes) = super::super::reconnect::tests::workspace_visit(&owner);
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::LoadingChannels);
        let target = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("target".into()),
            name: "#target".into(),
            direct: false,
            can_post: true,
        };
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.catalog_lookup = LookupState::Pending;
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
        }
        owner.pause_focus();
        assert!(matches!(
            owner.resume_chat.get(),
            Some(ResumeChat::Channels)
        ));
        owner.pause_focus();
        assert!(matches!(
            owner.resume_chat.get(),
            Some(ResumeChat::Channels)
        ));
        assert!(owner.page.get() == Page::History);

        owner.resume_focus();
        assert!(
            matches!(
                owner
                    .remotes
                    .borrow()
                    .selected()
                    .unwrap()
                    .chat
                    .catalog_lookup,
                LookupState::Failed(CatalogLookup::Initial, _)
            ),
            "resume must restart the initial catalog lookup while no catalog exists"
        );
        owner.complete_channels(
            Ok(ChannelPage {
                channels: vec![target],
                next_after: None,
            }),
            true,
            CatalogLookup::Initial,
        );
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "target");
        {
            let remotes = owner.remotes.borrow();
            let chat = &remotes.selected().unwrap().chat;
            assert!(chat.target.as_ref().is_none());
            assert_eq!(
                chat.message_target
                    .as_ref()
                    .map(|target| target.message_id.as_str()),
                Some("message")
            );
        }
        owner.suspend();
    }

    #[test]
    fn notification_target_resolves_off_page_channels_and_clears_on_user_choice() {
        let owner = super::super::reconnect::tests::browser();
        let (_host, _endpoint, _panes) = super::super::reconnect::tests::workspace_visit(&owner);
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::LoadingChannels);
        let other = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("other".into()),
            name: "#other".into(),
            direct: false,
            can_post: true,
        };
        let target = ChannelEntry {
            workspace_id: "workspace".into(),
            id: ChannelId("target".into()),
            name: "#desk".into(),
            direct: false,
            can_post: true,
        };
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
        }
        // First page omits the target; the headless lookup fails synchronously
        // and leaves the target armed for the exact completion.
        owner.complete_channels(
            Ok(ChannelPage {
                channels: vec![other.clone()],
                next_after: Some(other.id.clone()),
            }),
            true,
            CatalogLookup::Initial,
        );
        assert!(matches!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .catalog_lookup,
            LookupState::Failed(CatalogLookup::Target, _)
        ));
        owner.complete_target_channel("target", Ok(Some(target.clone())));
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "target");
        assert!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .target
                .as_ref()
                .is_none()
        );
        owner.open_channel_user("other");
        assert_eq!(owner.view.get_chat_channel_id().as_str(), "other");

        // An explicit user choice during a pending target cancels that target.
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
        }
        owner.open_channel_user("other");
        assert!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .target
                .as_ref()
                .is_none()
        );
        owner.suspend();
    }

    #[test]
    fn notification_target_lookup_resumes_after_focus_loss() {
        let owner = super::super::reconnect::tests::browser();
        let (_host, _endpoint, _panes) = super::super::reconnect::tests::workspace_visit(&owner);
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::History);
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.channels = Some(Channels {
                first: ChannelPage {
                    channels: Vec::new(),
                    next_after: Some(ChannelId("after".into())),
                },
                page: None,
                recent: VecDeque::new(),
            });
            catalog.chat.target = Some(ChatTarget {
                channel_id: "target".into(),
                message_id: "message".into(),
                sequence: 9,
            });
            catalog.chat.catalog_lookup = LookupState::Pending;
        }
        owner.pause_focus();
        assert!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .target
                .as_ref()
                .is_some()
        );
        owner.resume_focus();
        assert!(matches!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .catalog_lookup,
            LookupState::Failed(CatalogLookup::Target, _)
        ));
        owner.suspend();
    }

    #[test]
    fn notification_target_missing_exact_channel_reports_error() {
        let owner = super::super::reconnect::tests::browser();
        let (_host, _endpoint, _panes) = super::super::reconnect::tests::workspace_visit(&owner);
        assert!(owner.select_workspace("workspace"));
        owner.page.set(Page::History);
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().unwrap();
            catalog.chat.target = Some(ChatTarget {
                channel_id: "missing".into(),
                message_id: "message".into(),
                sequence: 9,
            });
        }
        owner.complete_target_channel("missing", Ok(None));
        assert!(
            owner
                .view
                .get_chat_error()
                .as_str()
                .contains("channel is no longer available")
        );
        assert!(
            owner
                .remotes
                .borrow()
                .selected()
                .unwrap()
                .chat
                .target
                .as_ref()
                .is_none()
        );
        owner.suspend();
    }
}
