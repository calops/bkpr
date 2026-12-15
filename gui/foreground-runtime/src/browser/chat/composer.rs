use super::{Catalog, PaneBrowser};
use crate::{EndpointRequest, browser::Page};
use bkpr_foreground_transport::{
    AttachmentDescriptor, ChannelEntry, MAX_POST_BYTES, PaneCatalog, PostOutcome, new_post_key,
    post_channel,
};
use slint::SharedString;
use std::{rc::Rc, sync::Arc};

// Refuse a new draft rather than evicting an existing unsent one.
const MAX_DRAFTS: usize = 32;
const DRAFT_CAPACITY: &str = "Too many drafts. Clear one before starting another.";
const POST_UNKNOWN: &str = "Delivery unconfirmed. Not retried. Check history before reposting.";

#[derive(Default)]
pub(in crate::browser) struct Composer {
    drafts: Vec<Draft>,
    next_upload: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::browser) struct Target<'a> {
    session: &'a str,
    daemon: &'a str,
    instance: &'a str,
    workspace: &'a str,
    channel: &'a str,
}

impl<'a> Target<'a> {
    pub(in crate::browser) fn new(panes: &'a PaneCatalog, channel: &'a ChannelEntry) -> Self {
        Self {
            session: &panes.session.session_id,
            daemon: &panes.session.daemon_id,
            instance: &panes.session.session_instance_id,
            workspace: &channel.workspace_id,
            channel: channel.id.as_ref(),
        }
    }
}

struct Draft {
    session: String,
    daemon: String,
    instance: String,
    workspace: String,
    channel: String,
    text: SharedString,
    phase: Phase,
    attachment: Option<DraftAttachment>,
}

enum DraftAttachment {
    Uploading {
        id: u64,
        label: String,
    },
    Ready {
        descriptor: AttachmentDescriptor,
        label: String,
    },
}

impl DraftAttachment {
    fn ready(&self) -> Option<&AttachmentDescriptor> {
        match self {
            Self::Ready { descriptor, .. } => Some(descriptor),
            Self::Uploading { .. } => None,
        }
    }
}

pub(in crate::browser) struct PostRequest {
    pub text: SharedString,
    pub attachments: Vec<AttachmentDescriptor>,
}

enum Phase {
    Idle,
    Sending,
    Accepted,
    Rejected(String),
    Unknown,
}

impl Draft {
    fn target(&self) -> Target<'_> {
        Target {
            session: &self.session,
            daemon: &self.daemon,
            instance: &self.instance,
            workspace: &self.workspace,
            channel: &self.channel,
        }
    }

    fn editable(&self) -> bool {
        !matches!(self.phase, Phase::Sending | Phase::Unknown)
    }

    fn status(&self) -> SharedString {
        match &self.phase {
            Phase::Idle => "".into(),
            Phase::Sending => "Sending…".into(),
            Phase::Accepted => "Message sent".into(),
            Phase::Rejected(error) => slint::format!("Not sent: {error}"),
            Phase::Unknown => POST_UNKNOWN.into(),
        }
    }
}

impl Composer {
    fn index(&self, target: Target<'_>) -> Option<usize> {
        self.drafts
            .iter()
            .position(|draft| draft.target() == target)
    }

    fn pending(&self) -> Option<usize> {
        self.drafts
            .iter()
            .position(|draft| matches!(draft.phase, Phase::Sending))
    }

    fn edit(&mut self, target: Target<'_>, text: SharedString) -> Result<(), SharedString> {
        if text.len() > MAX_POST_BYTES {
            return Err(slint::format!(
                "Draft exceeds {MAX_POST_BYTES} UTF-8 bytes."
            ));
        }
        if let Some(index) = self.index(target) {
            let draft = &mut self.drafts[index];
            if draft.editable() {
                if text.is_empty() && draft.attachment.is_none() {
                    self.drafts.swap_remove(index);
                } else {
                    draft.text = text;
                    draft.phase = Phase::Idle;
                }
            }
        } else if !text.is_empty() {
            self.make_room()?;
            self.drafts.push(Draft {
                session: target.session.to_owned(),
                daemon: target.daemon.to_owned(),
                instance: target.instance.to_owned(),
                workspace: target.workspace.to_owned(),
                channel: target.channel.to_owned(),
                text,
                phase: Phase::Idle,
                attachment: None,
            });
        }
        Ok(())
    }

    fn has_room(&self) -> bool {
        self.drafts.len() < MAX_DRAFTS
            || self
                .drafts
                .iter()
                .any(|draft| matches!(draft.phase, Phase::Accepted))
    }

    fn make_room(&mut self) -> Result<(), SharedString> {
        if self.drafts.len() == MAX_DRAFTS {
            self.drafts
                .retain(|draft| !matches!(draft.phase, Phase::Accepted));
            if self.drafts.len() == MAX_DRAFTS {
                return Err(DRAFT_CAPACITY.into());
            }
        }
        Ok(())
    }

    pub(in crate::browser) fn begin_upload(
        &mut self,
        target: Target<'_>,
        label: String,
    ) -> Option<u64> {
        if self.pending().is_some() {
            return None;
        }
        let index = match self.index(target) {
            Some(index) => {
                let draft = &self.drafts[index];
                if !draft.editable() || draft.attachment.is_some() {
                    return None;
                }
                index
            }
            None => {
                self.make_room().ok()?;
                self.drafts.push(Draft {
                    session: target.session.to_owned(),
                    daemon: target.daemon.to_owned(),
                    instance: target.instance.to_owned(),
                    workspace: target.workspace.to_owned(),
                    channel: target.channel.to_owned(),
                    text: SharedString::default(),
                    phase: Phase::Idle,
                    attachment: None,
                });
                self.drafts.len() - 1
            }
        };
        self.next_upload = self.next_upload.wrapping_add(1);
        let id = self.next_upload;
        let draft = &mut self.drafts[index];
        draft.phase = Phase::Idle;
        draft.attachment = Some(DraftAttachment::Uploading { id, label });
        Some(id)
    }

    pub(in crate::browser) fn finish_upload(
        &mut self,
        target: Target<'_>,
        upload_id: u64,
        result: Result<AttachmentDescriptor, String>,
    ) -> bool {
        let Some(index) = self.index(target) else {
            return false;
        };
        let label = match &self.drafts[index].attachment {
            Some(DraftAttachment::Uploading { id, label }) if *id == upload_id => label.clone(),
            _ => return false,
        };
        match result {
            Ok(descriptor) => {
                self.drafts[index].attachment = Some(DraftAttachment::Ready { descriptor, label });
            }
            Err(_) => {
                self.drafts[index].attachment = None;
                if self.drafts[index].text.is_empty()
                    && matches!(self.drafts[index].phase, Phase::Idle)
                {
                    self.drafts.swap_remove(index);
                }
            }
        }
        true
    }

    pub(in crate::browser) fn cancel_uploading(&mut self) -> bool {
        let mut changed = false;
        let mut index = 0;
        while index < self.drafts.len() {
            if matches!(
                self.drafts[index].attachment,
                Some(DraftAttachment::Uploading { .. })
            ) {
                self.drafts[index].attachment = None;
                changed = true;
                if self.drafts[index].text.is_empty()
                    && matches!(self.drafts[index].phase, Phase::Idle)
                {
                    self.drafts.swap_remove(index);
                    continue;
                }
            }
            index += 1;
        }
        changed
    }

    pub(in crate::browser) fn clear_attachment(&mut self, target: Target<'_>) -> bool {
        let Some(index) = self.index(target) else {
            return false;
        };
        if self.drafts[index].attachment.take().is_none() {
            return false;
        }
        if self.drafts[index].text.is_empty()
            && matches!(self.drafts[index].phase, Phase::Idle | Phase::Rejected(_))
        {
            self.drafts.swap_remove(index);
        }
        true
    }

    pub(in crate::browser) fn attachment_label(&self, target: Target<'_>) -> String {
        match self
            .index(target)
            .and_then(|index| self.drafts[index].attachment.as_ref())
        {
            Some(DraftAttachment::Uploading { label, .. }) => {
                slint::format!("Uploading {label}…").to_string()
            }
            Some(DraftAttachment::Ready { label, .. }) => label.clone(),
            None => String::new(),
        }
    }

    pub(in crate::browser) fn can_upload(&self, target: Target<'_>) -> bool {
        self.pending().is_none()
            && match self.index(target) {
                Some(index) => {
                    let draft = &self.drafts[index];
                    draft.editable() && draft.attachment.is_none()
                }
                None => self.has_room(),
            }
    }

    pub(in crate::browser) fn is_uploading(&self, target: Target<'_>, upload_id: u64) -> bool {
        self.index(target).is_some_and(|index| {
            matches!(
                self.drafts[index].attachment,
                Some(DraftAttachment::Uploading { id, .. }) if id == upload_id
            )
        })
    }

    pub(in crate::browser) fn attachment_ready(&self, target: Target<'_>) -> bool {
        self.index(target).is_some_and(|index| {
            self.drafts[index]
                .attachment
                .as_ref()
                .is_some_and(|attachment| attachment.ready().is_some())
        })
    }

    pub(in crate::browser) fn has_attachment(&self, target: Target<'_>) -> bool {
        self.index(target)
            .is_some_and(|index| self.drafts[index].attachment.is_some())
    }

    fn begin(&mut self, target: Target<'_>) -> Option<PostRequest> {
        if self.pending().is_some() {
            return None;
        }
        let index = self.index(target)?;
        let draft = &mut self.drafts[index];
        if !draft.editable() {
            return None;
        }
        let attachments = match &draft.attachment {
            Some(attachment) => match attachment.ready() {
                Some(descriptor) => vec![descriptor.clone()],
                None => return None,
            },
            None => Vec::new(),
        };
        if draft.text.trim().is_empty() && attachments.is_empty() {
            return None;
        }
        draft.phase = Phase::Sending;
        Some(PostRequest {
            text: draft.text.clone(),
            attachments,
        })
    }

    fn finish(&mut self, phase: Phase) {
        let Some(index) = self.pending() else { return };
        let draft = &mut self.drafts[index];
        if matches!(phase, Phase::Accepted) {
            draft.text = SharedString::default();
            draft.attachment = None;
        }
        draft.phase = phase;
    }

    fn discard_unknown(&mut self, target: Target<'_>) {
        if let Some(index) = self.index(target)
            && matches!(self.drafts[index].phase, Phase::Unknown)
        {
            self.drafts.swap_remove(index);
        }
    }

    pub(super) fn close(&mut self, panes: &PaneCatalog, channel: &ChannelEntry) -> bool {
        self.index(Target::new(panes, channel))
            .is_some_and(|index| matches!(self.drafts.swap_remove(index).phase, Phase::Sending))
    }

    pub(in crate::browser) fn reconcile_workspaces(&mut self, panes: &PaneCatalog) {
        self.drafts.retain(|draft| {
            draft.session != panes.session.session_id
                || (draft.instance == panes.session.session_instance_id
                    && panes
                        .workspaces
                        .iter()
                        .any(|workspace| workspace.workspace_id == draft.workspace))
        });
    }

    pub(in crate::browser) fn reconcile_sessions(&mut self, current: impl Fn(&str, &str) -> bool) {
        self.drafts
            .retain(|draft| current(&draft.session, &draft.daemon));
    }
}

fn writable_target<'a>(
    panes: Option<&'a PaneCatalog>,
    selected: Option<&'a ChannelEntry>,
) -> Option<Target<'a>> {
    let channel = selected.filter(|channel| channel.can_post)?;
    Some(Target::new(panes?, channel))
}

impl PaneBrowser {
    pub(super) fn bind_composer(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner.view.on_edit_chat_draft(move |id, text| {
            let Some(owner) = weak.upgrade().filter(|owner| owner.is_channel(&id)) else {
                return text;
            };
            let mut catalog = owner.remotes.borrow_mut();
            let Some(catalog) = catalog.selected_mut() else {
                return text;
            };
            let Some(target) =
                writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref())
                    .filter(|target| target.channel == id.as_str())
            else {
                return text;
            };
            let notice = catalog.composer.edit(target, text).err();
            owner.publish_composer(catalog);
            if let Some(notice) = notice {
                owner.view.set_chat_post_status(notice);
            }
            catalog
                .composer
                .index(target)
                .map(|index| catalog.composer.drafts[index].text.clone())
                .unwrap_or_default()
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_submit_chat_post(move |id| {
            if let Some(owner) = weak.upgrade()
                && owner.is_channel(&id)
            {
                owner.submit_post(&id);
            }
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_discard_chat_draft(move |id| {
            if let Some(owner) = weak.upgrade()
                && owner.is_channel(&id)
            {
                let mut catalog = owner.remotes.borrow_mut();
                let Some(catalog) = catalog.selected_mut() else {
                    return;
                };
                let Some(target) =
                    writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref())
                        .filter(|target| target.channel == id.as_str())
                else {
                    return;
                };
                catalog.composer.discard_unknown(target);
                owner.restore_composer_text(catalog);
                owner.publish_composer(catalog);
            }
        });
    }

    pub(super) fn restore_composer_text(&self, catalog: &Catalog) {
        let text = writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref())
            .and_then(|target| catalog.composer.index(target))
            .map(|index| catalog.composer.drafts[index].text.clone())
            .unwrap_or_default();
        self.view.invoke_restore_chat_draft(text);
    }

    pub(super) fn publish_composer(&self, catalog: &Catalog) {
        let target = writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref());
        let draft = target
            .and_then(|target| catalog.composer.index(target))
            .map(|index| &catalog.composer.drafts[index]);
        let password_visit = catalog.endpoint.identity.uses_visit_password();
        let pick_pending = self.attachment_pick_pending();
        let mut status = draft.map(Draft::status).unwrap_or_default();
        if password_visit {
            let hint: SharedString = "File attachments require a saved SSH key.".into();
            status = if status.is_empty() {
                hint
            } else {
                slint::format!("{status} · {hint}")
            };
        }
        self.view.set_chat_writable(target.is_some());
        self.view.set_chat_post_status(status);
        self.view
            .set_chat_draft_editable(draft.is_none_or(Draft::editable));
        self.view
            .set_chat_can_discard(draft.is_some_and(|draft| matches!(draft.phase, Phase::Unknown)));
        let attachment_label = target
            .map(|target| catalog.composer.attachment_label(target))
            .unwrap_or_default();
        let attachment_ready =
            target.is_some_and(|target| catalog.composer.attachment_ready(target));
        let uploading = target.is_some_and(|target| catalog.composer.has_attachment(target))
            && !attachment_ready;
        let can_upload = target.is_some_and(|target| catalog.composer.can_upload(target));
        self.view.set_chat_attachment_label(attachment_label.into());
        self.view.set_chat_attachment_ready(attachment_ready);
        self.view.set_chat_can_attach(
            self.attachment_picker_configured()
                && !password_visit
                && self.page.get() == Page::History
                && self.view.get_chat_live()
                && target.is_some()
                && can_upload
                && catalog.composer.pending().is_none()
                && !pick_pending
                && !uploading,
        );
        self.view.set_chat_can_send(
            self.view.get_chat_live()
                && target.is_some()
                && catalog.composer.pending().is_none()
                && draft.is_none_or(Draft::editable)
                && !pick_pending
                && !uploading,
        );
    }

    fn submit_post(self: &Rc<Self>, id: &str) {
        if !self.view.get_chat_live() || self.attachment_pick_pending() {
            return;
        }
        let selected = {
            let mut borrowed = self.remotes.borrow_mut();
            borrowed.selected_mut().and_then(|catalog| {
                let panes = catalog.panes.clone()?;
                let channel = catalog.chat.selected.as_ref()?.clone();
                if !channel.can_post || channel.id.as_ref() != id {
                    return None;
                }
                let post = catalog.composer.begin(Target::new(&panes, &channel))?;
                self.publish_composer(catalog);
                Some((
                    catalog.row.id.clone(),
                    catalog.endpoint.clone(),
                    panes,
                    channel,
                    post,
                ))
            })
        };
        let Some((host, endpoint, panes, channel, post)) = selected else {
            return;
        };
        let weak = Rc::downgrade(self);
        let started = self.runtime.borrow_mut().start_chat_post(
            {
                let endpoint = endpoint.clone();
                move |cancelled| async move {
                    let key = match new_post_key() {
                        Ok(key) => key,
                        Err(error) => return Ok(PostOutcome::Rejected(format!("{error:#}"))),
                    };
                    Ok(post_channel(
                        &endpoint.config,
                        &endpoint.pin,
                        &endpoint.identity,
                        &panes.session,
                        &channel,
                        post.text.to_string(),
                        post.attachments.clone(),
                        key,
                        super::LOOKUP_DEADLINE,
                        async {
                            let _ = cancelled.await;
                        },
                    )
                    .await)
                }
            },
            {
                let host = host.clone();
                let endpoint = endpoint.clone();
                move |result| {
                    if let Some(owner) = weak.upgrade() {
                        let outcome = result
                            .unwrap_or_else(|error| PostOutcome::Unknown(format!("{error:#}")));
                        owner.complete_post(&host, &endpoint, outcome);
                    }
                }
            },
        );
        if let Err(error) = started {
            self.complete_post(
                &host,
                &endpoint,
                PostOutcome::Rejected(format!("{error:#}")),
            );
        }
    }

    fn complete_post(
        self: &Rc<Self>,
        host: &str,
        endpoint: &Arc<EndpointRequest>,
        outcome: PostOutcome,
    ) {
        let selected = self.is_selected_remote(host);
        let visible = selected && self.page.get() == Page::History;
        let mut borrowed = self.remotes.borrow_mut();
        let Some(catalog) = borrowed.get_mut(host).filter(|catalog| {
            Arc::ptr_eq(&catalog.endpoint, endpoint) && catalog.composer.pending().is_some()
        }) else {
            return;
        };
        let phase = match outcome {
            // The live watch alone admits new posts to the timeline.
            PostOutcome::Accepted(_) => Phase::Accepted,
            PostOutcome::Rejected(error) => Phase::Rejected(error),
            PostOutcome::Unknown(_) => Phase::Unknown,
            PostOutcome::CannotPost(error) => {
                self.reject_post_access(catalog, visible, error);
                return;
            }
            PostOutcome::AuthorityChanged(error) => {
                let message = slint::format!("Connection authority changed: {error}");
                catalog.composer.finish(Phase::Rejected(error));
                drop(borrowed);
                if selected {
                    self.selected_authority_failed(message, "");
                } else {
                    self.host_failed(host, message, true);
                }
                return;
            }
        };
        let clear_selected = visible
            && matches!(phase, Phase::Accepted)
            && catalog.composer.pending().is_some_and(|index| {
                writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref())
                    == Some(catalog.composer.drafts[index].target())
            });
        catalog.composer.finish(phase);
        if visible {
            if clear_selected {
                self.restore_composer_text(catalog);
            }
            self.publish_composer(catalog);
        }
    }

    fn reject_post_access(&self, catalog: &mut Catalog, visible: bool, error: String) {
        let Some(index) = catalog.composer.pending() else {
            return;
        };
        let denied = catalog.composer.drafts.swap_remove(index);
        let Some(panes) = catalog.panes.as_deref() else {
            return;
        };
        let denied_target = denied.target();
        let mark_read_only = |channel: &mut ChannelEntry| {
            if Target::new(panes, channel) == denied_target {
                channel.can_post = false;
                true
            } else {
                false
            }
        };
        let mut selected = false;
        for (index, chat) in std::iter::once(&mut catalog.chat)
            .chain(
                catalog
                    .retained_chat
                    .iter_mut()
                    .map(|retained| &mut retained.chat),
            )
            .enumerate()
        {
            if chat.selected.as_mut().is_some_and(mark_read_only) && index == 0 {
                selected = true;
            }
            if let Some(channels) = &mut chat.channels {
                for channel in channels
                    .first
                    .channels
                    .iter_mut()
                    .chain(channels.page.iter_mut().flat_map(|page| &mut page.channels))
                {
                    mark_read_only(channel);
                }
            }
        }
        if visible {
            self.publish_composer(catalog);
            if selected {
                self.restore_composer_text(catalog);
                self.view
                    .set_chat_post_status(slint::format!("Not sent: {error}"));
            }
        }
    }

    pub(in crate::browser) fn post_retirement_notice(&self) -> &'static str {
        if self.remotes.borrow().selected().is_some_and(|catalog| {
            catalog
                .composer
                .drafts
                .iter()
                .any(|draft| matches!(draft.phase, Phase::Sending | Phase::Unknown))
        }) {
            POST_UNKNOWN
        } else {
            ""
        }
    }

    pub(in crate::browser) fn cancel_post(&self) {
        self.runtime.borrow_mut().cancel_chat_post();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(channel: &str) -> Target<'_> {
        Target {
            session: "session",
            daemon: "daemon",
            instance: "instance",
            workspace: "workspace",
            channel,
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn late_verified_post_clears_the_draft_after_back_or_focus_loss() {
        use crate::browser::reconnect::tests::{browser, workspace_visit};
        use bkpr_foreground_transport::MessageEntry;

        let owner = browser();
        let (host, endpoint, _) = workspace_visit(&owner);
        let desk = target("desk");
        for back in [true, false] {
            owner.show(Page::History);
            {
                let mut remotes = owner.remotes.borrow_mut();
                let composer = &mut remotes.get_mut(&host).unwrap().composer;
                composer.edit(desk, "one post".into()).unwrap();
                assert!(composer.begin(desk).is_some());
            }
            if back {
                owner.back(false);
            } else {
                owner.pause_focus();
            }
            owner.complete_post(
                &host,
                &endpoint,
                PostOutcome::Accepted(MessageEntry {
                    author: "User".into(),
                    text: "one post".into(),
                    sequence: 1,
                    presentation: Default::default(),
                    attachments: Vec::new(),
                }),
            );
            let remotes = owner.remotes.borrow();
            let composer = &remotes.get(&host).unwrap().composer;
            let draft = &composer.drafts[composer.index(desk).unwrap()];
            assert!(matches!(draft.phase, Phase::Accepted));
            assert!(draft.text.is_empty());
        }
    }

    #[test]
    fn drafts_never_cross_channels_workspaces_or_runtime_incarnations() {
        let mut composer = Composer::default();
        let desk = target("desk");
        let team = target("team");
        let elsewhere = Target {
            workspace: "elsewhere",
            ..desk
        };
        let restarted = Target {
            instance: "new instance",
            ..desk
        };
        composer.edit(desk, "desk draft".into()).unwrap();
        composer.edit(team, "team draft".into()).unwrap();
        composer.edit(elsewhere, "elsewhere draft".into()).unwrap();
        assert!(composer.index(restarted).is_none());
        assert_eq!(
            composer.begin(elsewhere).unwrap().text.as_str(),
            "elsewhere draft"
        );
        assert!(composer.begin(team).is_none());
        composer.finish(Phase::Accepted);
        assert_eq!(composer.begin(team).unwrap().text.as_str(), "team draft");
        composer.finish(Phase::Rejected("rejected".into()));
        assert_eq!(composer.begin(desk).unwrap().text.as_str(), "desk draft");
    }

    #[test]
    fn uncertain_delivery_never_resubmits_or_edits_the_frozen_body() {
        let mut composer = Composer::default();
        let desk = target("desk");
        composer.edit(desk, "one post".into()).unwrap();
        assert!(composer.begin(desk).is_some());
        composer.finish(Phase::Unknown);
        composer.edit(desk, "late input".into()).unwrap();
        assert!(composer.begin(desk).is_none());
        assert_eq!(
            composer.drafts[composer.index(desk).unwrap()].text.as_str(),
            "one post"
        );
        composer.discard_unknown(desk);
        assert!(composer.begin(desk).is_none());
        composer.edit(desk, "new post".into()).unwrap();
        assert_eq!(composer.begin(desk).unwrap().text.as_str(), "new post");
    }

    #[test]
    fn draft_limits_reject_without_truncating_or_evicting_unsent_text() {
        let mut composer = Composer::default();
        let desk = target("desk");
        let exact = "é".repeat(MAX_POST_BYTES / 2);
        composer.edit(desk, exact.as_str().into()).unwrap();
        assert!(composer.edit(desk, format!("{exact}é").into()).is_err());
        for index in 1..MAX_DRAFTS {
            composer
                .edit(target(&index.to_string()), "draft".into())
                .unwrap();
        }
        assert!(composer.edit(target("extra"), "cannot fit".into()).is_err());
        assert!(composer.can_upload(desk));
        assert!(!composer.can_upload(target("extra")));
        assert_eq!(composer.begin(desk).unwrap().text.as_str(), exact);
        assert!(!composer.can_upload(desk));
        composer.finish(Phase::Accepted);
        assert!(composer.can_upload(target("extra")));
        composer
            .edit(target("extra"), "can now fit".into())
            .unwrap();
        assert_eq!(
            composer.begin(target("extra")).unwrap().text.as_str(),
            "can now fit"
        );
    }

    fn descriptor(name: &str, bytes: u32) -> AttachmentDescriptor {
        use bkpr_protocol::channels::{AttachmentFile, AttachmentId, AttachmentMediaType};
        AttachmentDescriptor {
            id: AttachmentId(format!("attachment-{name}")),
            media_type: AttachmentMediaType::File,
            alt_text: None,
            byte_len: bytes,
            file: Some(AttachmentFile {
                session_id: "session".into(),
                host_path: format!("/tmp/{name}").into(),
                display_name: name.into(),
                mime_type: "text/plain".into(),
                sha256: "0".repeat(64),
                download_only: false,
            }),
        }
    }

    #[test]
    fn attachment_stages_upload_posts_and_clears_with_the_draft() {
        let mut composer = Composer::default();
        let desk = target("desk");
        let upload = composer
            .begin_upload(desk, "notes.txt".into())
            .expect("upload slot");
        assert_eq!(composer.attachment_label(desk), "Uploading notes.txt…");
        assert!(!composer.attachment_ready(desk));
        assert!(composer.begin(desk).is_none());
        assert!(composer.finish_upload(desk, upload, Ok(descriptor("notes.txt", 12))));
        assert_eq!(composer.attachment_label(desk), "notes.txt");
        assert!(composer.attachment_ready(desk));
        let post = composer.begin(desk).expect("attachment-only post");
        assert_eq!(post.text.as_str(), "");
        assert_eq!(post.attachments.len(), 1);
        composer.finish(Phase::Rejected("retry".into()));
        assert!(composer.attachment_ready(desk));
        assert!(composer.begin(desk).is_some());
        composer.finish(Phase::Accepted);
        assert!(composer.begin(desk).is_none());
        assert!(composer.attachment_label(desk).is_empty());
        assert!(!composer.has_attachment(desk));
    }

    #[test]
    fn clearing_attachment_from_empty_rejected_draft_frees_capacity() {
        let mut composer = Composer::default();
        let desk = target("desk");
        for index in 1..MAX_DRAFTS {
            composer
                .edit(target(&index.to_string()), "draft".into())
                .unwrap();
        }
        let upload = composer.begin_upload(desk, "notes.txt".into()).unwrap();
        assert!(composer.finish_upload(desk, upload, Ok(descriptor("notes.txt", 12))));
        assert!(composer.begin(desk).is_some());
        composer.finish(Phase::Rejected("retry".into()));
        assert!(composer.clear_attachment(desk));
        assert!(composer.index(desk).is_none());
        composer.edit(target("extra"), "can fit".into()).unwrap();
    }

    #[test]
    fn attachment_upload_failure_prunes_empty_draft_and_keeps_text() {
        let mut composer = Composer::default();
        let desk = target("desk");
        let upload = composer.begin_upload(desk, "notes.txt".into()).unwrap();
        assert!(composer.finish_upload(desk, upload, Err("denied".into())));
        assert!(composer.index(desk).is_none());
        composer.edit(desk, "hello".into()).unwrap();
        let upload = composer.begin_upload(desk, "notes.txt".into()).unwrap();
        assert!(composer.is_uploading(desk, upload));
        composer.cancel_uploading();
        assert!(composer.index(desk).is_some());
        assert_eq!(composer.attachment_label(desk), "");
        assert!(composer.begin(desk).is_some());
        assert!(
            composer
                .begin_upload(target("team"), "blocked.txt".into())
                .is_none()
        );
        composer.finish(Phase::Rejected("retry".into()));
        let upload = composer
            .begin_upload(target("team"), "other.txt".into())
            .unwrap();
        assert!(composer.is_uploading(target("team"), upload));
        assert!(composer.clear_attachment(target("team")));
        assert!(!composer.has_attachment(target("team")));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn picker_result_is_bound_to_its_original_channel_and_cleans_temp_files() {
        use super::super::{ChannelPage, Channels};
        use crate::browser::reconnect::tests::{browser, workspace_visit};
        use std::{cell::Cell, collections::VecDeque};

        let owner = browser();
        let (_host, _endpoint, _panes) = workspace_visit(&owner);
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
                    next_after: None,
                },
                page: None,
                recent: VecDeque::new(),
            });
            catalog.chat.selected = Some(channel.clone());
        }
        owner.page.set(Page::History);
        owner.view.set_chat_channel_id(channel.id.as_ref().into());
        owner.view.set_chat_live(true);
        let launches = Rc::new(Cell::new(0));
        let last_pick = Rc::new(Cell::new(0));
        let count = launches.clone();
        let picked = last_pick.clone();
        owner.configure_attachment_picker(move |pick_id| {
            count.set(count.get() + 1);
            picked.set(pick_id);
            Ok(())
        });
        {
            let remotes = owner.remotes.borrow();
            owner.publish_composer(remotes.selected().unwrap());
        }
        assert!(owner.view.get_chat_can_attach());
        owner.view.invoke_attach_chat();
        assert_eq!(launches.get(), 1);
        let first_pick = last_pick.get();
        assert!(!owner.view.get_chat_can_attach());
        assert!(!owner.view.get_chat_can_send());

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("picked.txt");
        std::fs::write(&path, b"hello").unwrap();
        owner.view.set_can_connect(false);
        owner.view.invoke_attachment_picked(
            path.to_string_lossy().as_ref().into(),
            "notes.txt".into(),
            "text/plain".into(),
            "".into(),
            first_pick,
        );
        assert!(path.exists());
        assert_eq!(
            owner.view.get_chat_attachment_label().as_str(),
            "Uploading notes.txt…"
        );
        assert!(!owner.view.get_chat_attachment_ready());
        assert!(!owner.view.get_chat_can_send());
        owner.cancel_attachment_work(true);
        assert!(!path.exists());
        assert_eq!(owner.view.get_chat_attachment_label().as_str(), "");
        assert!(owner.view.get_chat_can_send());

        owner.view.set_can_connect(true);
        owner.view.invoke_attach_chat();
        let stale_pick = last_pick.get();
        assert_ne!(stale_pick, first_pick);
        owner.cancel_attachment_work(true);
        owner.view.invoke_attach_chat();
        let active_pick = last_pick.get();
        assert_ne!(active_pick, stale_pick);
        assert_eq!(launches.get(), 3);
        assert!(!owner.view.get_chat_can_attach());
        let stale = directory.path().join("stale.txt");
        std::fs::write(&stale, b"stale").unwrap();
        owner.view.invoke_attachment_picked(
            stale.to_string_lossy().as_ref().into(),
            "stale.txt".into(),
            "text/plain".into(),
            "".into(),
            stale_pick,
        );
        assert!(!stale.exists());
        assert!(!owner.view.get_chat_can_attach());
        owner.view.set_can_connect(false);
        let current = directory.path().join("current.txt");
        std::fs::write(&current, b"current").unwrap();
        owner.view.invoke_attachment_picked(
            current.to_string_lossy().as_ref().into(),
            "current.txt".into(),
            "text/plain".into(),
            "".into(),
            active_pick,
        );
        assert_eq!(
            owner.view.get_chat_attachment_label().as_str(),
            "Uploading current.txt…"
        );
        owner.cancel_attachment_work(true);
        assert!(!current.exists());

        owner.view.set_can_connect(true);
        owner.view.invoke_attach_chat();
        let late_pick = last_pick.get();
        owner.leave_reader();
        let late = directory.path().join("late.txt");
        std::fs::write(&late, b"late").unwrap();
        owner.view.invoke_attachment_picked(
            late.to_string_lossy().as_ref().into(),
            "late.txt".into(),
            "text/plain".into(),
            "".into(),
            late_pick,
        );
        assert!(!late.exists());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn focus_loss_keeps_uploading_draft_for_late_verified_receipt() {
        use super::super::AttachmentTarget;
        use super::super::{ChannelPage, Channels};
        use crate::browser::reconnect::tests::{browser, workspace_visit};
        use std::collections::VecDeque;

        let owner = browser();
        let (host, endpoint, panes) = workspace_visit(&owner);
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
                    next_after: None,
                },
                page: None,
                recent: VecDeque::new(),
            });
            catalog.chat.selected = Some(channel.clone());
        }
        owner.page.set(Page::History);
        owner.view.set_chat_channel_id(channel.id.as_ref().into());
        owner.view.set_chat_live(true);
        let upload_id = {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.selected_mut().expect("selected visit");
            let panes = catalog.panes.clone().expect("selected panes");
            catalog
                .composer
                .begin_upload(Target::new(&panes, &channel), "focus.txt".into())
                .unwrap()
        };
        owner.publish_selected_composer();
        assert_eq!(
            owner.view.get_chat_attachment_label().as_str(),
            "Uploading focus.txt…"
        );
        assert!(!owner.view.get_chat_can_send());
        assert!(!owner.view.get_chat_can_attach());
        owner.pause_focus();
        owner.complete_attachment_upload(
            AttachmentTarget {
                host: host.to_string(),
                endpoint,
                panes,
                channel: channel.clone(),
            },
            upload_id,
            Ok(descriptor("focus.txt", 12)),
        );
        let remotes = owner.remotes.borrow();
        let catalog = remotes.selected().expect("selected visit");
        let panes = catalog.panes.as_ref().expect("selected panes");
        let target = Target::new(panes, &channel);
        assert!(catalog.composer.attachment_ready(target));
        assert_eq!(catalog.composer.attachment_label(target), "focus.txt");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn password_visit_disables_attach_with_visible_explanation() {
        use super::super::{ChannelPage, Channels};
        use crate::browser::reconnect::tests::{browser, workspace_visit};
        use bkpr_foreground_transport::UserIdentity;
        use std::{cell::Cell, collections::VecDeque};

        let owner = browser();
        let (_host, endpoint, _panes) = workspace_visit(&owner);
        drop(endpoint);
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
            Arc::get_mut(&mut catalog.endpoint)
                .expect("sole endpoint owner")
                .identity = UserIdentity::password_for_visit("fixture".into()).unwrap();
            catalog.chat.channels = Some(Channels {
                first: ChannelPage {
                    channels: vec![channel.clone()],
                    next_after: None,
                },
                page: None,
                recent: VecDeque::new(),
            });
            catalog.chat.selected = Some(channel.clone());
        }
        owner.page.set(Page::History);
        owner.view.set_chat_channel_id(channel.id.as_ref().into());
        owner.view.set_chat_live(true);
        let launches = Rc::new(Cell::new(0));
        let count = launches.clone();
        owner.configure_attachment_picker(move |_| {
            count.set(count.get() + 1);
            Ok(())
        });
        owner.publish_selected_composer();
        assert!(!owner.view.get_chat_can_attach());
        assert!(
            owner
                .view
                .get_chat_post_status()
                .contains("File attachments require a saved SSH key.")
        );
        owner.view.invoke_attach_chat();
        assert_eq!(launches.get(), 0);
    }
}
