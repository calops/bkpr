//! Channel drafts: text, staged files and their markers, and exactly-once submission.
//!
//! Every edit goes through [`Composer::edit_at`], so an attachment marker in the text stays bound
//! to its upload however the native editor or input method changed the text around it.

use crate::chat_history::file_glyph;
use bkpr_foreground_transport::{
    AttachmentDescriptor, ChannelAttachmentSpan, ChannelEntry, MAX_ATTACHMENTS, MAX_POST_BYTES,
    PaneCatalog, SessionInfo,
};
use std::ops::Range;

// Refuse a new draft rather than evicting an existing unsent one.
const MAX_DRAFTS: usize = 32;
const DRAFT_CAPACITY: &str = "Too many drafts. Clear one before starting another.";
/// Status of a post whose delivery could not be confirmed.
pub const POST_UNKNOWN: &str = "Delivery unconfirmed. Not retried. Check history before reposting.";
const PARTIAL_MARKER: &str = "Select the entire attachment marker to remove it.";
const AMBIGUOUS_MARKER: &str =
    "Could not locate this edit around the attachment. Select the text to edit.";

/// Unsent drafts of every channel, with their staged files.
#[derive(Default)]
pub struct Composer {
    drafts: Vec<Draft>,
    next_upload: u64,
    draft_revision: u64,
}

/// The exact channel and session runtime a draft belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Target<'a> {
    /// Session ID.
    pub session: &'a str,
    /// Daemon ID.
    pub daemon: &'a str,
    /// Session runtime instance.
    pub instance: &'a str,
    /// Workspace ID.
    pub workspace: &'a str,
    /// Channel ID.
    pub channel: &'a str,
}

impl<'a> Target<'a> {
    /// The target of `channel` in this session runtime.
    pub fn new(session: &'a SessionInfo, channel: &'a ChannelEntry) -> Self {
        Self {
            session: &session.session_id,
            daemon: &session.daemon_id,
            instance: &session.session_instance_id,
            workspace: &channel.workspace_id,
            channel: channel.id.as_ref(),
        }
    }
}

/// One channel's unsent text and files.
pub struct Draft {
    session: String,
    daemon: String,
    instance: String,
    workspace: String,
    channel: String,
    /// Editor text, attachment markers included.
    pub text: String,
    /// Delivery state.
    pub phase: Phase,
    files: Vec<DraftAttachment>,
}

/// A staged file as the composer lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftFile {
    /// Stable identity for removal.
    pub key: String,
    /// Display name.
    pub name: String,
    /// File-type glyph from the Nerd Font.
    pub glyph: String,
}

struct DraftAttachment {
    id: u64,
    row: DraftFile,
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
pub enum UploadCompletion {
    /// The upload no longer owns a draft marker.
    Stale,
    /// The marker now refers to the verified descriptor.
    Ready,
    /// The upload failed and the marker was removed at these prior byte offsets.
    Removed(Range<usize>),
}

/// A frozen draft ready for submission over the authenticated transport.
pub struct PostRequest {
    /// The exact submitted body, including attachment captions.
    pub text: String,
    /// Files staged for this post.
    pub attachments: Vec<AttachmentDescriptor>,
    /// Exact ranges of the staged captions in the submitted body.
    pub attachment_spans: Vec<ChannelAttachmentSpan>,
}

/// Editor selection as UTF-8 offsets; negative when unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// Fixed end.
    pub anchor: i32,
    /// Moving end.
    pub caret: i32,
}

impl Selection {
    fn range(self, text: &str) -> Option<Range<usize>> {
        let anchor = usize::try_from(self.anchor).ok()?;
        let caret = usize::try_from(self.caret).ok()?;
        (text.is_char_boundary(anchor) && text.is_char_boundary(caret))
            .then(|| anchor.min(caret)..anchor.max(caret))
    }

    /// Follow the removal of `range` from the text.
    pub fn remove(&mut self, range: &Range<usize>) {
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

/// Delivery state of a draft.
pub enum Phase {
    /// Not submitted.
    Idle,
    /// Submitted; the outcome is pending.
    Sending,
    /// Accepted; the draft is empty.
    Accepted,
    /// Refused with this reason; the draft can be sent again.
    Rejected(String),
    /// Possibly delivered: never resubmitted, only discarded.
    Unknown,
}

impl Draft {
    fn new(target: Target<'_>, text: String) -> Self {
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

    /// The channel this draft belongs to.
    pub fn target(&self) -> Target<'_> {
        Target {
            session: &self.session,
            daemon: &self.daemon,
            instance: &self.instance,
            workspace: &self.workspace,
            channel: &self.channel,
        }
    }

    /// Whether the text may change.
    pub fn editable(&self) -> bool {
        !matches!(self.phase, Phase::Sending | Phase::Unknown)
    }

    /// What the composer reports about this draft, or empty.
    pub fn status(&self) -> String {
        match &self.phase {
            Phase::Idle => self
                .uploading()
                .map_or_else(String::new, |file| format!("Uploading {}…", file.row.name)),
            Phase::Sending => "Sending…".into(),
            Phase::Accepted => String::new(),
            Phase::Rejected(error) => format!("Not sent: {error}"),
            Phase::Unknown => POST_UNKNOWN.into(),
        }
    }

    /// Staged files in attachment order.
    pub fn files(&self) -> impl ExactSizeIterator<Item = &DraftFile> {
        self.files.iter().map(|file| &file.row)
    }

    /// Whether a file is still uploading.
    pub fn is_uploading(&self) -> bool {
        self.uploading().is_some()
    }

    fn uploading(&self) -> Option<&DraftAttachment> {
        self.files
            .iter()
            .find(|file| matches!(file.stage, Stage::Uploading))
    }

    fn renumber(&mut self, text: String) {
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
        self.text = changed.unwrap_or(text);
    }

    fn remove_file(&mut self, index: usize) -> DraftAttachment {
        let file = self.files.remove(index);
        for later in &mut self.files {
            if later.range.start >= file.range.end {
                later.range.start -= file.range.len();
                later.range.end -= file.range.len();
            }
        }
        self.renumber([&self.text[..file.range.start], &self.text[file.range.end..]].concat());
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

    /// The draft of a channel.
    pub fn draft(&self, target: Target<'_>) -> Option<&Draft> {
        self.index(target).map(|index| &self.drafts[index])
    }

    /// The draft being sent.
    pub fn sending(&self) -> Option<&Draft> {
        self.pending().map(|index| &self.drafts[index])
    }

    /// Remove the draft being sent, after the channel refused posts.
    pub fn take_sending(&mut self) -> Option<Draft> {
        self.pending().map(|index| self.drafts.swap_remove(index))
    }

    /// Whether a post was submitted without a confirmed outcome.
    pub fn delivery_uncertain(&self) -> bool {
        self.drafts
            .iter()
            .any(|draft| matches!(draft.phase, Phase::Sending | Phase::Unknown))
    }

    fn pending(&self) -> Option<usize> {
        self.drafts
            .iter()
            .position(|draft| matches!(draft.phase, Phase::Sending))
    }

    /// Apply an editor change, keeping each attachment marker whole.
    ///
    /// Returns the upload the edit cancelled. An edit that would split a marker or move it
    /// ambiguously is refused with a message.
    pub fn edit_at(
        &mut self,
        target: Target<'_>,
        text: String,
        before: Selection,
        after: Selection,
    ) -> Result<Option<u64>, String> {
        let index = self.index(target);
        if index.is_some_and(|index| !self.drafts[index].editable()) {
            return Ok(None);
        }
        if text.len() > MAX_POST_BYTES {
            return Err(format!("Draft exceeds {MAX_POST_BYTES} UTF-8 bytes."));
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
    pub fn draft_revision(&self) -> u64 {
        self.draft_revision
    }

    fn has_room(&self) -> bool {
        self.drafts.len() < MAX_DRAFTS
            || self
                .drafts
                .iter()
                .any(|draft| matches!(draft.phase, Phase::Accepted))
    }

    fn make_room(&mut self) -> Result<(), String> {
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
    pub fn begin_upload(
        &mut self,
        target: Target<'_>,
        label: String,
        caret: i32,
        mime: &str,
    ) -> Result<(u64, i32), String> {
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
            .ok_or_else(|| String::from("Attachment not added: the draft cursor changed."))?;
        let end = caret + marker.len();
        if text.len() + marker.len() > MAX_POST_BYTES {
            return Err(format!(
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
        let text = [&text[..caret], &marker, &text[caret..]].concat();
        self.next_upload += 1;
        let id = self.next_upload;
        let index = if let Some(index) = index {
            index
        } else {
            self.make_room()?;
            self.drafts.push(Draft::new(target, String::new()));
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
            row: DraftFile {
                key: format!("{}:{id}", target.instance),
                glyph: file_glyph(&label, mime),
                name: label,
            },
            range: caret..end,
            stage: Stage::Uploading,
            removal: None,
        });
        self.draft_revision += 1;
        Ok((id, end as i32))
    }

    /// Admit a receipt only for the exact still-uploading caption.
    pub fn finish_upload(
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
    pub fn defer_upload_failure(&mut self, target: Target<'_>, upload: u64, error: String) {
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
    pub fn cancel_uploading(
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

    /// Ask to remove a file; [`Composer::apply_removals`] does it once native input settles.
    pub fn request_removal(&mut self, target: Target<'_>, key: &str) {
        if let Some(index) = self.index(target) {
            let draft = &mut self.drafts[index];
            if draft.editable()
                && let Some(file) = draft.files.iter_mut().find(|file| file.row.key == key)
            {
                file.removal.get_or_insert(Removal::Requested);
            }
        }
    }

    /// Remove files with a pending removal, moving `selection` with the text.
    ///
    /// Returns the cancelled upload and the failure to report when anything was removed.
    pub fn apply_removals(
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

    /// The draft text, if there is a draft.
    pub fn text(&self, target: Target<'_>) -> Option<&str> {
        self.draft(target).map(|draft| draft.text.as_str())
    }

    /// Whether another file can be staged.
    pub fn can_upload(&self, target: Target<'_>) -> bool {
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
    pub fn is_uploading(&self, target: Target<'_>, upload_id: u64) -> bool {
        self.index(target)
            .and_then(|index| self.drafts[index].uploading())
            .is_some_and(|file| file.id == upload_id)
    }

    /// Freeze the draft for submission, unless nothing can be sent.
    pub fn begin(&mut self, target: Target<'_>) -> Option<PostRequest> {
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

    /// Settle the pending submission.
    pub fn finish(&mut self, phase: Phase) {
        let Some(index) = self.pending() else { return };
        let draft = &mut self.drafts[index];
        if matches!(phase, Phase::Accepted) {
            draft.text = String::new();
            draft.files.clear();
            self.draft_revision += 1;
        }
        draft.phase = phase;
    }

    /// Drop a draft whose delivery is unconfirmed.
    pub fn discard_unknown(&mut self, target: Target<'_>) {
        if let Some(index) = self.index(target)
            && matches!(self.drafts[index].phase, Phase::Unknown)
        {
            self.drafts.swap_remove(index);
            self.draft_revision += 1;
        }
    }

    /// Drop the draft of a closed channel. Returns whether it was being sent.
    pub fn close(&mut self, session: &SessionInfo, channel: &ChannelEntry) -> bool {
        self.index(Target::new(session, channel))
            .is_some_and(|index| matches!(self.drafts.swap_remove(index).phase, Phase::Sending))
    }

    /// Drop drafts of workspaces that left this session.
    pub fn reconcile_workspaces(&mut self, panes: &PaneCatalog) {
        self.drafts.retain(|draft| {
            draft.session != panes.session.session_id
                || (draft.instance == panes.session.session_instance_id
                    && panes
                        .workspaces
                        .iter()
                        .any(|workspace| workspace.workspace_id == draft.workspace))
        });
    }

    /// Drop drafts of sessions that are no longer current.
    pub fn reconcile_sessions(&mut self, current: impl Fn(&str, &str) -> bool) {
        self.drafts
            .retain(|draft| current(&draft.session, &draft.daemon));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Composer {
        fn edit(&mut self, target: Target<'_>, text: String) -> Result<(), String> {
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
        assert!(composer.edit(desk, format!("{exact}é")).is_err());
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
        assert_eq!(composer.text(desk), Some("猫[Image 1] / end"));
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
        assert_eq!(composer.text(desk), Some(""));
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
        let body = composer.text(desk).unwrap().to_owned();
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
        assert_eq!(composer.text(desk).unwrap(), "[Image 1]猫 [File 1]");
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
            assert_eq!(composer.text(desk).unwrap(), "漢字 [File 1][File 2]hello");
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
}
