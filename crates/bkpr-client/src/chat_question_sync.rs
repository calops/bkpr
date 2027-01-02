use super::{questions, *};

#[derive(Default)]
pub(super) struct Sync {
    stream: Stream,
    stream_failed_at: Option<Attempt>,
    reads: Vec<PendingRead>,
    next_check: u64,
}

#[derive(Default)]
enum Stream {
    #[default]
    Unloaded,
    At(u64),
    Rebaseline,
}

struct PendingRead {
    query: Read,
    failed_at: Option<Attempt>,
}

#[derive(Clone, Copy)]
struct Attempt {
    epoch: u64,
    advertised: u64,
}

impl Attempt {
    fn blocks(self, epoch: u64, advertised: u64) -> bool {
        self.epoch == epoch && self.advertised >= advertised
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Read {
    target: questions::Target,
    min_revision: u64,
    check: Option<u64>,
}

/// One bounded channel observation for a particular selection and catalog position.
#[derive(PartialEq, Eq)]
pub(in crate::app) struct Observation {
    channel: ChannelId,
    advertised: u64,
    query: Query,
}

#[derive(PartialEq, Eq)]
enum Query {
    Changes(Option<u64>),
    Read(Read),
}

pub(super) fn run(endpoint: &transport::Endpoint, request: ChannelRequest) -> Result<Completion> {
    use std::time::Duration;

    let operation = Operation::Channels { request };
    let mut result = endpoint.checked_payload(operation.clone());
    if result
        .as_ref()
        .is_err_and(|error| error.is::<transport::RequestBusy>())
    {
        // An immediate subscription doesn't wait for the store. A typed admission
        // refusal may just be the catalog or another attachment reading the same commit.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        for ms in [8, 24, 64] {
            runtime.block_on(async {
                tokio::select! {
                    biased;
                    () = endpoint.wait_revoked() => endpoint.ensure_live(),
                    () = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
                }
            })?;
            result = endpoint.checked_payload(operation.clone());
            if !result
                .as_ref()
                .is_err_and(|error| error.is::<transport::RequestBusy>())
            {
                break;
            }
        }
    }
    let Payload::Channels(response) = result? else {
        bail!("endpoint returned a non-channel observation response");
    };
    Ok(Completion::Response(response))
}

impl Sync {
    pub(super) fn page_baseline(&mut self, sequence: u64, replace: bool) {
        if replace || matches!(self.stream, Stream::Unloaded) {
            self.stream = Stream::At(sequence);
            self.stream_failed_at = None;
            self.reads.retain(|pending| pending.query.check.is_some());
        }
    }

    fn queue(&mut self, target: questions::Target, min_revision: u64, check: Option<u64>) {
        if let Some(pending) = self
            .reads
            .iter_mut()
            .find(|read| read.query.target == target)
        {
            pending.query.min_revision = pending.query.min_revision.max(min_revision);
            if check.is_some() {
                pending.query.check = check;
            }
            pending.failed_at = None;
        } else {
            self.reads.push(PendingRead {
                query: Read {
                    target,
                    min_revision,
                    check,
                },
                failed_at: None,
            });
        }
    }

    fn refresh(&mut self, target: questions::Target) {
        self.next_check = self.next_check.wrapping_add(1);
        self.queue(target, 0, Some(self.next_check));
    }

    pub(super) fn next<'a>(
        &mut self,
        epoch: u64,
        channel: &ChannelId,
        advertised: u64,
        entries: &VecDeque<view::Entry>,
        unknown: impl Iterator<Item = &'a questions::Target>,
    ) -> Option<(JobKind, Job)> {
        for target in unknown {
            if !self
                .reads
                .iter()
                .any(|pending| pending.query.target == *target && pending.query.check.is_some())
            {
                self.refresh(target.clone());
            }
        }
        self.reads.retain(|pending| {
            pending.query.check.is_some() || find_entry(entries, &pending.query.target).is_some()
        });
        let pending = self
            .reads
            .iter()
            .filter(|pending| {
                !pending
                    .failed_at
                    .is_some_and(|failed| failed.blocks(epoch, advertised))
            })
            .max_by_key(|pending| pending.query.check.is_some());
        let (query, request) = if let Some(pending) = pending {
            let read = &pending.query;
            (
                Query::Read(read.clone()),
                ChannelRequest::Read {
                    channel_id: channel.clone(),
                    message_id: read.target.id.clone(),
                    supports_attachment_spans: true,
                    supports_events: true,
                    supports_file_attachments: true,
                    supports_questions: true,
                },
            )
        } else {
            if self
                .stream_failed_at
                .is_some_and(|failed| failed.blocks(epoch, advertised))
            {
                return None;
            }
            let after = match self.stream {
                Stream::At(cursor) if cursor < advertised => {
                    let pages = (advertised - cursor).div_ceil(u64::from(PAGE));
                    // Filtered changes can make paging cheaper than this estimate.
                    // Rebaseline only if the dense gap costs more than a baseline
                    // plus one exact read per retained form.
                    let rebaseline = pages > 1
                        && pages
                            > 1 + entries
                                .iter()
                                .filter(|entry| entry.message.question_form.is_some())
                                .count() as u64;
                    (!rebaseline).then_some(cursor)
                }
                Stream::Rebaseline => None,
                _ => return None,
            };
            (
                Query::Changes(after),
                ChannelRequest::Subscribe {
                    channel_id: channel.clone(),
                    after: after.map(|sequence| ChannelCursor {
                        channel_id: channel.clone(),
                        sequence,
                    }),
                    limit: PAGE,
                    wait_ms: 0,
                    supports_questions: true,
                },
            )
        };
        Some((
            JobKind::QuestionObservation {
                epoch,
                observation: Observation {
                    channel: channel.clone(),
                    advertised,
                    query,
                },
            },
            Job::Request(request),
        ))
    }

    fn apply_changes(
        &mut self,
        channel: &ChannelId,
        advertised: u64,
        after: Option<u64>,
        entries: &VecDeque<view::Entry>,
        result: Result<Completion>,
    ) -> Result<()> {
        let response = match result {
            Err(error)
                if after.is_some()
                    && error.root_cause().to_string()
                        == "channel cursor is ahead of the change stream" =>
            {
                self.stream = Stream::Rebaseline;
                return Ok(());
            }
            result => result?,
        };
        let Completion::Response(ChannelResponse::Changes {
            cursor,
            changes,
            more,
            status,
        }) = response
        else {
            bail!("channel question changes are unavailable");
        };
        ensure!(
            cursor.channel_id == *channel,
            "question change page was for another channel"
        );
        ensure!(
            !more || status == ChannelSubscriptionStatus::Active,
            "a closed question stream cannot have more changes"
        );
        if let Some(after) = after {
            ensure!(
                cursor.sequence > after && (more || cursor.sequence >= advertised),
                "question change page did not reach its advertised position"
            );
            let mut last = after;
            for change in &changes {
                ensure!(
                    change.sequence > last && change.sequence <= cursor.sequence,
                    "question change page has invalid positions"
                );
                ensure!(
                    (change.kind == ChannelChangeKind::Question) == change.message_id.is_some(),
                    "question change page has invalid post identities"
                );
                last = change.sequence;
            }
            for change in changes {
                let Some(id) = change.message_id else {
                    continue;
                };
                if let Some(entry) = entries.iter().find(|entry| {
                    entry.message.message.id == id
                        && entry
                            .message
                            .question_form
                            .as_ref()
                            .is_some_and(|form| form.revision < change.sequence)
                }) {
                    self.queue(
                        questions::Target {
                            id,
                            sequence: entry.sequence(),
                        },
                        change.sequence,
                        None,
                    );
                }
            }
        } else {
            let recovery = matches!(self.stream, Stream::Rebaseline);
            ensure!(
                !more && changes.is_empty() && (recovery || cursor.sequence >= advertised),
                "invalid fresh question baseline"
            );
            // Read after obtaining the new baseline. Any later changes remain
            // discoverable from the returned cursor, regardless of when the catalog wakes.
            for entry in entries.iter().filter(|entry| {
                entry
                    .message
                    .question_form
                    .as_ref()
                    .is_some_and(|form| recovery || form.revision < cursor.sequence)
            }) {
                self.queue(target_for(entry), 0, None);
            }
        }
        self.stream = Stream::At(cursor.sequence);
        self.stream_failed_at = None;
        Ok(())
    }
}

impl Chat {
    /// Check an exact form once, including after a lost write receipt with no catalog change.
    pub(super) fn refresh_question(&mut self, channel: &ChannelId, target: questions::Target) {
        if let Some(active) = self.active.as_mut().filter(|active| active.id == *channel) {
            active.history.question_sync.refresh(target);
        } else if let Some((_, history)) =
            self.recent_history.iter_mut().find(|(id, _)| id == channel)
        {
            history.question_sync.refresh(target);
        }
    }

    pub(super) fn complete_question_observation(
        &mut self,
        epoch: u64,
        observation: Observation,
        result: Result<Completion>,
    ) -> Option<Feedback> {
        let Observation {
            channel,
            advertised,
            query,
        } = observation;
        let active = self.active.as_mut().filter(|active| {
            self.epoch == epoch && active.id == channel && self.catalog.contains_key(&channel)
        })?;
        let history = &mut active.history;
        let attempt = Attempt { epoch, advertised };
        match query {
            Query::Changes(after) => {
                if history
                    .question_sync
                    .apply_changes(&channel, advertised, after, &history.entries, result)
                    .is_err()
                {
                    history.question_sync.stream_failed_at = Some(attempt);
                }
            }
            Query::Read(read) => {
                let index = history
                    .question_sync
                    .reads
                    .iter()
                    .position(|pending| pending.query == read)?;
                let entry_index = find_entry(&history.entries, &read.target);
                let current = entry_index
                    .and_then(|index| history.entries[index].message.question_form.as_deref());
                match exact_form(result, &read, current) {
                    Ok(form) => {
                        history.question_sync.reads.swap_remove(index);
                        self.questions
                            .reconcile(&channel, &read.target, &form.state, true);
                        if let Some(index) = entry_index
                            && current.is_none_or(|known| form.revision > known.revision)
                        {
                            history.replace_question(index, *form);
                        }
                    }
                    Err(error) if read.check.is_some() => {
                        let pending = &mut history.question_sync.reads[index];
                        pending.query.check = None;
                        pending.failed_at = Some(attempt);
                        self.questions.question_check_failed(
                            &channel,
                            &read.target,
                            error_text(&error),
                        );
                    }
                    Err(_) => history.question_sync.reads[index].failed_at = Some(attempt),
                }
            }
        }
        self.redraw();
        None
    }

    pub(super) fn jump_to_question(&mut self, target: questions::Target, from_answer: Option<u64>) {
        let known_tail = self
            .summary()
            .map_or(target.sequence, |summary| summary.last_sequence);
        let Some(active) = &mut self.active else {
            return;
        };
        let history = &mut active.history;
        let pending_page = self
            .pending
            .values()
            .any(|kind| matches!(kind, JobKind::History { epoch, .. } if *epoch == self.epoch));
        if !pending_page
            && let Some(index) = find_entry(&history.entries, &target)
            && is_question_destination(&history.entries[index], history, from_answer)
        {
            history.load = None;
            history.error = None;
            history.pause_at(target.sequence, known_tail);
            self.paint.invalidate_hits();
            self.paint.queue_question_reveal(target.sequence);
        } else {
            history.load = Some(Load::QuestionJump {
                message: target.id,
                sequence: target.sequence,
                known_tail,
                from_answer,
            });
        }
        self.redraw();
    }

    pub(super) fn cancel_question_jump(&mut self) {
        if let Some(active) = &mut self.active
            && matches!(active.history.load, Some(Load::QuestionJump { .. }))
        {
            active.history.load = None;
        }
    }

    pub(super) fn complete_history(
        &mut self,
        epoch: u64,
        load: Load,
        result: Result<Completion>,
    ) -> Option<Feedback> {
        let active = self
            .active
            .as_mut()
            .filter(|active| epoch == self.epoch && self.catalog.contains_key(&active.id))?;
        let history = &mut active.history;
        let current_jump = matches!(history.load, Some(Load::QuestionJump { .. }));
        let is_jump = matches!(load, Load::QuestionJump { .. });
        let current = history.load.as_ref() == Some(&load);
        if current_jump != is_jump || is_jump && !current {
            return None;
        }
        if current {
            // Repeated scrolling can queue the same boundary before this page arrives.
            history.load = None;
        }
        let result = result.and_then(|completion| {
            let Completion::History {
                mut entries,
                older,
                cursor,
                supports_attachment_spans,
            } = completion
            else {
                bail!("unexpected history response");
            };
            History::verify_page(&active.id, &load, &cursor, &entries)?;
            history.keep_newer_questions(&mut entries);
            if let Load::QuestionJump {
                message,
                sequence,
                from_answer,
                ..
            } = &load
            {
                ensure!(
                    entries.first().is_some_and(|entry| {
                        entry.message.message.id == *message
                            && entry.sequence() == *sequence
                            && is_question_destination(entry, history, *from_answer)
                    }),
                    "history didn't contain the exact form and its expected state"
                );
            }
            Ok((entries, older, cursor.sequence, supports_attachment_spans))
        });
        let feedback = match result {
            Ok((entries, older, cursor, attachment_support)) => {
                self.attachment_span_support =
                    AttachmentSpanSupport::from_advertisement(attachment_support);
                for entry in &entries {
                    if let Some(form) = &entry.message.question_form {
                        self.questions.reconcile(
                            &active.id,
                            &target_for(entry),
                            &form.state,
                            false,
                        );
                    }
                }
                let reveal = match load {
                    Load::QuestionJump { sequence, .. } => Some(sequence),
                    _ => None,
                };
                history.apply(load, entries, older, cursor);
                if let Some(sequence) = reveal {
                    self.paint.invalidate_hits();
                    self.paint.queue_question_reveal(sequence);
                }
                None
            }
            Err(error) => {
                let reason = error_text(&error);
                if let Load::QuestionJump {
                    message,
                    sequence,
                    from_answer,
                    ..
                } = load
                {
                    if let Some(entry) = from_answer.and_then(|answer| {
                        history.entries.iter_mut().find(|entry| {
                            entry.sequence() == answer && answer_links_to(entry, &message, sequence)
                        })
                    }) {
                        entry.show_answer_details();
                    }
                    if self.questions.focus == Some(questions::Focus::Form(sequence)) {
                        self.questions.release_focus();
                    }
                    Some(Feedback::Toast(format!(
                        "Couldn't show the original form: {reason}"
                    )))
                } else {
                    history.error = Some(reason);
                    None
                }
            }
        };
        self.redraw();
        feedback
    }
}

impl History {
    pub(super) fn replace_question(&mut self, index: usize, form: QuestionForm) -> bool {
        let entry = &mut self.entries[index];
        let before = entry.message.content_bytes();
        if !entry.replace_question(form) {
            return false;
        }
        self.bytes = self.bytes - before + entry.message.content_bytes();
        self.trim(false);
        true
    }

    fn verify_page(
        channel: &ChannelId,
        load: &Load,
        cursor: &ChannelCursor,
        entries: &[view::Entry],
    ) -> Result<()> {
        ensure!(
            cursor.channel_id == *channel,
            "history page was for another channel"
        );
        let (mut lower, upper) = match *load {
            Load::Older(sequence) => (0, sequence.saturating_sub(1)),
            Load::Newer(sequence) => (sequence, u64::MAX),
            Load::Jump { sequence, .. } | Load::QuestionJump { sequence, .. } => {
                (sequence.saturating_sub(1), u64::MAX)
            }
            Load::Latest => (0, u64::MAX),
        };
        for entry in entries {
            let sequence = entry.sequence();
            ensure!(
                sequence > lower && sequence <= upper,
                "history page has invalid post positions"
            );
            lower = sequence;
            ensure!(
                entry
                    .message
                    .question_form
                    .as_ref()
                    .is_none_or(|form| form.revision <= cursor.sequence),
                "history page has a form newer than its snapshot"
            );
        }
        Ok(())
    }

    fn keep_newer_questions(&self, entries: &mut [view::Entry]) {
        let mut existing = self.entries.iter().peekable();
        for entry in entries
            .iter_mut()
            .filter(|entry| entry.message.question_form.is_some())
        {
            while existing
                .peek()
                .is_some_and(|known| known.sequence() < entry.sequence())
            {
                existing.next();
            }
            if let Some(known) = existing.peek()
                && known.sequence() == entry.sequence()
                && known.message.message.id == entry.message.message.id
                && let Some(form) = &known.message.question_form
                && entry
                    .message
                    .question_form
                    .as_ref()
                    .is_some_and(|incoming| incoming.revision < form.revision)
            {
                entry.replace_question(form.as_ref().clone());
            }
        }
    }
}

fn find_entry(entries: &VecDeque<view::Entry>, target: &questions::Target) -> Option<usize> {
    entries
        .binary_search_by_key(&target.sequence, view::Entry::sequence)
        .ok()
        .filter(|&index| entries[index].message.message.id == target.id)
}

fn target_for(entry: &view::Entry) -> questions::Target {
    questions::Target {
        sequence: entry.sequence(),
        id: entry.message.message.id.clone(),
    }
}

fn is_question_destination(
    entry: &view::Entry,
    history: &History,
    from_answer: Option<u64>,
) -> bool {
    let Some(form) = &entry.message.question_form else {
        return false;
    };
    let Some(sequence) = from_answer else {
        return true;
    };
    let Some(answer) = history
        .entries
        .iter()
        .find(|entry| entry.sequence() == sequence)
    else {
        return false;
    };
    answer_links_to(answer, &entry.message.message.id, entry.sequence())
        && matches!(&form.state, QuestionState::Answered { answer_id, .. }
            if answer_id == &answer.message.message.id)
}

fn answer_links_to(entry: &view::Entry, message: &MessageId, sequence: u64) -> bool {
    entry
        .message
        .question_answer
        .as_ref()
        .is_some_and(|link| link.question_sequence == sequence && link.question == *message)
}

fn exact_form(
    result: Result<Completion>,
    read: &Read,
    current: Option<&QuestionForm>,
) -> Result<Box<QuestionForm>> {
    let Completion::Response(ChannelResponse::Message { message }) = result? else {
        bail!("unexpected question read response");
    };
    // The channel is scoped by the request; Message echoes only the post identity.
    ensure!(
        message.message.id == read.target.id && message.message.sequence == read.target.sequence,
        "question read response was for another post"
    );
    let form = message
        .question_form
        .ok_or_else(|| anyhow::anyhow!("original form is unavailable"))?;
    ensure!(
        form.revision >= read.min_revision
            && current.is_none_or(|known| {
                form.as_ref() == known
                    || form.revision > known.revision
                        && form.fallback_start == known.fallback_start
                        && form.questions == known.questions
            }),
        "question read returned stale or inconsistent state"
    );
    Ok(form)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::chat::tests::{open_chat, posted};
    use bkpr_protocol::{ColorSource, Size};
    use bkpr_tui_framework::{Rect, Theme};

    fn plain(sequence: u64, text: &str) -> ChannelMessage {
        ChannelMessage {
            message: posted(sequence),
            text: text.into(),
            attachments: Vec::new(),
            attachment_spans: Vec::new(),
            current_delegation: None,
            author_harness: None,
            author_model: None,
            question_form: None,
            question_answer: None,
        }
    }

    fn form(sequence: u64, rev: u64, state: QuestionState) -> ChannelMessage {
        let mut message = plain(sequence, "");
        message.message.author = Participant {
            id: ParticipantId("mira".into()),
            kind: ParticipantKind::Agent,
            display_name: "Mira".into(),
        };
        message.message.intent = PostIntent::Question;
        let questions = vec![Question {
            id: "move".into(),
            ask: "Should the banner move?".into(),
            kind: QuestionKind::YesNo,
            options: Vec::new(),
            other: true,
            optional: false,
        }];
        let (text, fallback_start) = Question::append_markdown(&questions, "One thing:").unwrap();
        message.text = text;
        message.question_form = Some(Box::new(QuestionForm {
            questions,
            fallback_start,
            state,
            revision: rev,
            author_departed: false,
        }));
        message
    }

    fn target(sequence: u64) -> questions::Target {
        questions::Target {
            id: posted(sequence).id,
            sequence,
        }
    }

    fn answer(sequence: u64, original: &questions::Target) -> ChannelMessage {
        let mut message = plain(sequence, "Move the banner above the composer.");
        message.message.reply_to = Some(original.id.clone());
        message.question_answer = Some(Box::new(AnsweredQuestion {
            question: original.id.clone(),
            question_sequence: original.sequence,
            asker: form(original.sequence, 0, QuestionState::Open)
                .message
                .author,
            answers: QuestionAnswers::new(),
        }));
        message
    }

    fn next(chat: &mut Chat) -> (String, ChannelRequest) {
        let Some((kind, Job::Request(request))) = chat.next_job(false) else {
            panic!("expected a channel observation");
        };
        (chat.track(kind), request)
    }

    fn page(channel: &ChannelId, cursor: u64, messages: Vec<ChannelMessage>) -> Result<Completion> {
        Ok(Completion::History {
            entries: messages
                .into_iter()
                .map(|message| view::Entry::new(CopyAction::Save, message))
                .collect(),
            older: true,
            cursor: ChannelCursor {
                channel_id: channel.clone(),
                sequence: cursor,
            },
            supports_attachment_spans: false,
        })
    }

    fn change_page(
        channel: &ChannelId,
        cursor: u64,
        more: bool,
        changes: Vec<ChannelChange>,
    ) -> Result<Completion> {
        Ok(Completion::Response(ChannelResponse::Changes {
            cursor: ChannelCursor {
                channel_id: channel.clone(),
                sequence: cursor,
            },
            changes,
            more,
            status: ChannelSubscriptionStatus::Active,
        }))
    }

    fn changes(
        channel: &ChannelId,
        cursor: u64,
        more: bool,
        found: &[(u64, u64)],
    ) -> Result<Completion> {
        change_page(
            channel,
            cursor,
            more,
            found
                .iter()
                .map(|&(revision, post)| ChannelChange {
                    sequence: revision,
                    kind: ChannelChangeKind::Question,
                    message_id: Some(posted(post).id),
                })
                .collect(),
        )
    }

    fn message(message: ChannelMessage) -> Result<Completion> {
        Ok(Completion::Response(ChannelResponse::Message {
            message: Box::new(message),
        }))
    }

    fn screen(chat: &mut Chat) -> String {
        let size = Size {
            cols: 108,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        };
        let theme = Theme::default();
        chat.paint(
            Rect {
                x: 0,
                y: 0,
                width: size.cols,
                height: size.rows,
            },
            size,
            &theme,
            false,
            false,
            true,
            [ColorSource::Default; 3],
        );
        let graphics = crate::chrome_graphics::ChromeGraphics::new(None).unwrap();
        chat.paint_buttons(
            &mut bkpr_tui_framework::graphics_frame(size),
            &theme,
            &graphics,
        );
        chat.surface()
            .frame
            .rows
            .iter()
            .flat_map(|row| row.cells.iter().map(|cell| cell.text.as_str()))
            .collect()
    }

    #[test]
    fn unloaded_answer_link_reaches_the_exact_form_and_keeps_the_composer_draft() {
        let (mut chat, channel) = open_chat();
        let original = target(3);
        let answer = answer(12, &original);
        let state = QuestionState::Answered {
            answer_id: answer.message.id.clone(),
            at_ms: 10,
            answers: QuestionAnswers::new(),
        };
        let (key, _) = next(&mut chat);
        chat.complete(&key, page(&channel, 15, vec![answer]));
        chat.draft().unwrap().insert("unsent composer text", true);
        chat.jump_to_question(original, Some(12));
        let (key, request) = next(&mut chat);
        assert!(matches!(
            request,
            ChannelRequest::History { after: Some(2), .. }
        ));
        chat.complete(
            &key,
            page(
                &channel,
                15,
                vec![form(3, 15, state), plain(4, "Nearby post")],
            ),
        );
        let history = &chat.active.as_ref().unwrap().history;
        assert!(matches!(history.anchor, Some(Anchor { sequence: 3, .. })));
        assert_eq!(history.paused_at, Some(12));
        let painted = screen(&mut chat);
        assert!(painted.contains("Should the banner move?"));
        assert!(painted.contains("unsent composer text"));
    }

    #[test]
    fn wrong_form_at_the_answer_link_sequence_keeps_history_and_opens_fallback() {
        let (mut chat, channel) = open_chat();
        let original = target(3);
        let answer = answer(12, &original);
        let state = QuestionState::Answered {
            answer_id: answer.message.id.clone(),
            at_ms: 10,
            answers: QuestionAnswers::new(),
        };
        let (key, _) = next(&mut chat);
        chat.complete(
            &key,
            page(&channel, 15, vec![plain(11, "Retained post"), answer]),
        );
        assert!(!screen(&mut chat).contains("Move the banner above the composer."));
        chat.jump_to_question(original, Some(12));
        let (key, request) = next(&mut chat);
        assert!(matches!(
            request,
            ChannelRequest::History { after: Some(2), .. }
        ));
        let mut wrong = form(3, 15, state);
        wrong.message.id = MessageId("wrong-form-at-the-right-sequence".into());
        let feedback = chat.complete(&key, page(&channel, 15, vec![wrong]));
        assert!(matches!(feedback, Some(Feedback::Toast(text)) if text.contains("original form")));
        let painted = screen(&mut chat);
        assert!(painted.contains("Question unavailable"));
        assert!(painted.contains("Move the banner above the composer."));
        assert!(painted.contains("Retained post"));
    }

    #[test]
    fn an_exact_jump_cannot_land_after_the_reader_cancels_it() {
        let (mut chat, channel) = open_chat();
        let original = target(3);
        let (key, _) = next(&mut chat);
        chat.complete(&key, page(&channel, 15, vec![plain(12, "Current view")]));
        chat.jump_to_question(original, None);
        let (key, _) = next(&mut chat);
        chat.cancel_question_jump();
        assert!(
            chat.complete(
                &key,
                page(&channel, 15, vec![form(3, 0, QuestionState::Open)]),
            )
            .is_none()
        );
        let painted = screen(&mut chat);
        assert!(painted.contains("Current view"));
        assert!(!painted.contains("Should the banner move?"));
    }

    #[test]
    fn pagination_does_not_skip_changes_to_retained_forms() {
        let (mut chat, channel) = open_chat();
        let (key, _) = next(&mut chat);
        chat.complete(
            &key,
            page(&channel, 12, vec![form(12, 0, QuestionState::Open)]),
        );
        chat.active.as_mut().unwrap().history.load = Some(Load::Older(12));
        let (key, _) = next(&mut chat);
        chat.catalog.get_mut(&channel).unwrap().question_change = 17;
        chat.complete(
            &key,
            page(&channel, 17, vec![form(4, 17, QuestionState::Open)]),
        );

        let (key, req) = next(&mut chat);
        assert!(matches!(
            req,
            ChannelRequest::Subscribe {
                after: Some(ChannelCursor { sequence: 12, .. }),
                supports_questions: true,
                wait_ms: 0,
                ..
            }
        ));
        chat.complete(&key, changes(&channel, 15, true, &[(15, 12)]));
        let (key, req) = next(&mut chat);
        assert!(matches!(
            req,
            ChannelRequest::Read { message_id, supports_questions: true, .. }
                if message_id == target(12).id
        ));
        chat.catalog.get_mut(&channel).unwrap().question_change = 18;
        chat.complete(
            &key,
            message(form(12, 15, QuestionState::Dismissed { at_ms: 50 })),
        );
        let (key, req) = next(&mut chat);
        assert!(matches!(
            req,
            ChannelRequest::Subscribe {
                after: Some(ChannelCursor { sequence: 15, .. }),
                ..
            }
        ));
        chat.complete(
            &key,
            changes(&channel, 18, false, &[(16, 8), (17, 4), (18, 12)]),
        );
        let (key, _) = next(&mut chat);
        let mut updated = form(12, 18, QuestionState::Dismissed { at_ms: 50 });
        updated.question_form.as_mut().unwrap().author_departed = true;
        chat.complete(&key, message(updated));
        let entries = &chat.active.as_ref().unwrap().history.entries;
        assert_eq!(
            entries[0].message.question_form.as_ref().unwrap().revision,
            17
        );
        let state = entries[1].message.question_form.as_ref().unwrap();
        assert_eq!(state.state, QuestionState::Dismissed { at_ms: 50 });
        assert!(state.author_departed);
        assert!(chat.next_job(false).is_none());
    }

    #[test]
    fn a_long_gap_uses_the_cheaper_request_path() {
        const BASELINE: u64 = 100;
        const SETTLED: u64 = BASELINE + 2_000 + 1;
        let pages = (SETTLED - BASELINE).div_ceil(u64::from(PAGE));
        for retained in [1, pages + 1] {
            let (mut chat, channel) = open_chat();
            chat.catalog.get_mut(&channel).unwrap().last_sequence = retained;
            for last in (1..=retained).rev().step_by(usize::from(PAGE)) {
                let first = last.saturating_sub(u64::from(PAGE) - 1).max(1);
                let (key, request) = next(&mut chat);
                assert!(matches!(request, ChannelRequest::History { .. }));
                chat.complete(
                    &key,
                    page(
                        &channel,
                        BASELINE,
                        (first..=last)
                            .map(|post| form(post, post, QuestionState::Open))
                            .collect(),
                    ),
                );
                if first > 1 {
                    chat.active.as_mut().unwrap().history.load = Some(Load::Older(first));
                }
            }

            let changed = target(retained).id;
            let dismissed = QuestionState::Dismissed { at_ms: 50 };
            chat.catalog.get_mut(&channel).unwrap().question_change = SETTLED;
            let mut subscriptions = Vec::new();
            let mut reads = Vec::new();
            while let Some((kind, job)) = chat.next_job(false) {
                let Job::Request(request) = job else {
                    panic!("expected a channel observation");
                };
                assert!(subscriptions.len() + reads.len() <= pages as usize);
                let result = match request {
                    ChannelRequest::Subscribe {
                        channel_id,
                        after,
                        limit,
                        wait_ms: 0,
                        supports_questions: true,
                    } if channel_id == channel => {
                        let after = after.map(|cursor| {
                            assert_eq!(cursor.channel_id, channel);
                            cursor.sequence
                        });
                        subscriptions.push(after);
                        if let Some(after) = after {
                            let end = (after + u64::from(limit)).min(SETTLED);
                            let events = (after + 1..=end)
                                .map(|sequence| ChannelChange {
                                    sequence,
                                    kind: if sequence == SETTLED {
                                        ChannelChangeKind::Question
                                    } else {
                                        ChannelChangeKind::Settings
                                    },
                                    message_id: (sequence == SETTLED).then(|| changed.clone()),
                                })
                                .collect();
                            change_page(&channel, end, end < SETTLED, events)
                        } else {
                            changes(&channel, SETTLED, false, &[])
                        }
                    }
                    ChannelRequest::Read {
                        channel_id,
                        message_id,
                        supports_questions: true,
                        ..
                    } if channel_id == channel => {
                        reads.push(message_id);
                        message(form(retained, SETTLED, dismissed.clone()))
                    }
                    other => panic!("unexpected catch-up request: {other:?}"),
                };
                let key = chat.track(kind);
                chat.complete(&key, result);
            }

            assert_eq!(reads, [changed]);
            if retained == 1 {
                assert_eq!(subscriptions, [None]);
            } else {
                assert_eq!(subscriptions.len(), pages as usize);
                assert!(subscriptions.iter().all(Option::is_some));
            }
            let history = &chat.active.as_ref().unwrap().history;
            let latest = history.entries.back().unwrap();
            let updated = latest.message.question_form.as_ref().unwrap();
            assert_eq!(updated.state, dismissed);
            assert_eq!(updated.revision, SETTLED);
        }
    }

    #[test]
    fn a_fresh_baseline_preserves_checks_and_racing_changes() {
        const ADVERTISED: u64 = 12 + 2_000 + 1;
        const SETTLED: u64 = ADVERTISED + 1;
        const BASELINE: u64 = SETTLED + 1;
        const NEW_FORM_CHANGE: u64 = BASELINE + 1;
        const RETAINED_CHANGE: u64 = NEW_FORM_CHANGE + 1;

        let (mut chat, channel) = open_chat();
        let (key, _) = next(&mut chat);
        chat.complete(
            &key,
            page(&channel, 12, vec![form(12, 12, QuestionState::Open)]),
        );
        chat.catalog.get_mut(&channel).unwrap().question_change = ADVERTISED;

        let (key, request) = next(&mut chat);
        assert!(matches!(
            request,
            ChannelRequest::Subscribe { after: None, .. }
        ));
        chat.refresh_question(&channel, target(3));
        chat.complete(&key, changes(&channel, BASELINE, false, &[]));

        let (key, request) = next(&mut chat);
        assert!(
            matches!(request, ChannelRequest::Read { message_id, .. } if message_id == target(3).id)
        );
        chat.complete(&key, message(form(3, 10, QuestionState::Open)));

        let (key, request) = next(&mut chat);
        assert!(
            matches!(request, ChannelRequest::Read { message_id, .. } if message_id == target(12).id)
        );
        let summary = chat.catalog.get_mut(&channel).unwrap();
        summary.question_change = RETAINED_CHANGE;
        summary.last_sequence = 13;
        let dismissed = QuestionState::Dismissed { at_ms: 50 };
        chat.complete(&key, message(form(12, SETTLED, dismissed.clone())));

        let (key, request) = next(&mut chat);
        assert!(matches!(
            request,
            ChannelRequest::Subscribe {
                after: Some(ChannelCursor {
                    sequence: BASELINE,
                    ..
                }),
                ..
            }
        ));
        chat.complete(
            &key,
            changes(
                &channel,
                RETAINED_CHANGE,
                false,
                &[(NEW_FORM_CHANGE, 13), (RETAINED_CHANGE, 12)],
            ),
        );
        let (key, request) = next(&mut chat);
        assert!(
            matches!(request, ChannelRequest::Read { message_id, .. } if message_id == target(12).id)
        );
        let mut updated = form(12, RETAINED_CHANGE, dismissed.clone());
        updated.question_form.as_mut().unwrap().author_departed = true;
        chat.complete(&key, message(updated));

        let (key, request) = next(&mut chat);
        assert!(matches!(
            request,
            ChannelRequest::History {
                after: Some(12),
                ..
            }
        ));
        chat.complete(
            &key,
            page(
                &channel,
                RETAINED_CHANGE,
                vec![form(13, NEW_FORM_CHANGE, dismissed)],
            ),
        );
        let history = &chat.active.as_ref().unwrap().history;
        let retained = history.entries[0].message.question_form.as_ref().unwrap();
        let new = history.entries[1].message.question_form.as_ref().unwrap();
        assert_eq!(retained.revision, RETAINED_CHANGE);
        assert!(retained.author_departed);
        assert_eq!(new.revision, NEW_FORM_CHANGE);
        assert!(matches!(new.state, QuestionState::Dismissed { .. }));
        assert!(chat.next_job(false).is_none());
    }

    #[test]
    fn cursor_ahead_establishes_a_fresh_baseline_and_checks_retained_forms() {
        let (mut chat, channel) = open_chat();
        let (key, _) = next(&mut chat);
        chat.complete(
            &key,
            page(&channel, 20, vec![form(12, 0, QuestionState::Open)]),
        );
        chat.catalog.get_mut(&channel).unwrap().question_change = 23;
        let (key, _) = next(&mut chat);
        chat.complete(
            &key,
            Err(anyhow::anyhow!(
                "channel cursor is ahead of the change stream"
            )),
        );
        let (key, req) = next(&mut chat);
        assert!(matches!(req, ChannelRequest::Subscribe { after: None, .. }));
        chat.catalog.get_mut(&channel).unwrap().question_change = 15;
        chat.complete(&key, changes(&channel, 16, false, &[]));
        let (key, _) = next(&mut chat);
        chat.complete(
            &key,
            message(form(
                12,
                15,
                QuestionState::Withdrawn {
                    at_ms: 51,
                    reason: Some("No longer needed".into()),
                },
            )),
        );
        let entry = chat
            .active
            .as_ref()
            .unwrap()
            .history
            .entries
            .back()
            .unwrap();
        assert!(matches!(
            entry.message.question_form.as_ref().unwrap().state,
            QuestionState::Withdrawn { .. }
        ));
        assert!(chat.next_job(false).is_none());
    }

    #[test]
    fn an_exact_check_cannot_be_satisfied_by_an_older_request_or_another_post() {
        let (mut chat, channel) = open_chat();
        let (key, _) = next(&mut chat);
        chat.complete(
            &key,
            page(&channel, 12, vec![form(12, 0, QuestionState::Open)]),
        );
        chat.refresh_question(&channel, target(12));
        let (key, _) = next(&mut chat);
        chat.refresh_question(&channel, target(12));
        chat.complete(
            &key,
            message(form(12, 14, QuestionState::Dismissed { at_ms: 50 })),
        );
        let (key, _) = next(&mut chat);
        chat.complete(
            &key,
            message(form(11, 14, QuestionState::Dismissed { at_ms: 50 })),
        );
        let entry = chat
            .active
            .as_ref()
            .unwrap()
            .history
            .entries
            .back()
            .unwrap();
        assert_eq!(
            entry.message.question_form.as_ref().unwrap().state,
            QuestionState::Open
        );
        assert!(chat.next_job(false).is_none());
    }

    #[test]
    fn exact_read_cannot_reopen_a_form_at_a_newer_revision() {
        let (mut chat, channel) = open_chat();
        let (key, _) = next(&mut chat);
        let state = QuestionState::Dismissed { at_ms: 50 };
        chat.complete(&key, page(&channel, 15, vec![form(12, 15, state.clone())]));
        chat.refresh_question(&channel, target(12));
        let (key, _) = next(&mut chat);
        chat.complete(&key, message(form(12, 0, QuestionState::Open)));
        let retained = chat.active.as_ref().unwrap().history.entries[0]
            .message
            .question_form
            .as_ref()
            .unwrap();
        assert_eq!(retained.state, state);
        assert_eq!(retained.revision, 15);
    }
}
