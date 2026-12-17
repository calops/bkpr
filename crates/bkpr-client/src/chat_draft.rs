use bkpr_protocol::channels::*;
use bkpr_protocol::roles::{RoleGrantId, WorkspaceRole};
use bkpr_tui_framework::{EditAction, TextInput, markdown, safe_text, text_width};
use std::{borrow::Cow, ops::Range, sync::Arc};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone)]
struct Mention {
    bytes: Range<usize>,
    binding: ChannelMentionBinding,
    coordinator_grant: Option<RoleGrantId>,
}

#[derive(Clone)]
pub(super) struct Completion {
    start: usize,
    focus: CompletionFocus,
    slash: bool,
}

#[derive(Clone)]
enum CompletionFocus {
    Row(usize),
    Exact(Arc<CompletionEdit<'static>>),
}

#[derive(Clone, Copy)]
pub(super) enum Choice<'a> {
    Agent(&'a ChannelRosterEntry),
    Coordinator(&'a ChannelRosterEntry, &'a RoleGrantId),
    Slash(&'static str),
}

/// An explicit completion, frozen independently of the selectable roster row.
pub(super) enum CompletionEdit<'a> {
    Agent {
        name: Cow<'a, str>,
        binding: Cow<'a, ChannelMentionBinding>,
        coordinator_grant: Option<Cow<'a, RoleGrantId>>,
        role_target: bool,
    },
    Slash(&'static str),
}

impl<'a> CompletionEdit<'a> {
    fn from_choice(choice: Choice<'a>, role_target: bool) -> Option<Self> {
        let (entry, coordinator_grant) = match choice {
            Choice::Agent(entry) => (entry, None),
            Choice::Coordinator(entry, grant) => (entry, Some(Cow::Borrowed(grant))),
            Choice::Slash(command) => return Some(Self::Slash(command)),
        };
        Some(Self::Agent {
            name: Cow::Borrowed(&entry.participant.display_name),
            binding: Cow::Borrowed(entry.binding.as_ref()?),
            coordinator_grant,
            role_target,
        })
    }

    fn matches_choice(&self, choice: Choice<'_>, role: bool) -> bool {
        match (self, choice) {
            (Self::Slash(command), Choice::Slash(choice)) => *command == choice,
            (
                Self::Agent {
                    binding,
                    coordinator_grant,
                    role_target,
                    ..
                },
                choice,
            ) if *role_target == role => {
                let (entry, grant) = match choice {
                    Choice::Agent(entry) => (entry, None),
                    Choice::Coordinator(entry, grant) => (entry, Some(grant)),
                    Choice::Slash(_) => return false,
                };
                entry.binding.as_ref() == Some(binding.as_ref())
                    && coordinator_grant.as_deref() == grant
            }
            _ => false,
        }
    }

    pub(super) fn into_owned(self) -> CompletionEdit<'static> {
        match self {
            Self::Slash(command) => CompletionEdit::Slash(command),
            Self::Agent {
                name,
                binding,
                coordinator_grant,
                role_target,
            } => CompletionEdit::Agent {
                name: Cow::Owned(name.into_owned()),
                binding: Cow::Owned(binding.into_owned()),
                coordinator_grant: coordinator_grant.map(|grant| Cow::Owned(grant.into_owned())),
                role_target,
            },
        }
    }
}

fn slash_options(value: &str) -> Option<(usize, &'static [&'static str])> {
    if !value.starts_with('/') || value.contains('\n') || value == "/role coordinator none" {
        return None;
    }
    let (start, options): (_, &[_]) = if value.starts_with("/role coordinator ") {
        ("/role coordinator ".len(), &["none", "@"])
    } else if value.starts_with("/role ") {
        ("/role ".len(), &["coordinator"])
    } else {
        (0, &["/role"])
    };
    options
        .iter()
        .any(|choice| choice.starts_with(&value[start..]))
        .then_some((start, options))
}

#[derive(Clone)]
pub(super) struct DraftAttachment {
    pub(super) id: uuid::Uuid,
    pub(super) bytes: Range<usize>,
    pub(super) file: super::composer_files::DraftFile,
}

/// Editable state before the visible type-ahead for an unclassified clipboard offer.
pub(super) struct PasteCheckpoint {
    input: TextInput,
    mentions: Vec<Mention>,
    files: Vec<DraftAttachment>,
    anchor: Option<usize>,
    scroll: usize,
    completion: Option<Completion>,
    completion_rejected: bool,
}

pub(super) struct Draft {
    pub(super) id: uuid::Uuid,
    pub(super) revision: u64,
    pub(super) files: Vec<DraftAttachment>,
    pub(super) staging: Option<usize>,
    pub input: TextInput,
    mentions: Vec<Mention>,
    pub completion: Option<Completion>,
    completion_rejected: bool,
    pub reply_to: Option<MessageId>,
    pub error: Option<String>,
    pub(super) scroll: usize,
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            revision: 0,
            files: Vec::new(),
            staging: None,
            input: TextInput::multiline(MAX_POST_BYTES),
            mentions: Vec::new(),
            completion: None,
            completion_rejected: false,
            reply_to: None,
            error: None,
            scroll: 0,
        }
    }
}

const COMPLETION_REJECTED: &str = "Clipboard paste conflicted with your selection. Choose the intended completion again or clear the draft before sending.";

impl Draft {
    pub(super) fn completion_rejection(&self) -> Option<&'static str> {
        self.completion_rejected.then_some(COMPLETION_REJECTED)
    }

    pub(super) fn role_target(
        &self,
    ) -> Option<Result<Option<&ChannelMentionBinding>, &'static str>> {
        let target = role_argument(&self.input.value)?;
        Some(if !self.files.is_empty() {
            Err("Remove the attachments before submitting a role command")
        } else if self.input.value.contains('\n') {
            Err("A role command must be on one line")
        } else if let Some((_, "none")) = target {
            Ok(None)
        } else if let Some((start, text)) = target.filter(|(_, text)| text.starts_with('@')) {
            self.mentions
                .iter()
                .find(|mention| {
                    mention.coordinator_grant.is_none()
                        && mention.bytes == (start..start + text.len())
                })
                .map(|mention| Some(&mention.binding))
                .ok_or("Select an exact agent from the @ mention picker")
        } else {
            Err("Use /role coordinator @agent or /role coordinator none")
        })
    }

    pub(super) fn completing_role_target(&self) -> bool {
        self.completion.as_ref().is_some_and(|completion| {
            !completion.slash
                && !self.input.value.contains('\n')
                && role_argument(&self.input.value)
                    .flatten()
                    .is_some_and(|(start, _)| start == completion.start)
        })
    }

    pub(super) fn slash_completing(&self) -> bool {
        self.completion
            .as_ref()
            .is_some_and(|completion| completion.slash)
    }

    pub(super) fn invalidate_completion(&mut self) -> bool {
        if let Some(completion) = &mut self.completion {
            if let CompletionFocus::Row(row) = &mut completion.focus {
                *row = 0;
            }
            true
        } else {
            false
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        self.insert(&paste_text(text), false);
    }

    pub(super) fn paste_checkpoint(&self) -> PasteCheckpoint {
        PasteCheckpoint {
            input: self.input.clone(),
            mentions: self.mentions.clone(),
            files: self.files.clone(),
            anchor: self.staging,
            scroll: self.scroll,
            completion: self.completion.clone(),
            completion_rejected: self.completion_rejected,
        }
    }

    pub(super) fn restore_paste_checkpoint(&mut self, checkpoint: PasteCheckpoint) {
        self.input = checkpoint.input;
        self.mentions = checkpoint.mentions;
        self.files = checkpoint.files;
        self.staging = checkpoint.anchor;
        self.scroll = checkpoint.scroll;
        self.completion = checkpoint.completion;
        self.completion_rejected = checkpoint.completion_rejected;
    }

    pub(super) fn paste_at_anchor(&mut self, at: usize, text: &str) -> Result<(), &'static str> {
        let inserted = self
            .insert_anchored(at, &paste_text(text), Vec::new())
            .ok_or("Clipboard text exceeds the message size limit")?;
        if let Some(completion) = &mut self.completion {
            let valid = if completion.slash {
                self.input.cursor == self.input.value.len()
                    && slash_options(&self.input.value)
                        .is_some_and(|(start, _)| start == completion.start)
            } else {
                if at <= completion.start {
                    completion.start += inserted;
                }
                let start = completion.start;
                self.query().is_some() && self.mention_start_allowed(start)
            };
            if !valid {
                self.completion = None;
            }
        }
        Ok(())
    }

    fn replace_text(&mut self, range: Range<usize>, text: &str) -> Option<Range<usize>> {
        self.input.replace_range_with_atomic_ranges(
            range,
            text,
            self.files.iter().map(|file| file.bytes.clone()),
        )
    }

    fn set_cursor(&mut self, cursor: usize) {
        self.input.set_cursor_with_atomic_ranges(
            cursor,
            self.files.iter().map(|file| file.bytes.clone()),
        );
    }

    fn insert_anchored(
        &mut self,
        at: usize,
        text: &str,
        attachments: Vec<DraftAttachment>,
    ) -> Option<usize> {
        let cursor = self.input.cursor;
        let inserted = self.replace_text(at..at, text)?.len();
        self.splice(at..at, inserted);
        let added_files = !attachments.is_empty();
        self.files.extend(attachments);
        if cursor != at || added_files {
            self.set_cursor(cursor + if cursor >= at { inserted } else { 0 });
        }
        self.error = None;
        Some(inserted)
    }

    fn mention_start_allowed(&self, at: usize) -> bool {
        self.input.value[..at]
            .chars()
            .next_back()
            .is_none_or(|ch| ch.is_whitespace() || matches!(ch, '(' | '[' | '{' | ':' | ','))
            && allows_mention(&self.input.value, at)
    }

    pub(super) fn insert(&mut self, value: &str, typed: bool) -> bool {
        if !typed {
            self.completion = None;
        }
        let cursor = self.input.cursor;
        let Some(inserted) = self.replace_text(cursor..cursor, value) else {
            return false;
        };
        self.error = None;
        let at = inserted.start;
        self.splice(at..at, inserted.len());
        if typed
            && value == "@"
            && self.mentions.len() < MAX_MENTIONS
            && self.mention_start_allowed(at)
        {
            self.completion = Some(Completion {
                start: at,
                focus: CompletionFocus::Row(0),
                slash: false,
            });
            return true;
        }
        if typed
            && self.input.cursor == self.input.value.len()
            && (self.slash_completing()
                || value == "/"
                || matches!(self.input.value.as_str(), "/role " | "/role coordinator "))
            && let Some((start, _)) = slash_options(&self.input.value)
        {
            self.completion = Some(Completion {
                start,
                focus: CompletionFocus::Row(0),
                slash: true,
            });
            return false;
        }
        self.update_query();
        false
    }

    pub(super) fn edit(&mut self, action: EditAction) {
        if let Some(removed) = self
            .input
            .edit_with_atomic_ranges(action, self.files.iter().map(|file| file.bytes.clone()))
        {
            self.error = None;
            if self
                .completion
                .as_ref()
                .is_some_and(|completion| removed.start <= completion.start)
            {
                self.completion = None;
            }
            self.splice(removed, 0);
        }
        if !matches!(
            action,
            EditAction::Backspace | EditAction::DeletePreviousWord
        ) {
            self.completion = None;
        }
        self.update_query();
    }

    fn splice(&mut self, removed: Range<usize>, inserted: usize) {
        self.revision = self.revision.wrapping_add(1);
        if self.input.value.is_empty() {
            self.completion_rejected = false;
        }
        let delta = inserted as isize - removed.len() as isize;
        let remap = |bytes: &mut Range<usize>| {
            if bytes.end <= removed.start {
                true
            } else if bytes.start >= removed.end {
                bytes.start = bytes.start.saturating_add_signed(delta);
                bytes.end = bytes.end.saturating_add_signed(delta);
                true
            } else {
                false
            }
        };
        self.mentions
            .retain_mut(|mention| remap(&mut mention.bytes));
        let before = self.files.len();
        self.files.retain_mut(|file| remap(&mut file.bytes));
        if self.files.len() != before {
            // The eight-slot limit keeps every ordinal one byte.
            for (slot, file) in self.files.iter().enumerate() {
                let digit = file.bytes.end - 2;
                let label = file.file.caption(slot);
                self.input
                    .value
                    .replace_range(digit..digit + 1, &label[label.len() - 2..label.len() - 1]);
            }
        }
        if let Some(anchor) = &mut self.staging {
            // Typing exactly at the pending paste/drop point belongs after it.
            *anchor = if removed.end <= *anchor && removed.start < *anchor {
                anchor.saturating_add_signed(delta)
            } else {
                (*anchor).min(removed.start)
            };
        }
    }

    pub(super) fn remove_attachment(&mut self, index: usize) {
        let Some(file) = self.files.get(index) else {
            return;
        };
        let bytes = file.bytes.clone();
        let cursor = self.input.cursor;
        self.replace_text(bytes.clone(), "");
        let caret = if cursor >= bytes.end {
            cursor - bytes.len()
        } else {
            cursor.min(bytes.start)
        };
        self.splice(bytes, 0);
        self.set_cursor(caret);
        self.error = None;
        self.completion = None;
    }

    pub(super) fn clear_attachments(&mut self) {
        while let Some(last) = self.files.len().checked_sub(1) {
            self.remove_attachment(last);
        }
    }

    pub(super) fn insert_attachments(
        &mut self,
        at: usize,
        files: Vec<super::composer_files::DraftFile>,
    ) -> Result<(), &'static str> {
        let mut text = String::new();
        let mut staged = Vec::with_capacity(files.len());
        for (index, file) in files.into_iter().enumerate() {
            if index > 0 {
                text.push(' ');
            }
            let start = at + text.len();
            text.push_str(&file.caption(self.files.len() + index));
            staged.push(DraftAttachment {
                id: uuid::Uuid::new_v4(),
                bytes: start..at + text.len(),
                file,
            });
        }
        if staged.is_empty() {
            return Ok(());
        }
        self.insert_anchored(at, &text, staged)
            .ok_or("Not enough space in the message to insert the attachment")?;
        self.completion = None;
        Ok(())
    }

    /// The display-only label for one atomic attachment at this wrap width.
    pub(super) fn reference_label(&self, slot: usize, columns: usize) -> &str {
        let attachment = &self.files[slot];
        let full = &self.input.value[attachment.bytes.clone()];
        if full.len() <= columns {
            return full;
        }
        const IMAGES: [&str; MAX_ATTACHMENTS] = [
            "[I1]", "[I2]", "[I3]", "[I4]", "[I5]", "[I6]", "[I7]", "[I8]",
        ];
        const FILES: [&str; MAX_ATTACHMENTS] = [
            "[F1]", "[F2]", "[F3]", "[F4]", "[F5]", "[F6]", "[F7]", "[F8]",
        ];
        let compact = match attachment.file.attachment_kind() {
            AttachmentKind::Image => IMAGES[slot],
            AttachmentKind::File => FILES[slot],
        };
        const ORDINALS: [&str; MAX_ATTACHMENTS] = ["①", "②", "③", "④", "⑤", "⑥", "⑦", "⑧"];
        match columns {
            0 | 1 => ORDINALS[slot],
            2 | 3 => &compact[1..3],
            _ => compact,
        }
    }

    /// Source-ordered plain slices and attachment atoms for a range with whole atoms.
    pub(super) fn display_runs(
        &self,
        range: Range<usize>,
    ) -> impl Iterator<Item = (Range<usize>, Option<usize>)> + '_ {
        let mut offsets = [0; MAX_ATTACHMENTS];
        let mut count = 0;
        for (slot, file) in self.files.iter().enumerate() {
            if range.start <= file.bytes.start && file.bytes.end <= range.end {
                offsets[count] = slot;
                count += 1;
            }
        }
        offsets[..count].sort_unstable_by_key(|&slot| self.files[slot].bytes.start);
        let mut index = 0;
        let mut start = range.start;
        std::iter::from_fn(move || {
            if start == range.end {
                return None;
            }
            if index < count {
                let slot = offsets[index];
                let atom = &self.files[slot].bytes;
                if atom.start == start {
                    start = atom.end;
                    index += 1;
                    return Some((atom.clone(), Some(slot)));
                }
                let plain = start..atom.start;
                start = atom.start;
                return Some((plain, None));
            }
            let tail = start..range.end;
            start = range.end;
            Some((tail, None))
        })
    }

    /// Display width of a source range whose endpoints do not split attachment atoms.
    pub(super) fn display_width(&self, range: Range<usize>, columns: usize) -> usize {
        if self.files.is_empty() {
            return text_width(&self.input.value[range]);
        }
        self.display_runs(range)
            .map(|(range, slot)| {
                slot.map_or_else(
                    || text_width(&self.input.value[range]),
                    |slot| text_width(self.reference_label(slot, columns)),
                )
            })
            .sum()
    }

    fn units(
        &self,
        range: Range<usize>,
        columns: usize,
    ) -> impl Iterator<Item = (Range<usize>, &str)> {
        let mut runs = self.display_runs(range);
        let mut gap_start = 0;
        let mut gap = "".grapheme_indices(true);
        std::iter::from_fn(move || {
            loop {
                if let Some((offset, glyph)) = gap.next() {
                    let start = gap_start + offset;
                    return Some((start..start + glyph.len(), glyph));
                }
                let (range, slot) = runs.next()?;
                if let Some(slot) = slot {
                    return Some((range, self.reference_label(slot, columns)));
                }
                gap_start = range.start;
                gap = self.input.value[range].grapheme_indices(true);
            }
        })
    }

    fn query(&self) -> Option<&str> {
        let start = self.completion.as_ref()?.start;
        if self.slash_completing() {
            return None;
        }
        let source = self
            .input
            .value
            .get(start..self.input.cursor)?
            .strip_prefix('@')?;
        (source.len() <= MAX_NAME_BYTES && !source.contains('\n')).then_some(source)
    }

    fn update_query(&mut self) {
        if !(self.slash_completing()
            && self.input.cursor == self.input.value.len()
            && slash_options(&self.input.value).is_some())
            && self.query().is_none()
        {
            self.completion = None;
        } else if let Some(completion) = &mut self.completion {
            completion.focus = CompletionFocus::Row(0);
        }
    }

    fn matches<'a>(
        &self,
        roster: &'a [ChannelRosterEntry],
    ) -> impl Iterator<Item = &'a ChannelRosterEntry> {
        let query = self.query().map(str::to_lowercase);
        roster.iter().filter(move |entry| {
            query.as_ref().is_some_and(|query| {
                entry.binding.is_some()
                    && matches_agent(
                        query,
                        &entry.participant.display_name,
                        &entry.participant.id,
                    )
            })
        })
    }

    fn selected_choice(&self, roster: &[ChannelRosterEntry]) -> Option<usize> {
        let completion = self.completion.as_ref()?;
        match &completion.focus {
            CompletionFocus::Exact(focused) => {
                let role = self.completing_role_target();
                self.candidates(roster)
                    .position(|choice| focused.matches_choice(choice, role))
            }
            CompletionFocus::Row(selected) => Some(*selected),
        }
    }

    fn moved_choice(&self, delta: isize, roster: &[ChannelRosterEntry]) -> usize {
        self.selected_choice(roster)
            .map_or(0, |selected| selected.saturating_add_signed(delta))
            .min(self.candidates(roster).count().saturating_sub(1))
    }

    pub(super) fn move_completion(&mut self, delta: isize, roster: &[ChannelRosterEntry]) {
        let selected = self.moved_choice(delta, roster);
        if let Some(completion) = &mut self.completion {
            completion.focus = CompletionFocus::Row(selected);
        }
    }

    pub(super) fn completion_focus(
        &self,
        delta: isize,
        roster: &[ChannelRosterEntry],
    ) -> Option<Arc<CompletionEdit<'static>>> {
        let choice = self
            .candidates(roster)
            .nth(self.moved_choice(delta, roster))?;
        let edit = CompletionEdit::from_choice(choice, self.completing_role_target())?;
        Some(Arc::new(edit.into_owned()))
    }

    pub(super) fn focus_completion(&mut self, edit: &Arc<CompletionEdit<'static>>) {
        if let Some(completion) = &mut self.completion {
            completion.focus = CompletionFocus::Exact(Arc::clone(edit));
        } else {
            self.reject_completion();
        }
    }

    fn candidates<'a>(&self, roster: &'a [ChannelRosterEntry]) -> impl Iterator<Item = Choice<'a>> {
        let slash = if self.slash_completing() {
            slash_options(&self.input.value)
        } else {
            None
        };
        let commands = slash.into_iter().flat_map(move |(start, options)| {
            options
                .iter()
                .copied()
                .filter(move |choice| choice.starts_with(&self.input.value[start..]))
        });
        let coordinator = self
            .query()
            .filter(|query| {
                !self.completing_role_target()
                    && "coordinator".starts_with(&query.to_ascii_lowercase())
            })
            .and_then(|_| {
                roster.iter().find_map(|entry| {
                    let role = entry.role.as_ref()?;
                    (role.role == WorkspaceRole::Coordinator && entry.binding.is_some())
                        .then_some(Choice::Coordinator(entry, &role.grant_id))
                })
            });
        commands
            .map(Choice::Slash)
            .chain(coordinator)
            .chain(self.matches(roster).map(Choice::Agent))
    }

    pub(super) fn choices<'a>(
        &self,
        roster: &'a [ChannelRosterEntry],
        capacity: usize,
    ) -> impl Iterator<Item = (usize, Choice<'a>, bool)> {
        let selected = self.selected_choice(roster);
        self.candidates(roster)
            .enumerate()
            .skip(
                selected
                    .unwrap_or(0)
                    .saturating_sub(capacity.saturating_sub(1)),
            )
            .take(capacity)
            .map(move |(index, entry)| (index, entry, Some(index) == selected))
    }

    pub(super) fn completion_edit<'a>(
        &self,
        roster: &'a [ChannelRosterEntry],
        capacity: usize,
        index: Option<usize>,
    ) -> Option<CompletionEdit<'a>> {
        self.completion.as_ref()?;
        let (_, choice, _) = self
            .choices(roster, capacity)
            .find(|&(choice, _, chosen)| index.map_or(chosen, |index| choice == index))?;
        CompletionEdit::from_choice(choice, self.completing_role_target())
    }

    pub(super) fn select_mention(
        &mut self,
        roster: &[ChannelRosterEntry],
        capacity: usize,
        index: Option<usize>,
    ) -> bool {
        let Some(edit) = self.completion_edit(roster, capacity, index) else {
            return false;
        };
        match self.apply_completion(&edit) {
            Ok(opened_mention) => {
                self.completion_rejected = false;
                opened_mention
            }
            Err(error) => {
                self.error = Some(error.into());
                false
            }
        }
    }

    pub(super) fn replay_completion(&mut self, edit: &CompletionEdit<'_>) {
        let compatible = match edit {
            CompletionEdit::Slash(command) => self
                .candidates(&[])
                .any(|choice| matches!(choice, Choice::Slash(option) if option == *command)),
            CompletionEdit::Agent {
                name,
                binding,
                coordinator_grant,
                role_target,
            } => {
                *role_target == self.completing_role_target()
                    && self.query().is_some_and(|query| {
                        if coordinator_grant.is_some() {
                            "coordinator".starts_with(&query.to_ascii_lowercase())
                        } else {
                            matches_agent(&query.to_lowercase(), name, &binding.participant_id)
                        }
                    })
            }
        };
        if !compatible || self.apply_completion(edit).is_err() {
            self.reject_completion();
        }
    }

    fn reject_completion(&mut self) {
        self.completion = None;
        self.completion_rejected = true;
    }

    fn apply_completion(&mut self, edit: &CompletionEdit<'_>) -> Result<bool, &'static str> {
        let completion = self.completion.as_ref().ok_or(COMPLETION_REJECTED)?;
        let range = completion.start..self.input.cursor;
        match edit {
            CompletionEdit::Slash(command) if completion.slash => {
                if *command == "@" {
                    return Ok(self.insert("@", true));
                }
                let inserted = self
                    .replace_text(range.clone(), command)
                    .ok_or(COMPLETION_REJECTED)?;
                self.splice(range, inserted.len());
                self.completion = None;
                Ok(self.insert(" ", true))
            }
            CompletionEdit::Agent {
                name,
                binding,
                coordinator_grant,
                ..
            } if !completion.slash => {
                let value = if coordinator_grant.is_some() {
                    "@coordinator ".into()
                } else {
                    format!("@{} ", safe_text(name))
                };
                let inserted = self
                    .replace_text(range.clone(), &value)
                    .ok_or("Mention would exceed the message size limit")?;
                self.splice(range, inserted.len());
                self.mentions.push(Mention {
                    bytes: inserted.start..inserted.end - 1,
                    binding: binding.as_ref().clone(),
                    coordinator_grant: coordinator_grant.as_deref().cloned(),
                });
                self.completion = None;
                self.error = None;
                Ok(false)
            }
            _ => Err(COMPLETION_REJECTED),
        }
    }

    pub(super) fn selection_label(entry: &ChannelRosterEntry, index: usize) -> (String, String) {
        let short: String = entry.participant.id.as_ref().chars().take(8).collect();
        (
            format!(
                "{} @{}",
                index + 1,
                safe_text(&entry.participant.display_name)
            ),
            format!(" · {}", safe_text(&short)),
        )
    }

    pub(super) fn completion_wake_preview(&self, policy: WakePolicy) -> Option<&'static str> {
        self.completion.as_ref()?;
        if self.slash_completing() || self.completing_role_target() {
            return None;
        }
        Some(match policy {
            WakePolicy::None => "No wake",
            WakePolicy::All => "Wakes all eligible",
            WakePolicy::AddressedOnly
            | WakePolicy::AddressedOrAll
            | WakePolicy::CoordinatorFirst => "Wakes selected agents",
        })
    }

    pub(super) fn post(&self, channel_id: ChannelId) -> Result<ChannelRequest, &'static str> {
        if self.input.value.trim().is_empty() && self.files.is_empty() {
            return Err("Write a message or attach a file first");
        }
        let mut bindings = Vec::<ChannelMentionBinding>::new();
        let mut mention_spans = Vec::with_capacity(self.mentions.len());
        let mut coordinator_grant_id = None;
        if !self.mentions.is_empty() {
            let document = markdown::Document::parse(&self.input.value);
            let rows = document.wrap(MAX_POST_BYTES);
            for mention in &self.mentions {
                if let Some(grant) = &mention.coordinator_grant {
                    if coordinator_grant_id.is_some_and(|previous| previous != grant) {
                        return Err(
                            "Coordinator changed. Remove and reselect the @coordinator mentions.",
                        );
                    }
                    coordinator_grant_id = Some(grant);
                }
                if !allows_in_rows(&rows, mention.bytes.start) {
                    return Err(
                        "A selected mention is now in code or a quote. Remove it before sending.",
                    );
                }
                if let Some(previous) = bindings
                    .iter()
                    .find(|binding| binding.participant_id == mention.binding.participant_id)
                {
                    if previous != &mention.binding {
                        return Err(
                            "The selected mentions refer to different bindings. Pick the agent again.",
                        );
                    }
                } else {
                    bindings.push(mention.binding.clone());
                }
                mention_spans.push(ChannelMentionSpan {
                    start: mention.bytes.start as u32,
                    end: mention.bytes.end as u32,
                    participant_id: mention.binding.participant_id.clone(),
                });
            }
        }
        mention_spans.sort_unstable_by_key(|span| span.start);
        let post = ChannelPost {
            attachment_spans: Vec::new(),
            idempotency_key: uuid::Uuid::new_v4().to_string(),
            text: self.input.value.clone(),
            intent: PostIntent::Note,
            mentions: bindings
                .iter()
                .map(|binding| binding.participant_id.clone())
                .collect(),
            mention_spans,
            reply_to: self.reply_to.clone(),
            attachments: Vec::new(),
            source: None,
            acknowledge_reply: false,
        };
        Ok(match coordinator_grant_id {
            Some(grant) => ChannelRequest::PostUserWithCoordinator {
                channel_id,
                post,
                bindings,
                coordinator_grant_id: grant.clone(),
            },
            None => ChannelRequest::PostUser {
                channel_id,
                post,
                bindings,
            },
        })
    }

    /// Whether the draft fits one unwrapped visual row at `columns` cells.
    pub(super) fn fits_one_line(&self, columns: u16) -> bool {
        self.fits_rows(columns, 1)
    }

    /// Whether wrapping at `columns` cells stays within `rows` visual rows.
    pub(super) fn fits_rows(&self, columns: u16, rows: u16) -> bool {
        let columns = usize::from(columns.max(1));
        let maximum = usize::from(rows);
        if maximum == 0 {
            return false;
        }
        let mut lines = 1usize;
        let mut width = 0usize;
        for (_, value) in self.units(0..self.input.value.len(), columns) {
            if value == "\n" {
                lines += 1;
                if lines > maximum {
                    return false;
                }
                width = 0;
                continue;
            }
            let cells = text_width(value);
            if width > 0 && width + cells > columns {
                lines += 1;
                if lines > maximum {
                    return false;
                }
                width = 0;
            }
            width += cells;
        }
        true
    }

    pub(super) fn lines(&self, columns: usize) -> (Vec<Range<usize>>, usize) {
        let columns = columns.max(1);
        let mut lines = Vec::new();
        let mut start = 0;
        let mut width = 0;
        for (range, value) in self.units(0..self.input.value.len(), columns) {
            let index = range.start;
            if value == "\n" {
                lines.push(start..index);
                start = index + 1;
                width = 0;
                continue;
            }
            let cells = text_width(value);
            if width > 0 && width + cells > columns {
                lines.push(start..index);
                start = index;
                width = 0;
            }
            width += cells;
        }
        lines.push(start..self.input.value.len());
        let line = lines
            .partition_point(|line| line.start <= self.input.cursor)
            .saturating_sub(1);
        (lines, line)
    }

    /// Width required to show all attachment captions without abbreviation.
    pub(super) fn attachment_wrap(&self) -> u16 {
        self.files
            .iter()
            .map(|file| file.bytes.len() as u16)
            .max()
            .unwrap_or(0)
    }

    pub(super) fn minimum_wrap(&self) -> u16 {
        let attachment = self.attachment_wrap();
        if attachment > 0 {
            attachment
        } else if self.has_wide_grapheme() {
            2
        } else {
            1
        }
    }

    /// Whether any non-newline grapheme occupies more than one terminal cell.
    pub(super) fn has_wide_grapheme(&self) -> bool {
        self.input
            .value
            .graphemes(true)
            .any(|grapheme| grapheme != "\n" && text_width(grapheme) > 1)
    }

    fn line_metrics(&self, columns: usize, caret: usize) -> (usize, usize) {
        let columns = columns.max(1);
        let mut lines = 1usize;
        let mut caret_line = 0usize;
        let mut width = 0usize;
        for (range, value) in self.units(0..self.input.value.len(), columns) {
            let index = range.start;
            if value == "\n" {
                lines += 1;
                if index < caret {
                    caret_line = lines - 1;
                }
                width = 0;
                continue;
            }
            let cells = text_width(value);
            if width > 0 && width + cells > columns {
                lines += 1;
                if index <= caret {
                    caret_line = lines - 1;
                }
                width = 0;
            }
            width += cells;
        }
        (lines, caret_line)
    }

    /// First visible visual line, adjusted so the caret remains in view.
    pub(super) fn scroll_offset(&self, total: usize, caret: usize, rows: usize) -> usize {
        let rows = rows.max(1);
        let maximum = total.saturating_sub(rows);
        let mut visible = self.scroll.min(maximum);
        if caret < visible {
            visible = caret;
        } else if caret >= visible.saturating_add(rows) {
            visible = caret.saturating_add(1).saturating_sub(rows).min(maximum);
        }
        visible
    }

    fn move_cursor_to_line(
        &mut self,
        lines: &[Range<usize>],
        current: usize,
        index: usize,
        columns: usize,
    ) {
        let target = &lines[index];
        let mut cells = self.display_width(lines[current].start..self.input.cursor, columns);
        let mut cursor = target.start;
        let mut last = cursor;
        for (range, unit) in self.units(target.clone(), columns) {
            let width = text_width(unit);
            if cells < width {
                break;
            }
            cells -= width;
            last = range.start;
            cursor = range.end;
        }
        if cursor == target.end
            && lines
                .get(index + 1)
                .is_some_and(|next| next.start == target.end)
        {
            cursor = last;
        }
        self.input.cursor = cursor;
        self.completion = None;
    }

    pub(super) fn move_vertical(&mut self, columns: usize, delta: isize) {
        let (lines, current) = self.lines(columns);
        let index = current.saturating_add_signed(delta).min(lines.len() - 1);
        if current == index {
            return;
        }
        self.move_cursor_to_line(&lines, current, index, columns);
    }

    /// Scrolls the viewport by `delta` visual rows, moving the caret only when it would leave view.
    pub(super) fn scroll_vertical(&mut self, columns: usize, rows: usize, delta: isize) -> bool {
        let rows = rows.max(1);
        let (total, caret_line) = self.line_metrics(columns, self.input.cursor);
        let visible = self.scroll_offset(total, caret_line, rows);
        let maximum = total.saturating_sub(rows);
        let next = visible.saturating_add_signed(delta).min(maximum);
        if next == visible {
            return false;
        }
        if caret_line < next || caret_line >= next.saturating_add(rows) {
            let (lines, current) = self.lines(columns);
            let target = if caret_line < next {
                next
            } else {
                next.saturating_add(rows).saturating_sub(1)
            }
            .min(lines.len().saturating_sub(1));
            self.move_cursor_to_line(&lines, current, target, columns);
        }
        self.scroll = next;
        true
    }

    pub(super) fn highlighted(
        &self,
        line: &Range<usize>,
    ) -> impl Iterator<Item = Range<usize>> + '_ {
        let line = line.clone();
        self.mentions.iter().filter_map(move |mention| {
            let start = line.start.max(mention.bytes.start);
            let end = line.end.min(mention.bytes.end);
            (start < end).then_some(start..end)
        })
    }
}

fn matches_agent(query: &str, name: &str, id: &ParticipantId) -> bool {
    query.is_empty() || name.to_lowercase().contains(query) || id.0.contains(query)
}

fn paste_text(text: &str) -> std::borrow::Cow<'_, str> {
    if text.len() > 2 * MAX_POST_BYTES || !text.contains('\r') {
        return std::borrow::Cow::Borrowed(text);
    }
    // Xterm sends CR for selection line breaks, even in bracketed paste.
    let mut parts = text.split('\r');
    let mut normalized = String::with_capacity(text.len());
    normalized.push_str(parts.next().unwrap_or_default());
    for part in parts {
        normalized.push('\n');
        normalized.push_str(part.strip_prefix('\n').unwrap_or(part));
    }
    std::borrow::Cow::Owned(normalized)
}

// Outer None means ordinary chat; inner None is a reserved command with invalid syntax.
fn role_argument(text: &str) -> Option<Option<(usize, &str)>> {
    let command = text.trim_start().strip_prefix("/role")?;
    if !command.is_empty() && !command.starts_with(char::is_whitespace) {
        return None;
    }
    let argument = command
        .trim_start()
        .strip_prefix("coordinator")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map(str::trim_start)
        .map(|rest| (text.len() - rest.len(), rest.trim_end()));
    Some(argument)
}

fn allows_mention(text: &str, at: usize) -> bool {
    allows_in_rows(&markdown::Document::parse(text).wrap(MAX_POST_BYTES), at)
}

fn allows_in_rows(rows: &[markdown::Row<'_>], at: usize) -> bool {
    rows.iter().flat_map(|row| &row.runs).any(|run| {
        run.source.as_ref().is_some_and(|range| range.contains(&at))
            && !run.style.inline_code
            && !run.style.fenced_code
            && !run.style.quote
            && !run.style.link
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn twin_roster() -> Vec<ChannelRosterEntry> {
        [("one", "launch-a", 1), ("two", "launch-b", 2)]
            .into_iter()
            .map(|(id, launch, binding_generation)| ChannelRosterEntry {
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

    #[test]
    fn clipboard_replay_uses_the_selected_mention_binding() {
        let roster = twin_roster();
        let mut draft = Draft::default();
        let before_offer = draft.paste_checkpoint();
        draft.insert("@", true);
        let selected = draft
            .completion_edit(&roster, 2, Some(1))
            .unwrap()
            .into_owned();
        draft.apply_completion(&selected).unwrap();

        draft.restore_paste_checkpoint(before_offer);
        draft.paste_at_anchor(0, "prefix ").unwrap();
        draft.insert("@", true);
        draft.replay_completion(&selected);

        let ChannelRequest::PostUser { post, bindings, .. } =
            draft.post(ChannelId("desk".into())).unwrap()
        else {
            panic!("expected user post");
        };
        assert_eq!(post.text, "prefix @Twin ");
        assert_eq!(bindings, [roster[1].binding.clone().unwrap()]);
    }

    #[test]
    fn an_anchored_paste_shifts_an_open_exact_role_query() {
        let roster = twin_roster();
        let mut draft = Draft::default();
        draft.insert("/role coordinator ", true);
        draft.insert("@", true);
        draft.insert("Tw", true);
        let selected = draft
            .completion_edit(&roster, 2, Some(1))
            .unwrap()
            .into_owned();

        draft.paste_at_anchor(0, " ").unwrap();
        draft.replay_completion(&selected);

        assert_eq!(draft.input.value, " /role coordinator @Twin ");
        assert_eq!(draft.role_target(), Some(Ok(roster[1].binding.as_ref())));
    }

    #[test]
    fn prepend_graphemes_cannot_absorb_the_start_of_an_attachment_atom() {
        for anchored in [false, true] {
            let mut spool = crate::app::composer_files::Spool::new().unwrap();
            spool.write_chunk(b"attachment").unwrap();
            let file = spool
                .finish("notes.txt".into(), "text/plain".into())
                .unwrap();
            let mut draft = Draft::default();
            draft.insert_attachments(0, vec![file]).unwrap();
            let id = draft.files[0].id;
            draft.edit(EditAction::Left);
            if anchored {
                draft.paste_at_anchor(0, "\u{0600}").unwrap();
            } else {
                draft.paste("\u{0600}");
            }
            draft.insert("x", true);
            assert_eq!(draft.input.value, "\u{0600}x[File 1]");
            assert_eq!(draft.files[0].id, id);
            assert_eq!(&draft.input.value[draft.files[0].bytes.clone()], "[File 1]");
            draft.edit(EditAction::Backspace);
            assert_eq!(draft.input.value, "[File 1]");
            assert_eq!(draft.files[0].id, id);
            draft.edit(EditAction::Delete);
            assert!(draft.input.value.is_empty() && draft.files.is_empty());
        }
    }

    fn assert_literal(draft: &Draft) {
        let ChannelRequest::PostUser { post, bindings, .. } =
            draft.post(ChannelId("desk".into())).unwrap()
        else {
            panic!("expected user post");
        };
        assert!(post.mentions.is_empty() && bindings.is_empty());
    }

    #[test]
    fn coordinator_alias_freezes_selected_tenure_and_plain_text_has_no_binding() {
        let mut roster = twin_roster();
        let old = RoleGrantId("old-tenure".into());
        roster[0].role = Some(bkpr_protocol::roles::RoleAttribution {
            role: WorkspaceRole::Coordinator,
            grant_id: old.clone(),
        });
        let binding = roster[0].binding.clone().unwrap();
        let mut draft = Draft::default();
        draft.insert("@", true);
        draft.select_mention(&roster, 2, None);
        roster[0].role.as_mut().unwrap().grant_id = RoleGrantId("new-tenure".into());
        assert!(matches!(
            draft.post(ChannelId("desk".into())).unwrap(),
            ChannelRequest::PostUserWithCoordinator { post, bindings, coordinator_grant_id, .. }
                if post.text == "@coordinator " && bindings == [binding] && coordinator_grant_id == old
        ));
        let mut plain = Draft::default();
        plain.paste("@coordinator");
        assert!(matches!(
            plain.post(ChannelId("desk".into())).unwrap(),
            ChannelRequest::PostUser { bindings, .. } if bindings.is_empty()
        ));
    }

    #[test]
    fn editing_a_bound_coordinator_alias_into_a_role_command_cannot_grant_the_role() {
        let mut roster = twin_roster();
        roster[0].role = Some(bkpr_protocol::roles::RoleAttribution {
            role: WorkspaceRole::Coordinator,
            grant_id: RoleGrantId("existing-tenure".into()),
        });
        let mut draft = Draft::default();
        draft.insert("@", true);
        draft.select_mention(&roster, 2, None);
        draft.edit(EditAction::Home);
        let prefix = "/role coordinator ";
        draft.insert(prefix, true);
        assert_eq!(draft.input.value, "/role coordinator @coordinator ");
        assert_eq!(draft.mentions.len(), 1);
        assert_eq!(
            draft.mentions[0].bytes,
            prefix.len()..prefix.len() + "@coordinator".len()
        );
        assert!(draft.mentions[0].coordinator_grant.is_some());
        assert!(matches!(draft.role_target(), Some(Err(_))));
    }

    #[test]
    fn slash_completion_edits_without_creating_a_mention_binding() {
        let mut draft = Draft::default();
        draft.insert("/", true);
        draft.select_mention(&[], 2, None);
        assert_eq!(draft.input.value, "/role ");
        draft.select_mention(&[], 2, None);
        assert_eq!(draft.input.value, "/role coordinator ");
        draft.move_completion(1, &[]);
        assert!(draft.select_mention(&[], 2, None));
        assert_eq!(draft.input.value, "/role coordinator @");
        assert!(matches!(draft.role_target(), Some(Err(_))));
        assert!(draft.completing_role_target());
        let mut ordinary = Draft::default();
        ordinary.insert("path", true);
        ordinary.insert("/", true);
        assert!(ordinary.completion.is_none());
    }

    #[test]
    fn role_target_requires_a_whole_structured_mention() {
        let roster = twin_roster();
        let mut draft = Draft::default();
        draft.paste("/role coordinator @Twin");
        assert!(matches!(draft.role_target(), Some(Err(_))));

        let mut draft = Draft::default();
        draft.insert("/role coordinator ", true);
        assert!(draft.insert("@", true));
        assert!(draft.completing_role_target());
        assert_eq!(draft.completion_wake_preview(WakePolicy::All), None);
        draft.select_mention(&roster, 2, Some(1));
        assert_eq!(draft.role_target(), Some(Ok(roster[1].binding.as_ref())));
        draft.insert("tail", true);
        assert!(matches!(draft.role_target(), Some(Err(_))));
    }

    #[test]
    fn pasted_and_code_at_signs_do_not_pick_agents() {
        let mut pasted = Draft::default();
        pasted.paste("@Twin\rsecond line\r\nthird line");
        assert_eq!(pasted.input.value, "@Twin\nsecond line\nthird line");
        assert!(pasted.completion.is_none());
        assert_literal(&pasted);
        let mut code = Draft::default();
        code.insert("```\n", false);
        assert!(!code.insert("@", true));
        code.insert("Twin\n```", false);
        assert!(code.completion.is_none());
        assert_literal(&code);
    }

    #[test]
    fn wake_scope_only_previews_an_open_mention_choice() {
        let mut draft = Draft::default();
        assert_eq!(draft.completion_wake_preview(WakePolicy::All), None);
        assert!(draft.insert("@", true));
        assert_eq!(
            draft.completion_wake_preview(WakePolicy::None),
            Some("No wake")
        );
        assert_eq!(
            draft.completion_wake_preview(WakePolicy::All),
            Some("Wakes all eligible")
        );
        for policy in [
            WakePolicy::AddressedOnly,
            WakePolicy::AddressedOrAll,
            WakePolicy::CoordinatorFirst,
        ] {
            assert_eq!(
                draft.completion_wake_preview(policy),
                Some("Wakes selected agents")
            );
        }
        draft.select_mention(&twin_roster(), 2, Some(1));
        assert_eq!(
            draft.completion_wake_preview(WakePolicy::AddressedOnly),
            None
        );
    }

    #[test]
    fn matching_titles_choose_one_binding_and_edits_withdraw_the_selection() {
        let roster = twin_roster();
        let mut draft = Draft::default();
        assert!(draft.insert("@", true));
        draft.select_mention(&roster, 2, Some(1));
        let ChannelRequest::PostUser { post, bindings, .. } =
            draft.post(ChannelId("desk".into())).unwrap()
        else {
            panic!("expected user post")
        };
        assert_eq!(post.mentions, [roster[1].participant.id.clone()]);
        assert_eq!(
            post.mention_spans,
            [ChannelMentionSpan {
                start: 0,
                end: "@Twin".len() as u32,
                participant_id: roster[1].participant.id.clone(),
            }]
        );
        assert_eq!(bindings.first(), roster[1].binding.as_ref());
        draft.edit(EditAction::Backspace);
        draft.edit(EditAction::Backspace);
        assert_literal(&draft);
    }

    #[test]
    fn a_short_picker_scrolls_to_the_selected_binding_and_rejects_hidden_choices() {
        let roster = twin_roster();
        let mut draft = Draft::default();
        assert!(draft.insert("@", true));
        draft.move_completion(1, &roster);
        let choices: Vec<_> = draft
            .choices(&roster, 1)
            .map(|(index, _, chosen)| (index, chosen))
            .collect();
        assert_eq!(choices, [(1, true)]);
        draft.select_mention(&roster, 0, None);
        draft.select_mention(&roster, 1, Some(0));
        assert!(draft.completion.is_some());
        draft.select_mention(&roster, 1, None);
        assert_eq!(
            draft.mentions[0].binding,
            *roster[1].binding.as_ref().unwrap()
        );
    }

    #[test]
    fn word_deletion_can_edit_a_query_but_cannot_keep_a_deleted_mention_marker() {
        let mut draft = Draft::default();
        assert!(draft.insert("@", true));
        draft.insert("Twin extra", true);
        draft.edit(EditAction::DeletePreviousWord);
        assert_eq!(draft.query(), Some("Twin "));
        draft.edit(EditAction::DeletePreviousWord);
        assert!(draft.input.value.is_empty());
        assert!(draft.completion.is_none());
    }

    #[test]
    fn vertical_movement_keeps_a_soft_wrap_end_on_the_target_row() {
        let mut draft = Draft::default();
        draft.insert(&"a".repeat(20), false);
        let (lines, current) = draft.lines(10);
        assert_eq!(lines.len(), 2);
        assert_eq!(current, 1);
        draft.move_vertical(10, -1);
        let (_, landed) = draft.lines(10);
        assert_eq!(landed, 0);
        assert_eq!(draft.input.cursor, 9);
    }

    #[test]
    fn wheel_scrolls_the_viewport_and_moves_the_caret_only_at_the_edge() {
        let mut draft = Draft::default();
        draft.insert("0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11", false);
        draft.input.cursor = "0\n1".len();
        assert!(draft.scroll_vertical(80, 10, 1));
        assert_eq!(draft.scroll, 1);
        assert_eq!(draft.input.cursor, "0\n1".len());
        assert!(draft.scroll_vertical(80, 10, 1));
        assert_eq!(draft.scroll, 2);
        assert_eq!(draft.input.cursor, "0\n1\n2".len());
        assert!(!draft.scroll_vertical(80, 10, 1));
        assert_eq!(draft.scroll, 2);
        assert_eq!(draft.input.cursor, "0\n1\n2".len());
        assert!(draft.scroll_vertical(80, 10, -1));
        assert_eq!(draft.scroll, 1);
        assert_eq!(draft.input.cursor, "0\n1\n2".len());
    }

    #[test]
    fn previous_word_deletion_crosses_a_line_start() {
        let mut draft = Draft::default();
        draft.insert("alpha beta\nnext", false);
        draft.edit(EditAction::Home);
        assert_eq!(draft.input.cursor, "alpha beta\n".len());
        draft.edit(EditAction::DeletePreviousWord);
        assert_eq!(draft.input.value, "alpha next");
        assert_eq!(draft.input.cursor, "alpha ".len());
        draft.edit(EditAction::Home);
        draft.edit(EditAction::DeletePreviousWord);
        assert_eq!(draft.input.value, "alpha next");
        assert_eq!(draft.input.cursor, 0);
    }

    #[test]
    fn line_edits_shift_and_withdraw_only_exactly_affected_mentions() {
        let roster = twin_roster();
        let mut draft = Draft::default();
        draft.insert("intro\né ", false);
        assert!(draft.insert("@", true));
        draft.select_mention(&roster, 2, Some(0));
        draft.insert("tail\n", false);
        assert!(draft.insert("@", true));
        draft.select_mention(&roster, 2, Some(1));
        draft.insert("after", false);

        draft.input.cursor = "intro\né ".len();
        draft.edit(EditAction::DeleteToLineStart);
        draft.edit(EditAction::End);
        draft.edit(EditAction::DeletePreviousWord);
        assert_eq!(draft.input.value, "intro\n@Twin \n@Twin after");
        for mention in &draft.mentions {
            assert_eq!(&draft.input.value[mention.bytes.clone()], "@Twin");
        }
        assert_eq!(draft.mentions.len(), 2);

        draft.edit(EditAction::Home);
        draft.edit(EditAction::DeleteToLineEnd);
        assert_eq!(draft.input.value, "intro\n\n@Twin after");
        let ChannelRequest::PostUser { post, bindings, .. } =
            draft.post(ChannelId("desk".into())).unwrap()
        else {
            panic!("expected user post")
        };
        assert_eq!(post.mentions, [roster[1].participant.id.clone()]);
        assert_eq!(bindings.first(), roster[1].binding.as_ref());
        assert_eq!(
            draft.mentions[0].bytes,
            "intro\n\n".len().."intro\n\n@Twin".len()
        );
    }
}
