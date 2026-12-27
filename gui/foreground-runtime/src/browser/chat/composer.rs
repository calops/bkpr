use super::{Catalog, PaneBrowser};
use crate::{EndpointRequest, browser::Page};
use bkpr_foreground_transport::{
    ChannelEntry, PaneCatalog, PostOutcome, new_post_key, post_channel,
};
pub(in crate::browser) use bkpr_mobile_core::chat_draft::{
    Composer, Draft, POST_UNKNOWN, Phase, Selection, Target, UploadCompletion,
};
use bkpr_mobile_preview::{DraftEdit, DraftFileRow};
use slint::{Model, ModelRc, SharedString, VecModel};
use std::{ops::Range, rc::Rc, sync::Arc};

fn writable_target<'a>(
    panes: Option<&'a PaneCatalog>,
    selected: Option<&'a ChannelEntry>,
) -> Option<Target<'a>> {
    let channel = selected.filter(|channel| channel.can_post)?;
    Some(Target::new(&panes?.session, channel))
}

impl PaneBrowser {
    pub(super) fn bind_composer(owner: &Rc<Self>) {
        let weak = Rc::downgrade(owner);
        owner.view.on_edit_chat_draft(
            move |id, text, old_anchor, old_caret, new_anchor, new_caret| {
                // Android may commit preedit after foreground I/O has stopped.
                let Some(owner) = weak
                    .upgrade()
                    .filter(|owner| owner.is_presented_channel(&id))
                else {
                    return DraftEdit {
                        text,
                        accepted: false,
                    };
                };
                let mut remotes = owner.remotes.borrow_mut();
                let Some(catalog) = remotes.selected_mut() else {
                    return DraftEdit {
                        text,
                        accepted: false,
                    };
                };
                let Some(target) =
                    writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref())
                        .filter(|target| target.channel == id.as_str())
                else {
                    return DraftEdit {
                        text,
                        accepted: false,
                    };
                };
                let edit = catalog.composer.edit_at(
                    target,
                    text.into(),
                    Selection {
                        anchor: old_anchor,
                        caret: old_caret,
                    },
                    Selection {
                        anchor: new_anchor,
                        caret: new_caret,
                    },
                );
                let text = catalog.composer.text(target).unwrap_or_default().into();
                owner.publish_composer(catalog);
                let cancellation = match &edit {
                    Ok(Some(id)) => Some((catalog.row.id.clone(), catalog.endpoint.clone(), *id)),
                    _ => None,
                };
                drop(remotes);
                let accepted = edit.is_ok();
                if let Some((host, endpoint, id)) = cancellation {
                    owner.cancel_composer_upload(&host, &endpoint, id);
                }
                if let Err(notice) = edit {
                    owner.set_post_status(notice.into());
                }
                DraftEdit { text, accepted }
            },
        );
        let weak = Rc::downgrade(owner);
        owner.view.on_remove_chat_draft_file(move |channel, file| {
            let Some(owner) = weak.upgrade().filter(|owner| owner.is_channel(&channel)) else {
                return;
            };
            {
                let mut remotes = owner.remotes.borrow_mut();
                let Some(catalog) = remotes.selected_mut() else {
                    return;
                };
                let Some(target) =
                    writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref())
                        .filter(|target| target.channel == channel.as_str())
                else {
                    return;
                };
                catalog.composer.request_removal(target, &file);
            }
            owner.apply_composer_removals(&channel);
        });
        let weak = Rc::downgrade(owner);
        owner.view.on_chat_draft_edit_settled(move |channel| {
            if let Some(owner) = weak.upgrade() {
                owner.apply_composer_removals(&channel);
            }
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

    /// Apply queued marker removals only once the original native edit settles.
    pub(super) fn apply_composer_removals(&self, channel: &str) {
        if !self.is_presented_channel(channel) || self.view.get_chat_draft_edit_unsettled() {
            return;
        }
        let mut remotes = self.remotes.borrow_mut();
        let Some(catalog) = remotes.selected_mut() else {
            return;
        };
        let Some(target) =
            writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref())
                .filter(|target| target.channel == channel)
        else {
            return;
        };
        let mut selection = self.composer_selection();
        let Some((cancel, error)) = catalog.composer.apply_removals(target, &mut selection) else {
            return;
        };
        self.restore_composer_text_at(catalog, selection.anchor, selection.caret);
        self.publish_composer(catalog);
        let cancellation = cancel.map(|id| (catalog.row.id.clone(), catalog.endpoint.clone(), id));
        drop(remotes);
        if let Some((host, endpoint, id)) = cancellation {
            self.cancel_composer_upload(&host, &endpoint, id);
        }
        if let Some(error) = error {
            self.set_post_status(slint::format!("Attachment upload failed: {error}"));
        }
    }

    fn composer_selection(&self) -> Selection {
        Selection {
            anchor: self.view.get_chat_anchor_byte_offset(),
            caret: self.view.get_chat_caret_byte_offset(),
        }
    }

    fn composer_text(catalog: &Catalog) -> SharedString {
        writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref())
            .and_then(|target| catalog.composer.text(target))
            .unwrap_or_default()
            .into()
    }

    pub(super) fn restore_composer_text(&self, catalog: &Catalog) {
        let text = Self::composer_text(catalog);
        let end = text.len() as i32;
        self.view.invoke_restore_chat_draft(text, end, end);
    }

    /// Sync an external draft mutation and its resulting native selection.
    pub(super) fn restore_composer_text_at(&self, catalog: &Catalog, anchor: i32, caret: i32) {
        self.view
            .invoke_restore_chat_draft(Self::composer_text(catalog), anchor, caret);
    }

    /// Sync removal of a marker without moving either selection endpoint more than necessary.
    pub(super) fn restore_composer_after_marker_removal(
        &self,
        catalog: &Catalog,
        removed: Range<usize>,
    ) {
        let mut selection = self.composer_selection();
        selection.remove(&removed);
        self.restore_composer_text_at(catalog, selection.anchor, selection.caret);
    }

    pub(super) fn publish_composer(&self, catalog: &Catalog) {
        let target = writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref());
        let draft = target.and_then(|target| catalog.composer.draft(target));
        let password_visit = catalog.endpoint.identity.uses_visit_password();
        let pick_pending = self.attachment_pick_pending();
        let mut status: SharedString = draft.map(Draft::status).unwrap_or_default().into();
        let has_composer_status = !status.is_empty();
        if password_visit {
            let hint: SharedString = "File attachments require a saved SSH key.".into();
            status = if status.is_empty() {
                hint
            } else {
                slint::format!("{status} · {hint}")
            };
        }
        self.view.set_chat_writable(target.is_some());
        if has_composer_status {
            self.set_post_status(status);
        } else {
            self.view.set_chat_post_status(status);
        }
        self.view
            .set_chat_draft_editable(draft.is_none_or(Draft::editable));
        self.view
            .set_chat_can_discard(draft.is_some_and(|draft| matches!(draft.phase, Phase::Unknown)));
        let files: Vec<_> = draft
            .into_iter()
            .flat_map(Draft::files)
            .map(|file| DraftFileRow {
                key: file.key.as_str().into(),
                name: file.name.as_str().into(),
                glyph: file.glyph.as_str().into(),
            })
            .collect();
        if !self
            .view
            .get_chat_draft_files()
            .iter()
            .eq(files.iter().cloned())
        {
            self.view
                .set_chat_draft_files(ModelRc::new(VecModel::from(files)));
        }
        let uploading = draft.is_some_and(Draft::is_uploading);
        let can_upload = target.is_some_and(|target| catalog.composer.can_upload(target));
        self.view.set_chat_can_attach(
            self.attachment_picker_configured()
                && !password_visit
                && self.page.get() == Page::History
                && self.view.get_chat_live()
                && can_upload
                && !pick_pending,
        );
        self.view.set_chat_can_send(
            self.view.get_chat_live()
                && target.is_some()
                && catalog.composer.sending().is_none()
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
                let post = catalog
                    .composer
                    .begin(Target::new(&panes.session, &channel))?;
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
                        post.attachments,
                        post.attachment_spans,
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
            Arc::ptr_eq(&catalog.endpoint, endpoint) && catalog.composer.sending().is_some()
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
            && catalog.composer.sending().is_some_and(|draft| {
                writable_target(catalog.panes.as_deref(), catalog.chat.selected.as_ref())
                    == Some(draft.target())
            });
        catalog.composer.finish(phase);
        if visible {
            if clear_selected {
                self.restore_composer_text(catalog);
            }
            self.publish_composer(catalog);
            if clear_selected {
                self.show_post_toast("Message sent".into());
            }
        }
    }

    fn reject_post_access(&self, catalog: &mut Catalog, visible: bool, error: String) {
        let Some(denied) = catalog.composer.take_sending() else {
            return;
        };
        let Some(panes) = catalog.panes.as_deref() else {
            return;
        };
        let denied_target = denied.target();
        let mark_read_only = |channel: &mut ChannelEntry| {
            if Target::new(&panes.session, channel) == denied_target {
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
                self.set_post_status(slint::format!("Not sent: {error}"));
            }
        }
    }

    pub(in crate::browser) fn post_retirement_notice(&self) -> &'static str {
        if self
            .remotes
            .borrow()
            .selected()
            .is_some_and(|catalog| catalog.composer.delivery_uncertain())
        {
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

    fn edit(composer: &mut Composer, target: Target<'_>, text: &str) {
        composer
            .edit_at(
                target,
                text.into(),
                Selection::default(),
                Selection::default(),
            )
            .unwrap();
    }

    fn target(channel: &str) -> Target<'_> {
        Target {
            session: "session",
            daemon: "daemon",
            instance: "instance",
            workspace: "workspace",
            channel,
        }
    }

    fn descriptor(name: &str, bytes: u32) -> bkpr_foreground_transport::AttachmentDescriptor {
        use bkpr_foreground_transport::AttachmentDescriptor;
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
    #[cfg(target_os = "linux")]
    fn accepted_post_publishes_transient_toast_not_persistent_status() {
        use crate::browser::reconnect::tests::{browser, workspace_visit};
        use bkpr_foreground_transport::MessageEntry;

        let owner = browser();
        let (host, endpoint, _) = workspace_visit(&owner);
        owner.page.set(Page::History);
        {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.get_mut(&host).unwrap();
            catalog.chat.selected = Some(ChannelEntry {
                workspace_id: "workspace".into(),
                id: bkpr_protocol::channels::ChannelId("desk".into()),
                name: "#desk".into(),
                direct: false,
                can_post: true,
            });
            let panes = catalog.panes.clone().expect("selected panes");
            let channel = catalog.chat.selected.clone().expect("selected channel");
            let target = Target::new(&panes.session, &channel);
            let composer = &mut catalog.composer;
            edit(composer, target, "hello");
            assert!(composer.begin(target).is_some());
        }
        owner.complete_post(
            &host,
            &endpoint,
            PostOutcome::Accepted(MessageEntry {
                author: "User".into(),
                text: "hello".into(),
                sequence: 1,
                presentation: Default::default(),
                attachments: Vec::new(),
                attachment_spans: Vec::new(),
            }),
        );
        assert_eq!(owner.view.get_chat_post_status().as_str(), "");
        assert_eq!(owner.view.get_chat_post_toast().as_str(), "Message sent");
        let first_serial = owner.view.get_chat_post_toast_serial();
        assert!(first_serial > 0);
        owner.view.invoke_dismiss_chat_post_toast();
        assert_eq!(owner.view.get_chat_post_toast().as_str(), "");

        let accepted = |text: &str| {
            PostOutcome::Accepted(MessageEntry {
                author: "User".into(),
                text: text.into(),
                sequence: 1,
                presentation: Default::default(),
                attachments: Vec::new(),
                attachment_spans: Vec::new(),
            })
        };
        let queue = |owner: &crate::browser::PaneBrowser, text: &str| {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.get_mut(&host).unwrap();
            let panes = catalog.panes.clone().expect("selected panes");
            let channel = catalog.chat.selected.clone().expect("selected channel");
            let target = Target::new(&panes.session, &channel);
            edit(&mut catalog.composer, target, text);
            assert!(catalog.composer.begin(target).is_some());
        };

        // A persistent rejection replaces and clears any active success toast.
        queue(&owner, "again");
        owner.complete_post(&host, &endpoint, accepted("again"));
        assert_eq!(owner.view.get_chat_post_toast().as_str(), "Message sent");
        queue(&owner, "fails");
        owner.complete_post(&host, &endpoint, PostOutcome::Rejected("busy".into()));
        assert_eq!(owner.view.get_chat_post_status().as_str(), "Not sent: busy");
        assert_eq!(owner.view.get_chat_post_toast().as_str(), "");

        // A channel transition clears the toast from the previous channel.
        queue(&owner, "third");
        owner.complete_post(&host, &endpoint, accepted("third"));
        assert_eq!(owner.view.get_chat_post_toast().as_str(), "Message sent");
        owner.show_channel(None);
        assert_eq!(owner.view.get_chat_post_toast().as_str(), "");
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
                edit(composer, desk, "one post");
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
                    attachment_spans: Vec::new(),
                }),
            );
            let remotes = owner.remotes.borrow();
            let composer = &remotes.get(&host).unwrap().composer;
            let draft = composer.draft(desk).unwrap();
            assert!(matches!(draft.phase, Phase::Accepted));
            assert!(draft.text.is_empty());
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn picker_result_is_bound_to_its_original_channel_and_cleans_temp_files() {
        use super::super::ChannelPage;
        use crate::browser::reconnect::tests::{browser, workspace_visit};
        use bkpr_mobile_core::chat_reader::Channels;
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
            owner.view.get_chat_post_status().as_str(),
            "Uploading notes.txt…"
        );
        assert_eq!(owner.view.get_chat_caret_byte_offset(), 8);
        assert!(!owner.view.get_chat_can_send());
        owner.cancel_attachment_work(true);
        assert!(!path.exists());
        assert_eq!(owner.view.get_chat_caret_byte_offset(), 0);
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
            owner.view.get_chat_post_status().as_str(),
            "Uploading current.txt…"
        );
        owner.cancel_attachment_work(true);
        assert!(!current.exists());

        owner.view.set_can_connect(true);
        owner.view.invoke_attach_chat();
        let edited_pick = last_pick.get();
        let edit = |text, old_end, new_end| {
            owner.view.invoke_edit_chat_draft(
                channel.id.as_ref().into(),
                text,
                old_end,
                old_end,
                new_end,
                new_end,
            );
        };
        edit("temporary edit".into(), 0, 14);
        edit("".into(), 14, 0);
        let edited = directory.path().join("edited.txt");
        std::fs::write(&edited, b"edited").unwrap();
        owner.view.invoke_attachment_picked(
            edited.to_string_lossy().as_ref().into(),
            "edited.txt".into(),
            "text/plain".into(),
            "".into(),
            edited_pick,
        );
        assert!(!edited.exists());
        assert_eq!(owner.view.get_chat_caret_byte_offset(), 0);
        assert!(owner.view.get_chat_can_send());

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
        use super::super::ChannelPage;
        use crate::browser::reconnect::tests::{browser, workspace_visit};
        use bkpr_mobile_core::chat_reader::Channels;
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
            let (id, caret) = catalog
                .composer
                .begin_upload(
                    Target::new(&panes.session, &channel),
                    "focus.txt".into(),
                    0,
                    "text/plain",
                )
                .unwrap();
            owner.restore_composer_text_at(catalog, caret, caret);
            id
        };
        owner.publish_selected_composer();
        assert_eq!(
            owner.view.get_chat_post_status().as_str(),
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
        let mut remotes = owner.remotes.borrow_mut();
        let catalog = remotes.selected_mut().expect("selected visit");
        let panes = catalog.panes.as_ref().expect("selected panes");
        let target = Target::new(&panes.session, &channel);
        let post = catalog.composer.begin(target).unwrap();
        assert_eq!(post.text.as_str(), "[File 1]");
        assert_eq!(post.attachments, vec![descriptor("focus.txt", 12)]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn password_visit_disables_attach_with_visible_explanation() {
        use super::super::ChannelPage;
        use crate::browser::reconnect::tests::{browser, workspace_visit};
        use bkpr_foreground_transport::UserIdentity;
        use bkpr_mobile_core::chat_reader::Channels;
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
        owner.view.set_chat_post_toast("Message sent".into());
        owner.publish_selected_composer();
        assert!(!owner.view.get_chat_can_attach());
        assert!(
            owner
                .view
                .get_chat_post_status()
                .contains("File attachments require a saved SSH key.")
        );
        assert_eq!(
            owner.view.get_chat_post_toast().as_str(),
            "Message sent",
            "the informational key hint must not clear an active toast"
        );
        owner.view.invoke_attach_chat();
        assert_eq!(launches.get(), 0);
    }
}
