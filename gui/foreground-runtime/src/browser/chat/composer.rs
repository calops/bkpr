use super::{Catalog, PaneBrowser};
use crate::{EndpointRequest, browser::Page};
use bkpr_foreground_transport::{
    ChannelEntry, MAX_POST_BYTES, PaneCatalog, PostOutcome, new_post_key, post_channel,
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target<'a> {
    session: &'a str,
    daemon: &'a str,
    instance: &'a str,
    workspace: &'a str,
    channel: &'a str,
}

impl<'a> Target<'a> {
    fn new(panes: &'a PaneCatalog, channel: &'a ChannelEntry) -> Self {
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
                if text.is_empty() {
                    self.drafts.swap_remove(index);
                } else {
                    draft.text = text;
                    draft.phase = Phase::Idle;
                }
            }
        } else if !text.is_empty() {
            if self.drafts.len() == MAX_DRAFTS {
                self.drafts
                    .retain(|draft| !matches!(draft.phase, Phase::Accepted));
                if self.drafts.len() == MAX_DRAFTS {
                    return Err(DRAFT_CAPACITY.into());
                }
            }
            self.drafts.push(Draft {
                session: target.session.to_owned(),
                daemon: target.daemon.to_owned(),
                instance: target.instance.to_owned(),
                workspace: target.workspace.to_owned(),
                channel: target.channel.to_owned(),
                text,
                phase: Phase::Idle,
            });
        }
        Ok(())
    }

    fn begin(&mut self, target: Target<'_>) -> Option<SharedString> {
        if self.pending().is_some() {
            return None;
        }
        let index = self.index(target)?;
        let draft = &mut self.drafts[index];
        if !draft.editable() || draft.text.trim().is_empty() {
            return None;
        }
        draft.phase = Phase::Sending;
        Some(draft.text.clone())
    }

    fn finish(&mut self, phase: Phase) {
        let Some(index) = self.pending() else { return };
        let draft = &mut self.drafts[index];
        if matches!(phase, Phase::Accepted) {
            draft.text = SharedString::default();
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
        self.view.set_chat_writable(target.is_some());
        self.view
            .set_chat_post_status(draft.map(Draft::status).unwrap_or_default());
        self.view
            .set_chat_draft_editable(draft.is_none_or(Draft::editable));
        self.view
            .set_chat_can_discard(draft.is_some_and(|draft| matches!(draft.phase, Phase::Unknown)));
        self.view.set_chat_can_send(
            self.view.get_chat_live()
                && target.is_some()
                && catalog.composer.pending().is_none()
                && draft.is_none_or(Draft::editable),
        );
    }

    fn submit_post(self: &Rc<Self>, id: &str) {
        if !self.view.get_chat_live() {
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
                let text = catalog.composer.begin(Target::new(&panes, &channel))?;
                self.publish_composer(catalog);
                Some((
                    catalog.row.id.clone(),
                    catalog.endpoint.clone(),
                    panes,
                    channel,
                    text,
                ))
            })
        };
        let Some((host, endpoint, panes, channel, text)) = selected else {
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
                        text.to_string(),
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
            composer.begin(elsewhere).unwrap().as_str(),
            "elsewhere draft"
        );
        assert!(composer.begin(team).is_none());
        composer.finish(Phase::Accepted);
        assert_eq!(composer.begin(team).unwrap().as_str(), "team draft");
        composer.finish(Phase::Rejected("rejected".into()));
        assert_eq!(composer.begin(desk).unwrap().as_str(), "desk draft");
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
        assert_eq!(composer.begin(desk).unwrap().as_str(), "new post");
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
        assert_eq!(composer.begin(desk).unwrap().as_str(), exact);
        composer.finish(Phase::Accepted);
        composer
            .edit(target("extra"), "can now fit".into())
            .unwrap();
        assert_eq!(
            composer.begin(target("extra")).unwrap().as_str(),
            "can now fit"
        );
    }
}
