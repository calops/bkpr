//! Channel drafts: text, staged files and their markers, and exactly-once submission.
//!
//! Every edit goes through [`Composer::edit_at`], so an attachment marker in the text stays bound
//! to its upload however the native editor or input method changed the text around it.

use crate::chat_history::file_glyph;
use crate::chat_questions::Forms;
use bkpr_foreground_transport::{
    AttachmentDescriptor, ChannelAttachmentSpan, ChannelEntry, ChannelMentionSpan,
    ChannelRosterEntry, MAX_ATTACHMENTS, MAX_MENTIONS, MAX_POST_BYTES, PaneCatalog, PostMentions,
    SessionInfo,
};
use bkpr_protocol::channels::{Participant, ParticipantKind};
use std::ops::Range;

// Refuse a new draft rather than evicting an existing unsent one.
const MAX_DRAFTS: usize = 32;
const DRAFT_CAPACITY: &str = "Too many drafts. Clear one before starting another.";
/// Status of a post whose delivery could not be confirmed.
pub const POST_UNKNOWN: &str = "Delivery unconfirmed. Not retried. Check history before reposting.";
const PARTIAL_MARKER: &str = "Select the entire attachment marker to remove it.";
const QUOTED_MENTION: &str =
    "A mention is now in code, a quote or a link. Move or remove it before sending.";
const REBOUND_MENTION: &str =
    "A mentioned agent restarted. Remove their mentions and pick them again.";
const AMBIGUOUS_MARKER: &str =
    "Could not locate this edit around the attachment. Select the text to edit.";

/// Unsent drafts of every channel, with their staged files, and the answers to its forms.
#[derive(Default)]
pub struct Composer {
    /// Unsent answers, which end with the drafts of their channel, workspace or session.
    pub forms: Forms,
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

/// A [`Target`] of its own, for what outlives the selection.
pub(crate) struct Scope {
    session: String,
    daemon: String,
    instance: String,
    workspace: String,
    channel: String,
}

impl From<Target<'_>> for Scope {
    fn from(target: Target<'_>) -> Self {
        Self {
            session: target.session.to_owned(),
            daemon: target.daemon.to_owned(),
            instance: target.instance.to_owned(),
            workspace: target.workspace.to_owned(),
            channel: target.channel.to_owned(),
        }
    }
}

impl Scope {
    pub(crate) fn target(&self) -> Target<'_> {
        Target {
            session: &self.session,
            daemon: &self.daemon,
            instance: &self.instance,
            workspace: &self.workspace,
            channel: &self.channel,
        }
    }

    /// Whether the workspace is still one of `panes`, or belongs to another session.
    fn listed(&self, panes: &PaneCatalog) -> bool {
        self.session != panes.session.session_id
            || (self.instance == panes.session.session_instance_id
                && (panes.workspaces.iter())
                    .any(|workspace| workspace.workspace_id == self.workspace))
    }
}

/// One channel's unsent text and files.
pub struct Draft {
    scope: Scope,
    /// Editor text, attachment markers included.
    pub text: String,
    /// Delivery state.
    pub phase: Phase,
    files: Vec<DraftAttachment>,
    mentions: Vec<DraftMention>,
}

/// A member the user picked, and where the draft names them. Typing the same text never makes one,
/// and an edit inside its text leaves that as plain text that addresses nobody.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DraftMention {
    /// Exact UTF-8 byte range in the draft, `@` included.
    pub range: Range<usize>,
    /// The member as picked, with the binding a post must carry.
    pub member: ChannelRosterEntry,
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
    /// The members the draft still names.
    pub mentions: PostMentions,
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
            scope: Scope::from(target),
            text,
            phase: Phase::Idle,
            files: Vec::new(),
            mentions: Vec::new(),
        }
    }

    /// The channel this draft belongs to.
    pub fn target(&self) -> Target<'_> {
        self.scope.target()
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

    /// The members the draft names, in no particular order.
    pub fn mentions(&self) -> &[DraftMention] {
        &self.mentions
    }

    fn post_mentions(&self) -> Result<PostMentions, &'static str> {
        let mut mentions = PostMentions::default();
        if self.mentions.is_empty() {
            return Ok(mentions);
        }
        let literal = literal_ranges(&self.text);
        for DraftMention { range, member } in &self.mentions {
            if literal
                .iter()
                .any(|literal| literal.start < range.end && range.start < literal.end)
            {
                return Err(QUOTED_MENTION);
            }
            let id = &member.participant.id;
            if !mentions.participants.contains(id) {
                mentions.participants.push(id.clone());
                mentions.bindings.extend(member.binding.clone());
            } else if (member.binding.as_ref())
                .is_some_and(|binding| !mentions.bindings.contains(binding))
            {
                return Err(REBOUND_MENTION);
            }
            mentions.spans.push(ChannelMentionSpan {
                start: range.start as u32,
                end: range.end as u32,
                participant_id: id.clone(),
            });
        }
        mentions.spans.sort_unstable_by_key(|span| span.start);
        Ok(mentions)
    }

    /// Follow an insertion of `length` bytes at `at`, which is in no mention's middle.
    fn shift_mentions(&mut self, at: usize, length: usize) {
        self.mentions.retain_mut(|mention| {
            let range = &mut mention.range;
            if at <= range.start {
                range.start += length;
                range.end += length;
            }
            at <= range.start || at >= range.end
        });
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
        for mention in &mut self.mentions {
            if mention.range.start >= file.range.end {
                mention.range.start -= file.range.len();
                mention.range.end -= file.range.len();
            }
        }
        self.renumber([&self.text[..file.range.start], &self.text[file.range.end..]].concat());
        file
    }
}

/// What Markdown shows literally or as its own control in `text`: code, quotes and links.
fn literal_ranges(text: &str) -> Vec<Range<usize>> {
    use pulldown_cmark::{Event, Options, Parser, Tag};
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    Parser::new_ext(text, options)
        .into_offset_iter()
        .filter(|(event, _)| {
            matches!(
                event,
                Event::Code(_)
                    | Event::Start(
                        Tag::CodeBlock(_)
                            | Tag::BlockQuote(_)
                            | Tag::Link { .. }
                            | Tag::Image { .. }
                            | Tag::HtmlBlock
                    )
            )
        })
        .map(|(_, range)| range)
        .collect()
}

/// How a mention of `member` reads: `@` and their name on one line.
fn mention_text(member: &Participant) -> String {
    let name = member.display_name.chars().map(|character| {
        if character.is_control() {
            ' '
        } else {
            character
        }
    });
    std::iter::once('@').chain(name).collect()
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

    /// Whether a post or an answer was submitted without a confirmed outcome.
    pub fn delivery_uncertain(&self) -> bool {
        self.forms.uncertain()
            || self
                .drafts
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
                // A mention is only text: one the edit splits, or can't be told apart from its
                // like, stops being one instead of holding up the edit.
                let old = &draft.text;
                draft.mentions.retain_mut(|mention| {
                    let edit = reconcile_marker(old, &text, &mention.range, before, after);
                    let Ok(MarkerEdit::KeepAt(start)) = edit else {
                        return false;
                    };
                    mention.range = start..start + mention.range.len();
                    true
                });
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

    /// Name `member` in the draft in place of `selection`, followed by a space, and remember
    /// exactly whom. Returns the caret after it and the upload whose marker it replaced, or a
    /// status message, having changed nothing.
    pub fn mention(
        &mut self,
        target: Target<'_>,
        member: &ChannelRosterEntry,
        selection: Selection,
    ) -> Result<(i32, Option<u64>), String> {
        if member.participant.kind != ParticipantKind::User && member.binding.is_none() {
            return Err("This member can't be mentioned right now.".into());
        }
        let text = self.text(target).unwrap_or_default();
        let replaced = selection
            .range(text)
            .ok_or("Mention not added: the draft cursor changed.")?;
        let kept = self.draft(target).map_or(0, |draft| {
            let clear =
                |range: &Range<usize>| range.end <= replaced.start || replaced.end <= range.start;
            let mentions = draft.mentions.iter();
            mentions.filter(|mention| clear(&mention.range)).count()
        });
        if kept >= MAX_MENTIONS {
            return Err(format!("A post can hold {MAX_MENTIONS} mentions."));
        }
        let before = &text[..replaced.start];
        let after = &text[replaced.end..];
        let name = mention_text(&member.participant);
        // Not part of the word before it, and one space from whatever follows.
        let lead = if before.ends_with(|c: char| !c.is_whitespace()) {
            " "
        } else {
            ""
        };
        let trail = if after.starts_with(' ') { "" } else { " " };
        let start = replaced.start + lead.len();
        let end = start + name.len();
        let edited = [before, lead, &name, trail, after].concat();
        let caret = end + trail.len();
        let revision = self.draft_revision;
        let collapsed = Selection {
            anchor: caret as i32,
            caret: caret as i32,
        };
        let cancelled = self.edit_at(target, edited, selection, collapsed)?;
        if self.draft_revision == revision {
            return Err("The draft can't change right now.".into());
        }
        let index = self.index(target).expect("the draft just edited");
        self.drafts[index].mentions.push(DraftMention {
            range: start..end,
            member: member.clone(),
        });
        Ok(((end + 1) as i32, cancelled))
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
        draft.shift_mentions(caret, marker.len());
        draft.files.push(DraftAttachment {
            id,
            row: DraftFile {
                key: format!("{}:{id}", target.instance),
                glyph: file_glyph(&label, mime),
                name: label,
            },
            range: caret..end,
            stage: Stage::Uploading,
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

    /// Remove cancelled upload markers, returning the selected draft's old range.
    pub fn cancel_uploading(&mut self, selected: Option<Target<'_>>) -> Option<Range<usize>> {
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

    /// Remove the file `key` and its marker, moving `selection` with the text.
    ///
    /// Returns `None` when nothing was removed, otherwise the upload to cancel, if it still ran.
    pub fn remove(
        &mut self,
        target: Target<'_>,
        key: &str,
        selection: &mut Selection,
    ) -> Option<Option<u64>> {
        let index = self.index(target)?;
        let draft = &self.drafts[index];
        if !draft.editable() {
            return None;
        }
        let slot = draft.files.iter().position(|file| file.row.key == key)?;
        let (file, _) = self.remove_file(index, slot);
        selection.remove(&file.range);
        Some(matches!(file.stage, Stage::Uploading).then_some(file.id))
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
        let mentions = match draft.post_mentions() {
            Ok(mentions) => mentions,
            Err(error) => {
                draft.phase = Phase::Rejected(error.into());
                return None;
            }
        };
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
            mentions,
        })
    }

    /// Settle the pending submission.
    pub fn finish(&mut self, phase: Phase) {
        let Some(index) = self.pending() else { return };
        let draft = &mut self.drafts[index];
        if matches!(phase, Phase::Accepted) {
            draft.text = String::new();
            draft.files.clear();
            draft.mentions.clear();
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
        let closed = Target::new(session, channel);
        self.forms.retain(|scope| scope.target() != closed);
        self.index(closed)
            .is_some_and(|index| matches!(self.drafts.swap_remove(index).phase, Phase::Sending))
    }

    /// Drop drafts of workspaces that left this session.
    pub fn reconcile_workspaces(&mut self, panes: &PaneCatalog) {
        self.drafts.retain(|draft| draft.scope.listed(panes));
        self.forms.retain(|scope| scope.listed(panes));
    }

    /// Drop drafts of sessions that are no longer current.
    pub fn reconcile_sessions(&mut self, current: impl Fn(&str, &str) -> bool) {
        let current = |scope: &Scope| current(&scope.session, &scope.daemon);
        self.drafts.retain(|draft| current(&draft.scope));
        self.forms.retain(current);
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

    fn member(id: &str, name: &str) -> ChannelRosterEntry {
        use bkpr_protocol::channels::{ChannelMentionBinding, ParticipantId};
        ChannelRosterEntry {
            participant: Participant {
                id: ParticipantId(id.into()),
                kind: ParticipantKind::Agent,
                display_name: name.into(),
            },
            binding: Some(ChannelMentionBinding {
                participant_id: ParticipantId(id.into()),
                launch_id: format!("launch-{id}"),
                binding_generation: 1,
            }),
            role: None,
            model: None,
        }
    }

    fn named(composer: &Composer, at: Target<'_>) -> Vec<(String, String)> {
        let draft = composer.draft(at).unwrap();
        let mentions = draft.mentions().iter().map(|mention| {
            (
                draft.text[mention.range.clone()].to_owned(),
                mention.member.participant.id.as_ref().to_owned(),
            )
        });
        mentions.collect()
    }

    fn at(offset: usize) -> Selection {
        selection(offset as i32, offset as i32)
    }

    #[test]
    fn a_picked_member_is_named_at_the_caret_and_addressed_with_the_exact_binding() {
        let mut composer = Composer::default();
        let desk = target("desk");
        composer.edit(desk, "é ask  @Mira".into()).unwrap();
        // Typed text of the same name addresses nobody.
        let mira = member("mira", "Mira");
        let (caret, cancelled) = composer.mention(desk, &mira, at("é ask ".len())).unwrap();
        assert_eq!(cancelled, None);
        assert_eq!(composer.text(desk), Some("é ask @Mira @Mira"));
        assert_eq!(caret as usize, "é ask @Mira ".len());
        // The same name and a second mention of the same agent keep their own ranges.
        let twin = member("twin", "Mira");
        let end = composer.text(desk).unwrap().len();
        composer.mention(desk, &twin, at(end)).unwrap();
        composer.mention(desk, &mira, at(0)).unwrap();
        assert_eq!(composer.text(desk), Some("@Mira é ask @Mira @Mira @Mira "));
        let post = composer.begin(desk).unwrap();
        let ids = |ids: &[&str]| -> Vec<String> { ids.iter().map(|id| (*id).into()).collect() };
        let participants: Vec<_> = (post.mentions.participants.iter())
            .map(|id| id.as_ref().to_owned())
            .collect();
        assert_eq!(participants, ids(&["mira", "twin"]));
        let launches: Vec<_> = (post.mentions.bindings.iter())
            .map(|binding| binding.launch_id.clone())
            .collect();
        assert_eq!(launches, ids(&["launch-mira", "launch-twin"]));
        let spans: Vec<_> = (post.mentions.spans.iter())
            .map(|span| {
                let text = &post.text[span.start as usize..span.end as usize];
                assert_eq!(text, "@Mira");
                (span.start, span.participant_id.as_ref())
            })
            .collect();
        assert_eq!(spans, [(0, "mira"), (13, "mira"), (25, "twin")]);
    }

    #[test]
    fn an_edit_moves_a_mention_and_one_inside_it_leaves_plain_text() {
        let mut composer = Composer::default();
        let desk = target("desk");
        let mira = member("mira", "Mira");
        composer.mention(desk, &mira, at(0)).unwrap();
        let mut edit = |text: &str, before, after| {
            composer
                .edit_at(desk, text.into(), at(before), at(after))
                .unwrap();
            named(&composer, desk)
        };
        let whole = vec![("@Mira".to_owned(), "mira".to_owned())];
        assert_eq!(edit("hey @Mira ", 0, 4), whole);
        assert_eq!(edit("hey @Mira ok", 10, 12), whole);
        // Without one of its letters it is no longer the picked name.
        assert_eq!(edit("hey @Mra ok", 7, 6), []);
        assert_eq!(
            edit("hey @Mira ok", 6, 7),
            [],
            "typing it again picks nobody"
        );
        let post = composer.begin(desk).unwrap();
        assert_eq!(post.mentions, PostMentions::default());
        assert_eq!(post.text, "hey @Mira ok");
    }

    #[test]
    fn mentions_and_attachment_markers_move_each_other() {
        let mut composer = Composer::default();
        let desk = target("desk");
        let mira = member("mira", "Mira");
        composer.mention(desk, &mira, at(0)).unwrap();
        composer
            .begin_upload(desk, "a.txt".into(), 0, "text/plain")
            .unwrap();
        assert_eq!(composer.text(desk), Some("[File 1]@Mira "));
        assert_eq!(named(&composer, desk)[0].0, "@Mira");
        assert!(composer.mention(desk, &mira, at(3)).is_err());
        assert_eq!(composer.text(desk), Some("[File 1]@Mira "));
        let (_, cancelled) = composer.mention(desk, &mira, selection(0, 8)).unwrap();
        assert!(cancelled.is_some(), "it replaced the uploading file");
        assert_eq!(composer.text(desk), Some("@Mira @Mira "));
        assert_eq!(named(&composer, desk).len(), 2);
        let (_, end) = composer
            .begin_upload(desk, "b.txt".into(), 0, "text/plain")
            .unwrap();
        assert_eq!(end, 8);
        composer.cancel_uploading(None);
        assert_eq!(composer.text(desk), Some("@Mira @Mira "));
        assert!(
            named(&composer, desk)
                .iter()
                .all(|(text, _)| text == "@Mira")
        );
    }

    #[test]
    fn a_draft_full_of_mentions_takes_another_only_in_place_of_one() {
        let mut composer = Composer::default();
        let desk = target("desk");
        let (mira, ren) = (member("mira", "Mira"), member("ren", "Ren"));
        for _ in 0..MAX_MENTIONS {
            let end = composer.text(desk).unwrap_or_default().len();
            composer.mention(desk, &mira, at(end)).unwrap();
        }
        let full = composer.text(desk).unwrap().to_owned();
        // At either edge of a mention nothing makes room.
        for caret in [0, 5, full.len()] {
            assert!(composer.mention(desk, &ren, at(caret)).is_err(), "{caret}");
        }
        assert_eq!(composer.text(desk), Some(full.as_str()));
        assert_eq!(named(&composer, desk).len(), MAX_MENTIONS);

        composer.mention(desk, &ren, selection(0, 5)).unwrap();
        let mentions = named(&composer, desk);
        assert_eq!(mentions.len(), MAX_MENTIONS);
        assert!(mentions.contains(&("@Ren".into(), "ren".into())));
        let whole = composer.text(desk).unwrap().len();
        composer
            .mention(desk, &ren, selection(0, whole as i32))
            .unwrap();
        assert_eq!(composer.text(desk), Some("@Ren "));
        assert_eq!(named(&composer, desk).len(), 1);
    }

    #[test]
    fn a_mention_that_would_not_read_as_one_is_never_sent() {
        let mut composer = Composer::default();
        let desk = target("desk");
        let mira = member("mira", "Mira");
        for (before, after) in [("`", "`"), ("> ", ""), ("```\n", "\n```"), ("[", "](x)")] {
            composer.mention(desk, &mira, at(0)).unwrap();
            let opened = format!("{before}@Mira ");
            let length = before.len();
            composer
                .edit_at(desk, opened.clone(), at(0), at(length))
                .unwrap();
            let closed = format!("{opened}{after}");
            let (from, to) = (at(opened.len()), at(closed.len()));
            composer.edit_at(desk, closed.clone(), from, to).unwrap();
            assert_eq!(named(&composer, desk).len(), 1, "{closed}");
            assert!(composer.begin(desk).is_none(), "{closed}");
            assert!(composer.draft(desk).unwrap().status().contains("mention"));
            assert_eq!(composer.text(desk), Some(closed.as_str()));
            composer.edit(desk, String::new()).unwrap();
        }
        // Picked again after a restart, the draft would address two bindings of one agent.
        composer.mention(desk, &mira, at(0)).unwrap();
        let mut restarted = mira;
        restarted.binding.as_mut().unwrap().binding_generation = 2;
        composer.mention(desk, &restarted, at(0)).unwrap();
        assert!(composer.begin(desk).is_none());
        let mut unbound = restarted;
        unbound.binding = None;
        assert!(composer.mention(desk, &unbound, at(0)).is_err());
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
        let selection = &mut Selection::default();
        assert_eq!(composer.remove(desk, &first_key, selection), Some(None));
        assert_eq!(composer.remove(desk, &first_key, selection), None);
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
        assert_eq!(composer.remove(desk, &second_key, selection), None);
        assert_eq!(composer.text(desk).unwrap(), "[Image 1]猫 [File 1]");
    }

    #[test]
    fn removing_a_file_keeps_text_typed_beside_it() {
        for uploading in [false, true] {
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
            if !uploading {
                composer.finish_upload(desk, removed, Ok(descriptor("gone.txt", 20)));
            }
            let key = format!("instance:{removed}");
            assert_eq!(composer.text(desk).unwrap(), "漢字 [File 1][File 2]hello");
            assert_eq!(
                composer.remove(target("other"), &key, &mut Selection::default()),
                None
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
            assert_eq!(
                composer.remove(desk, &key, &mut after),
                Some(uploading.then_some(removed))
            );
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
        assert_eq!(composer.cancel_uploading(Some(desk)), Some(1..9));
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
