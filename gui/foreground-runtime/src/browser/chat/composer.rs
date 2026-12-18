use super::{Catalog, PaneBrowser};
use crate::{EndpointRequest, browser::Page};
use bkpr_foreground_transport::{
    AttachmentDescriptor, ChannelAttachmentSpan, ChannelEntry, MAX_ATTACHMENTS, MAX_POST_BYTES,
    PaneCatalog, PostOutcome, new_post_key, post_channel,
};
use bkpr_mobile_preview::{DraftEdit, DraftFileRow};
use slint::{Model, ModelRc, SharedString, VecModel};
use std::{ops::Range, rc::Rc, sync::Arc};

// Refuse a new draft rather than evicting an existing unsent one.
const MAX_DRAFTS: usize = 32;
const DRAFT_CAPACITY: &str = "Too many drafts. Clear one before starting another.";
const POST_UNKNOWN: &str = "Delivery unconfirmed. Not retried. Check history before reposting.";
const PARTIAL_MARKER: &str = "Select the entire attachment marker to remove it.";
const AMBIGUOUS_MARKER: &str =
    "Could not locate this edit around the attachment. Select the text to edit.";

#[derive(Default)]
pub(in crate::browser) struct Composer {
    drafts: Vec<Draft>,
    next_upload: u64,
    draft_revision: u64,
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
    files: Vec<DraftAttachment>,
}

struct DraftAttachment {
    id: u64,
    row: DraftFileRow,
    range: Range<usize>,
    stage: Stage,
    removal: Option<Removal>,
}

enum Removal {
    Requested,
    Failed(String),
}

enum Stage {
    Uploading,
    Ready(AttachmentDescriptor),
}

/// The original upload's effect on the draft, if its marker still exists.
pub(in crate::browser) enum UploadCompletion {
    /// The upload no longer owns a draft marker.
    Stale,
    /// The marker now refers to the verified descriptor.
    Ready,
    /// The upload failed and the marker was removed at these prior byte offsets.
    Removed(Range<usize>),
}

/// A frozen draft ready for submission over the authenticated transport.
pub(in crate::browser) struct PostRequest {
    /// The exact submitted body, including attachment captions.
    pub text: SharedString,
    /// Files staged for this post.
    pub attachments: Vec<AttachmentDescriptor>,
    /// Exact ranges of the staged captions in the submitted body.
    pub attachment_spans: Vec<ChannelAttachmentSpan>,
}

#[derive(Clone, Copy, Default)]
struct Selection {
    anchor: i32,
    caret: i32,
}

impl Selection {
    fn range(self, text: &str) -> Option<Range<usize>> {
        let anchor = usize::try_from(self.anchor).ok()?;
        let caret = usize::try_from(self.caret).ok()?;
        (text.is_char_boundary(anchor) && text.is_char_boundary(caret))
            .then(|| anchor.min(caret)..anchor.max(caret))
    }

    fn remove(&mut self, range: &Range<usize>) {
        let translate = |offset: i32| {
            let offset = offset.max(0) as usize;
            (offset - offset.saturating_sub(range.start).min(range.len())) as i32
        };
        self.anchor = translate(self.anchor);
        self.caret = translate(self.caret);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkerEdit {
    KeepAt(usize),
    Remove,
    Partial,
}

enum Phase {
    Idle,
    Sending,
    Accepted,
    Rejected(String),
    Unknown,
}

impl Draft {
    fn new(target: Target<'_>, text: SharedString) -> Self {
        Self {
            session: target.session.to_owned(),
            daemon: target.daemon.to_owned(),
            instance: target.instance.to_owned(),
            workspace: target.workspace.to_owned(),
            channel: target.channel.to_owned(),
            text,
            phase: Phase::Idle,
            files: Vec::new(),
        }
    }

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
            Phase::Idle => self.uploading().map_or_else(SharedString::default, |file| {
                slint::format!("Uploading {}…", file.row.name)
            }),
            Phase::Sending => "Sending…".into(),
            Phase::Accepted => SharedString::default(),
            Phase::Rejected(error) => slint::format!("Not sent: {error}"),
            Phase::Unknown => POST_UNKNOWN.into(),
        }
    }

    fn uploading(&self) -> Option<&DraftAttachment> {
        self.files
            .iter()
            .find(|file| matches!(file.stage, Stage::Uploading))
    }

    fn renumber(&mut self, text: SharedString) {
        let mut changed = None;
        for (index, file) in self.files.iter().enumerate() {
            let at = file.range.end - 2;
            let number = &"12345678"[index..index + 1];
            if &text[at..at + 1] != number {
                changed
                    .get_or_insert_with(|| text.to_string())
                    .replace_range(at..at + 1, number);
            }
        }
        self.text = changed.map_or(text, SharedString::from);
    }

    fn remove_file(&mut self, index: usize) -> DraftAttachment {
        let file = self.files.remove(index);
        for later in &mut self.files {
            if later.range.start >= file.range.end {
                later.range.start -= file.range.len();
                later.range.end -= file.range.len();
            }
        }
        self.renumber(
            [&self.text[..file.range.start], &self.text[file.range.end..]]
                .concat()
                .into(),
        );
        file
    }
}

fn marker_edit(marker: &Range<usize>, replaced: Range<usize>, inserted: usize) -> MarkerEdit {
    if replaced.end <= marker.start {
        MarkerEdit::KeepAt(marker.start - replaced.len() + inserted)
    } else if replaced.start >= marker.end {
        MarkerEdit::KeepAt(marker.start)
    } else if replaced.start <= marker.start && replaced.end >= marker.end {
        MarkerEdit::Remove
    } else {
        MarkerEdit::Partial
    }
}

fn reconcile_marker(
    old: &str,
    new: &str,
    marker: &Range<usize>,
    before: Selection,
    after: Selection,
) -> Result<MarkerEdit, &'static str> {
    // A native splice ends at the new collapsed caret, with an unchanged suffix.
    // The old selection identifies its start, or the caret pins a simple
    // insertion/backspace/forward deletion.
    if let Some(before) = before.range(old)
        && let Some(after) = after.range(new).filter(Range::is_empty)
        && let Some(end) = old.len().checked_sub(new.len() - after.end)
        && old.get(end..) == Some(&new[after.end..])
    {
        let start = if before.is_empty() && end == before.end && after.end < before.start {
            after.end
        } else {
            before.start
        };
        let observed = if before.is_empty() {
            end == before.end || after.end == before.start
        } else {
            end == before.end
        };
        if observed && start <= end && start <= after.end && old.get(..start) == new.get(..start) {
            return Ok(marker_edit(marker, start..end, after.end - start));
        }
    }

    // Undo and input-method replacements need not originate at the prior
    // selection. Repeated text permits equally small splices; accept only if
    // all of them agree on what happened to the tracked marker.
    let prefix = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    let suffix = old
        .chars()
        .rev()
        .zip(new.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    let unchanged = (prefix + suffix).min(old.len().min(new.len()));
    let mut effect: Option<(MarkerEdit, Range<usize>)> = None;
    for start in unchanged.saturating_sub(suffix)..=prefix.min(unchanged) {
        let end = old.len() - (unchanged - start);
        let new_end = new.len() - (unchanged - start);
        if !old.is_char_boundary(start)
            || !old.is_char_boundary(end)
            || !new.is_char_boundary(new_end)
        {
            continue;
        }
        let candidate = marker_edit(marker, start..end, new_end - start);
        match &mut effect {
            Some((prior, edited)) if *prior == candidate => edited.end = new_end,
            Some(_) => return Err(AMBIGUOUS_MARKER),
            None => effect = Some((candidate, start..new_end)),
        }
    }
    let (effect, edited) = effect.ok_or(AMBIGUOUS_MARKER)?;
    // Without selection evidence, a matching caption inside the changed text
    // might be the original marker or a newly typed literal.
    if effect == MarkerEdit::Remove && new[edited].contains(&old[marker.clone()]) {
        return Err(AMBIGUOUS_MARKER);
    }
    Ok(effect)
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

    fn edit_at(
        &mut self,
        target: Target<'_>,
        text: SharedString,
        before: Selection,
        after: Selection,
    ) -> Result<Option<u64>, SharedString> {
        let index = self.index(target);
        if index.is_some_and(|index| !self.drafts[index].editable()) {
            return Ok(None);
        }
        if text.len() > MAX_POST_BYTES {
            return Err(slint::format!(
                "Draft exceeds {MAX_POST_BYTES} UTF-8 bytes."
            ));
        }
        let mut removed_upload = None;
        if let Some(index) = index {
            let draft = &mut self.drafts[index];
            if draft.text == text
                && before
                    .range(&draft.text)
                    .is_none_or(|range| range.is_empty())
            {
                return Ok(None);
            }
            if text.is_empty() {
                removed_upload = draft.uploading().map(|file| file.id);
                self.drafts.swap_remove(index);
            } else {
                // Check the whole splice before moving any markers. Ambiguity
                // for one file must not mutate another file in the same edit.
                let mut edits = [MarkerEdit::Remove; MAX_ATTACHMENTS];
                for (file, edit) in draft.files.iter().zip(&mut edits) {
                    *edit = reconcile_marker(&draft.text, &text, &file.range, before, after)?;
                    if *edit == MarkerEdit::Partial {
                        return Err(PARTIAL_MARKER.into());
                    }
                }
                let mut edits = edits.into_iter();
                draft
                    .files
                    .retain_mut(|file| match edits.next().expect("bounded draft files") {
                        MarkerEdit::KeepAt(start) => {
                            file.range = start..start + file.range.len();
                            true
                        }
                        MarkerEdit::Remove => {
                            if matches!(file.stage, Stage::Uploading) {
                                removed_upload = Some(file.id);
                            }
                            false
                        }
                        MarkerEdit::Partial => unreachable!("checked before editing"),
                    });
                draft.renumber(text);
                draft.phase = Phase::Idle;
            }
        } else if !text.is_empty() {
            self.make_room()?;
            self.drafts.push(Draft::new(target, text));
        } else {
            return Ok(None);
        }
        self.draft_revision += 1;
        Ok(removed_upload)
    }

    /// The visit's text generation, including edits that return a draft to empty.
    pub(in crate::browser) fn draft_revision(&self) -> u64 {
        self.draft_revision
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

    /// Insert a caption at a UTF-8 boundary and reserve its exact upload identity.
    /// Returns the upload ID and the caret after the caption, or a status message.
    pub(in crate::browser) fn begin_upload(
        &mut self,
        target: Target<'_>,
        label: String,
        caret: i32,
        mime: &str,
    ) -> Result<(u64, i32), SharedString> {
        if !self.can_upload(target) {
            return Err("The draft cannot accept an attachment right now.".into());
        }
        let index = self.index(target);
        let text = self.text(target).unwrap_or_default();
        let slot = 1 + index.map_or(0, |index| self.drafts[index].files.len());
        let kind = if mime
            .split_once('/')
            .is_some_and(|(kind, _)| kind.eq_ignore_ascii_case("image"))
        {
            "Image"
        } else {
            "File"
        };
        let marker = format!("[{kind} {slot}]");
        let caret = usize::try_from(caret)
            .ok()
            .filter(|&caret| text.is_char_boundary(caret))
            .ok_or_else(|| SharedString::from("Attachment not added: the draft cursor changed."))?;
        let end = caret + marker.len();
        if text.len() + marker.len() > MAX_POST_BYTES {
            return Err(slint::format!(
                "Attachment not added: the draft exceeds {MAX_POST_BYTES} UTF-8 bytes."
            ));
        }
        if let Some(index) = index
            && self.drafts[index]
                .files
                .iter()
                .any(|file| file.range.start < caret && caret < file.range.end)
        {
            return Err(PARTIAL_MARKER.into());
        }
        let text = [&text[..caret], &marker, &text[caret..]].concat().into();
        self.next_upload += 1;
        let id = self.next_upload;
        let index = if let Some(index) = index {
            index
        } else {
            self.make_room()?;
            self.drafts
                .push(Draft::new(target, SharedString::default()));
            self.drafts.len() - 1
        };
        let draft = &mut self.drafts[index];
        draft.phase = Phase::Idle;
        draft.text = text;
        for file in &mut draft.files {
            if caret <= file.range.start {
                file.range.start += marker.len();
                file.range.end += marker.len();
            }
        }
        draft.files.push(DraftAttachment {
            id,
            row: DraftFileRow {
                key: slint::format!("{}:{id}", target.instance),
                glyph: super::file_glyph(&label, mime),
                name: label.into(),
            },
            range: caret..end,
            stage: Stage::Uploading,
            removal: None,
        });
        self.draft_revision += 1;
        Ok((id, end as i32))
    }

    /// Admit a receipt only for the exact still-uploading caption.
    pub(in crate::browser) fn finish_upload(
        &mut self,
        target: Target<'_>,
        upload_id: u64,
        result: Result<AttachmentDescriptor, String>,
    ) -> UploadCompletion {
        let Some((index, slot)) = self.index(target).and_then(|index| {
            let slot = self.drafts[index]
                .files
                .iter()
                .position(|file| file.id == upload_id && matches!(file.stage, Stage::Uploading))?;
            Some((index, slot))
        }) else {
            return UploadCompletion::Stale;
        };
        match result {
            Ok(descriptor) => {
                self.drafts[index].files[slot].stage = Stage::Ready(descriptor);
                UploadCompletion::Ready
            }
            Err(_) => UploadCompletion::Removed(self.remove_file(index, slot).0.range),
        }
    }

    /// Mark a failed upload for removal after the visible native editor settles.
    pub(in crate::browser) fn defer_upload_failure(
        &mut self,
        target: Target<'_>,
        upload: u64,
        error: String,
    ) {
        if let Some(index) = self.index(target)
            && let Some(file) = self.drafts[index]
                .files
                .iter_mut()
                .find(|file| file.id == upload && matches!(file.stage, Stage::Uploading))
        {
            file.removal = Some(Removal::Failed(error));
        }
    }

    /// Remove cancelled upload markers, returning the selected draft's old range.
    /// The visible draft can defer its removal until native input settles.
    pub(in crate::browser) fn cancel_uploading(
        &mut self,
        selected: Option<Target<'_>>,
        defer_selected: bool,
    ) -> Option<Range<usize>> {
        let mut selected_range = None;
        let mut index = 0;
        while index < self.drafts.len() {
            let draft = &self.drafts[index];
            if let Some(slot) = draft
                .files
                .iter()
                .position(|file| matches!(file.stage, Stage::Uploading))
            {
                let is_selected = Some(draft.target()) == selected;
                if is_selected && defer_selected {
                    self.drafts[index].files[slot]
                        .removal
                        .get_or_insert(Removal::Requested);
                    index += 1;
                    continue;
                }
                let (file, pruned) = self.remove_file(index, slot);
                if is_selected {
                    selected_range = Some(file.range);
                }
                if pruned {
                    continue;
                }
            }
            index += 1;
        }
        selected_range
    }

    fn remove_file(&mut self, index: usize, slot: usize) -> (DraftAttachment, bool) {
        let draft = &mut self.drafts[index];
        let file = draft.remove_file(slot);
        let pruned = draft.text.is_empty();
        if pruned {
            self.drafts.swap_remove(index);
        }
        self.draft_revision += 1;
        (file, pruned)
    }

    fn request_removal(&mut self, target: Target<'_>, key: &str) {
        if let Some(index) = self.index(target) {
            let draft = &mut self.drafts[index];
            if draft.editable()
                && let Some(file) = draft.files.iter_mut().find(|file| file.row.key == key)
            {
                file.removal.get_or_insert(Removal::Requested);
            }
        }
    }

    fn apply_removals(
        &mut self,
        target: Target<'_>,
        selection: &mut Selection,
    ) -> Option<(Option<u64>, Option<String>)> {
        let index = self.index(target)?;
        let mut outcome = None;
        while let Some(slot) = self.drafts[index]
            .files
            .iter()
            .position(|file| file.removal.is_some())
        {
            let (file, pruned) = self.remove_file(index, slot);
            selection.remove(&file.range);
            let (cancel, error) = outcome.get_or_insert((None, None));
            match file.removal.expect("pending removal") {
                Removal::Requested if matches!(file.stage, Stage::Uploading) => {
                    *cancel = Some(file.id);
                }
                Removal::Failed(reason) => *error = Some(reason),
                Removal::Requested => {}
            }
            if pruned {
                break;
            }
        }
        outcome
    }

    fn text(&self, target: Target<'_>) -> Option<SharedString> {
        self.index(target)
            .map(|index| self.drafts[index].text.clone())
    }

    pub(in crate::browser) fn can_upload(&self, target: Target<'_>) -> bool {
        self.pending().is_none()
            && match self.index(target) {
                Some(index) => {
                    let draft = &self.drafts[index];
                    draft.editable()
                        && draft.files.len() < MAX_ATTACHMENTS
                        && draft.uploading().is_none()
                }
                None => self.has_room(),
            }
    }

    /// Whether this exact upload still owns the draft's marker.
    pub(in crate::browser) fn is_uploading(&self, target: Target<'_>, upload_id: u64) -> bool {
        self.index(target)
            .and_then(|index| self.drafts[index].uploading())
            .is_some_and(|file| file.id == upload_id)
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
        if draft.uploading().is_some() || (draft.files.is_empty() && draft.text.trim().is_empty()) {
            return None;
        }
        let mut attachments = Vec::with_capacity(draft.files.len());
        let mut attachment_spans = Vec::with_capacity(draft.files.len());
        for file in &draft.files {
            let Stage::Ready(descriptor) = &file.stage else {
                unreachable!("no upload pending")
            };
            attachments.push(descriptor.clone());
            attachment_spans.push(ChannelAttachmentSpan {
                start: file.range.start as u32,
                end: file.range.end as u32,
                attachment_id: descriptor.id.clone(),
            });
        }
        attachment_spans.sort_unstable_by_key(|span| span.start);
        draft.phase = Phase::Sending;
        Some(PostRequest {
            text: draft.text.clone(),
            attachments,
            attachment_spans,
        })
    }

    fn finish(&mut self, phase: Phase) {
        let Some(index) = self.pending() else { return };
        let draft = &mut self.drafts[index];
        if matches!(phase, Phase::Accepted) {
            draft.text = SharedString::default();
            draft.files.clear();
            self.draft_revision += 1;
        }
        draft.phase = phase;
    }

    fn discard_unknown(&mut self, target: Target<'_>) {
        if let Some(index) = self.index(target)
            && matches!(self.drafts[index].phase, Phase::Unknown)
        {
            self.drafts.swap_remove(index);
            self.draft_revision += 1;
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
                    text,
                    Selection {
                        anchor: old_anchor,
                        caret: old_caret,
                    },
                    Selection {
                        anchor: new_anchor,
                        caret: new_caret,
                    },
                );
                let text = catalog.composer.text(target).unwrap_or_default();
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
                    owner.set_post_status(notice);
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
        let draft = target
            .and_then(|target| catalog.composer.index(target))
            .map(|index| &catalog.composer.drafts[index]);
        let password_visit = catalog.endpoint.identity.uses_visit_password();
        let pick_pending = self.attachment_pick_pending();
        let mut status = draft.map(Draft::status).unwrap_or_default();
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
        let files = draft.map_or(&[][..], |draft| draft.files.as_slice());
        let shown = self.view.get_chat_draft_files();
        if shown.row_count() != files.len()
            || shown.iter().zip(files).any(|(row, file)| row != file.row)
        {
            self.view.set_chat_draft_files(ModelRc::new(VecModel::from(
                files
                    .iter()
                    .map(|file| file.row.clone())
                    .collect::<Vec<_>>(),
            )));
        }
        let uploading = draft.and_then(Draft::uploading).is_some();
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
            if clear_selected {
                self.show_post_toast("Message sent".into());
            }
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
                self.set_post_status(slint::format!("Not sent: {error}"));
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

    impl Composer {
        fn edit(&mut self, target: Target<'_>, text: SharedString) -> Result<(), SharedString> {
            self.edit_at(target, text, Selection::default(), Selection::default())
                .map(|_| ())
        }
    }

    fn selection(anchor: i32, caret: i32) -> Selection {
        Selection { anchor, caret }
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
            let target = Target::new(&panes, &channel);
            let composer = &mut catalog.composer;
            composer.edit(target, "hello".into()).unwrap();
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

        let accepted = |text: &str| PostOutcome::Accepted(MessageEntry {
            author: "User".into(),
            text: text.into(),
            sequence: 1,
            presentation: Default::default(),
            attachments: Vec::new(),
            attachment_spans: Vec::new(),
        });
        let queue = |owner: &crate::browser::PaneBrowser, text: &str| {
            let mut remotes = owner.remotes.borrow_mut();
            let catalog = remotes.get_mut(&host).unwrap();
            let panes = catalog.panes.clone().expect("selected panes");
            let channel = catalog.chat.selected.clone().expect("selected channel");
            let target = Target::new(&panes, &channel);
            catalog.composer.edit(target, text.into()).unwrap();
            assert!(catalog.composer.begin(target).is_some());
        };

        // A persistent rejection replaces and clears any active success toast.
        queue(&owner, "again");
        owner.complete_post(&host, &endpoint, accepted("again"));
        assert_eq!(owner.view.get_chat_post_toast().as_str(), "Message sent");
        queue(&owner, "fails");
        owner.complete_post(
            &host,
            &endpoint,
            PostOutcome::Rejected("busy".into()),
        );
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
                    attachment_spans: Vec::new(),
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
        assert!(
            composer
                .begin_upload(desk, "notes.txt".into(), 0, "text/plain")
                .is_err()
        );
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
    fn attachment_posts_only_its_committed_utf8_span_and_clears_on_receipt() {
        let mut composer = Composer::default();
        let desk = target("desk");
        composer.edit(desk, "猫 / end".into()).unwrap();
        assert!(
            composer
                .begin_upload(desk, "picture.png".into(), 1, "image/png")
                .is_err()
        );
        let (upload, caret) = composer
            .begin_upload(desk, "picture.png".into(), 3, "image/png")
            .unwrap();
        assert_eq!(composer.text(desk).as_deref(), Some("猫[Image 1] / end"));
        assert_eq!(caret, 12);
        assert!(composer.begin(desk).is_none());
        composer
            .edit_at(
                desk,
                "é猫[Image 1] / end!".into(),
                selection(-1, -1),
                selection(-1, -1),
            )
            .unwrap_err();
        composer
            .edit_at(
                desk,
                "é猫[Image 1] / end".into(),
                selection(0, 0),
                selection(2, 2),
            )
            .unwrap();
        composer
            .edit_at(
                desk,
                "é猫[Image 1] / end!".into(),
                selection(20, 20),
                selection(21, 21),
            )
            .unwrap();
        let file = descriptor("picture.png", 12);
        assert!(matches!(
            composer.finish_upload(desk, upload, Ok(file.clone())),
            UploadCompletion::Ready
        ));
        let post = composer.begin(desk).expect("post with image");
        assert_eq!(post.text.as_str(), "é猫[Image 1] / end!");
        assert_eq!(post.attachments, vec![file.clone()]);
        assert_eq!(
            post.attachment_spans,
            vec![ChannelAttachmentSpan {
                start: 5,
                end: 14,
                attachment_id: file.id,
            }]
        );
        composer.finish(Phase::Rejected("retry".into()));
        assert_eq!(
            composer.begin(desk).unwrap().attachment_spans,
            post.attachment_spans
        );
        composer.finish(Phase::Accepted);
        assert_eq!(composer.text(desk).as_deref(), Some(""));
        assert!(composer.begin(desk).is_none());
    }

    #[test]
    fn repeated_literals_never_retarget_or_remove_the_staged_marker_without_evidence() {
        let mut composer = Composer::default();
        let desk = target("desk");
        composer.edit(desk, "[File 1]".into()).unwrap();
        let (upload, _) = composer
            .begin_upload(desk, "notes.txt".into(), 8, "text/plain")
            .unwrap();
        let unknown = selection(-1, -1);
        assert_eq!(
            composer
                .edit_at(desk, "[File 1]".into(), unknown, unknown)
                .unwrap_err()
                .as_str(),
            AMBIGUOUS_MARKER,
        );
        assert_eq!(
            composer
                .edit_at(
                    desk,
                    "[File 1][File ]".into(),
                    selection(15, 15),
                    selection(14, 14)
                )
                .unwrap_err()
                .as_str(),
            PARTIAL_MARKER,
        );
        assert_eq!(
            composer
                .edit_at(desk, "[File 1]".into(), selection(8, 0), selection(0, 0))
                .unwrap(),
            None,
        );
        let file = descriptor("notes.txt", 12);
        assert!(matches!(
            composer.finish_upload(desk, upload, Ok(file.clone())),
            UploadCompletion::Ready
        ));
        let post = composer.begin(desk).unwrap();
        assert_eq!(
            post.attachment_spans,
            vec![ChannelAttachmentSpan {
                start: 0,
                end: 8,
                attachment_id: file.id,
            }]
        );
    }

    #[test]
    fn byte_identical_replacement_detaches_only_a_selected_real_marker() {
        let mut composer = Composer::default();
        let desk = target("desk");
        composer.edit(desk, "猫 / [File 1]".into()).unwrap();
        let (id, _) = composer
            .begin_upload(desk, "notes.txt".into(), 3, "text/plain")
            .unwrap();
        let descriptor = descriptor("notes.txt", 12);
        assert!(matches!(
            composer.finish_upload(desk, id, Ok(descriptor)),
            UploadCompletion::Ready
        ));
        let body = composer.text(desk).unwrap();
        let literal = body.rfind("[File 1]").unwrap() as i32;
        let end = body.len() as i32;
        composer
            .edit_at(
                desk,
                body.clone(),
                selection(literal, end),
                selection(end, end),
            )
            .unwrap();
        assert_eq!(
            composer.index(desk).map(|i| composer.drafts[i].files.len()),
            Some(1)
        );
        composer
            .edit_at(desk, body.clone(), selection(3, 11), selection(11, 11))
            .unwrap();
        let post = composer.begin(desk).unwrap();
        assert_eq!(post.text, body);
        assert!(post.attachments.is_empty());
    }

    #[test]
    fn empty_native_replacement_retires_marker_even_without_caret_evidence() {
        let mut composer = Composer::default();
        let desk = target("desk");
        let (id, _) = composer
            .begin_upload(desk, "notes.txt".into(), 0, "text/plain")
            .unwrap();
        let unknown = selection(-1, -1);
        assert_eq!(
            composer.edit_at(desk, "".into(), unknown, unknown).unwrap(),
            Some(id)
        );
        assert!(matches!(
            composer.finish_upload(desk, id, Ok(descriptor("notes.txt", 12))),
            UploadCompletion::Stale
        ));
        assert!(composer.begin(desk).is_none());
    }

    #[test]
    fn removing_one_file_preserves_other_slot_identity_and_exact_numbering() {
        let mut composer = Composer::default();
        let desk = target("desk");
        composer.edit(desk, "猫 [File 1]".into()).unwrap();
        let (pdf, _) = composer
            .begin_upload(desk, "notes.pdf".into(), 3, "application/pdf")
            .unwrap();
        let first = descriptor("notes.pdf", 12);
        composer.finish_upload(desk, pdf, Ok(first.clone()));
        let (image, _) = composer
            .begin_upload(desk, "photo.png".into(), 0, "image/png")
            .unwrap();
        let second = descriptor("photo.png", 13);
        composer.finish_upload(desk, image, Ok(second.clone()));
        let post = composer.begin(desk).unwrap();
        assert_eq!(post.text.as_str(), "[Image 2]猫[File 1] [File 1]");
        assert_eq!(post.attachments, [first, second.clone()]);
        assert_eq!(post.attachment_spans[0].attachment_id, second.id);
        composer.finish(Phase::Rejected("retry".into()));

        let first_key = format!("instance:{pdf}");
        let second_key = format!("instance:{image}");
        composer.request_removal(desk, &first_key);
        composer.apply_removals(desk, &mut Selection::default());
        composer.request_removal(desk, &first_key);
        let index = composer.index(desk).unwrap();
        assert_eq!(composer.drafts[index].files[0].row.key, second_key.as_str());
        let post = composer.begin(desk).unwrap();
        assert_eq!(post.text.as_str(), "[Image 1]猫 [File 1]");
        assert_eq!(post.attachments.as_slice(), std::slice::from_ref(&second));
        assert_eq!(
            post.attachment_spans,
            [ChannelAttachmentSpan {
                start: 0,
                end: 9,
                attachment_id: second.id
            }]
        );
        composer.finish(Phase::Unknown);
        composer.request_removal(desk, &second_key);
        assert!(
            composer
                .apply_removals(desk, &mut Selection::default())
                .is_none()
        );
        assert_eq!(
            composer.text(desk).unwrap().as_str(),
            "[Image 1]猫 [File 1]"
        );
    }

    #[test]
    fn native_replacement_settles_before_manual_or_failed_upload_removal() {
        for failure in [false, true] {
            let mut composer = Composer::default();
            let desk = target("desk");
            composer.edit(desk, "漢字 hello".into()).unwrap();
            let (survivor, next) = composer
                .begin_upload(desk, "kept.txt".into(), 7, "text/plain")
                .unwrap();
            let kept = descriptor("kept.txt", 18);
            composer.finish_upload(desk, survivor, Ok(kept.clone()));
            let (removed, start) = composer
                .begin_upload(desk, "gone.txt".into(), next, "text/plain")
                .unwrap();
            if failure {
                composer.defer_upload_failure(desk, removed, "disconnected".into());
            } else {
                composer.finish_upload(desk, removed, Ok(descriptor("gone.txt", 20)));
                composer.request_removal(desk, &format!("instance:{removed}"));
            }
            assert_eq!(
                composer.text(desk).unwrap().as_str(),
                "漢字 [File 1][File 2]hello"
            );
            assert!(
                composer
                    .apply_removals(target("other"), &mut Selection::default())
                    .is_none()
            );
            let mut after = selection(start + 9, start + 9);
            composer
                .edit_at(
                    desk,
                    "漢字 [File 1][File 2]candidate".into(),
                    selection(start, start + 5),
                    after,
                )
                .unwrap();
            let (_, error) = composer.apply_removals(desk, &mut after).unwrap();
            assert_eq!(error.as_deref(), failure.then_some("disconnected"));
            let post = composer.begin(desk).unwrap();
            assert_eq!(post.text.as_str(), "漢字 [File 1]candidate");
            assert_eq!(after.range(&post.text), Some(24..24));
            assert_eq!(post.attachments.as_slice(), std::slice::from_ref(&kept));
            assert_eq!(
                post.attachment_spans,
                [ChannelAttachmentSpan {
                    start: 7,
                    end: 15,
                    attachment_id: kept.id
                }]
            );
        }
    }

    #[test]
    fn composer_admits_every_protocol_slot_and_refuses_the_next() {
        let mut composer = Composer::default();
        let desk = target("desk");
        for slot in 1..=MAX_ATTACHMENTS {
            let name = format!("file-{slot}.txt");
            let (id, _) = composer
                .begin_upload(desk, name.clone(), 0, "text/plain")
                .unwrap();
            assert!(matches!(
                composer.finish_upload(desk, id, Ok(descriptor(&name, slot as u32))),
                UploadCompletion::Ready
            ));
        }
        assert!(
            composer
                .begin_upload(desk, "extra.txt".into(), 0, "text/plain")
                .is_err()
        );
        let post = composer.begin(desk).unwrap();
        assert!(post.text.starts_with("[File 8][File 7]"));
        let ids = post
            .attachments
            .into_iter()
            .map(|file| file.id)
            .collect::<Vec<_>>();
        ChannelAttachmentSpan::validate_all(
            &post.attachment_spans,
            &post.text,
            &ids,
            std::iter::empty(),
        )
        .unwrap();
    }

    #[test]
    fn exact_marker_deletion_retires_upload_and_frees_the_draft_slot() {
        let mut composer = Composer::default();
        let desk = target("desk");
        for index in 1..MAX_DRAFTS {
            composer
                .edit(target(&index.to_string()), "draft".into())
                .unwrap();
        }
        let (upload, _) = composer
            .begin_upload(desk, "old.txt".into(), 0, "text/plain")
            .unwrap();
        assert_eq!(
            composer
                .edit_at(desk, "".into(), selection(0, 8), selection(0, 0))
                .unwrap(),
            Some(upload)
        );
        composer.edit(target("extra"), "can fit".into()).unwrap();
        composer.edit(target("extra"), "".into()).unwrap();
        let (replacement, _) = composer
            .begin_upload(desk, "new.txt".into(), 0, "text/plain")
            .unwrap();
        assert!(matches!(
            composer.finish_upload(desk, upload, Ok(descriptor("old.txt", 12))),
            UploadCompletion::Stale
        ));
        assert!(composer.is_uploading(desk, replacement));
        assert!(matches!(
            composer.finish_upload(desk, replacement, Ok(descriptor("new.txt", 13))),
            UploadCompletion::Ready
        ));
        assert_eq!(
            composer.begin(desk).unwrap().attachments,
            vec![descriptor("new.txt", 13)]
        );
    }

    #[test]
    fn upload_failure_and_cancellation_remove_only_the_tracked_marker() {
        let mut composer = Composer::default();
        let desk = target("desk");
        let (upload, _) = composer
            .begin_upload(desk, "notes.txt".into(), 0, "text/plain")
            .unwrap();
        assert!(matches!(
            composer.finish_upload(desk, upload, Err("denied".into())),
            UploadCompletion::Removed(range) if range == (0..8)
        ));
        assert!(composer.text(desk).is_none());
        composer.edit(desk, "h[File 1]ello".into()).unwrap();
        composer
            .begin_upload(desk, "notes.txt".into(), 1, "text/plain")
            .unwrap();
        assert_eq!(composer.cancel_uploading(Some(desk), false), Some(1..9));
        let post = composer.begin(desk).unwrap();
        assert_eq!(post.text.as_str(), "h[File 1]ello");
        assert!(post.attachment_spans.is_empty());
        assert!(
            composer
                .begin_upload(target("team"), "blocked.txt".into(), 0, "text/plain")
                .is_err()
        );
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
            let (id, caret) = catalog
                .composer
                .begin_upload(
                    Target::new(&panes, &channel),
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
        let target = Target::new(panes, &channel);
        let post = catalog.composer.begin(target).unwrap();
        assert_eq!(post.text.as_str(), "[File 1]");
        assert_eq!(post.attachments, vec![descriptor("focus.txt", 12)]);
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
