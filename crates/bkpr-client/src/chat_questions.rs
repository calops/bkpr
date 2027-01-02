//! Attachment-local question interaction, distinct from composer drafts and daemon state.

use super::{Chat, Effect, Feedback, Hit, Job, JobKind, transport};
use crate::keyguide::{self, Action, ChatAction, Context, HistoryAction, Navigation};
use bkpr_protocol::channels::{
    AnswerError, ChannelId, ChannelRequest, ChannelSummary, MAX_POST_BYTES, MAX_QUESTIONS,
    MessageId, OpenQuestions, QuestionAction, QuestionAnswer, QuestionAnswers, QuestionForm,
    QuestionKind, QuestionReceipt, QuestionState,
};
use bkpr_protocol::{KeyAction, KeyEvent, MouseAction, MouseButton};
use bkpr_tui_framework::{EditAction, Role, TextInput, button::Choice, form};
use std::collections::HashMap;

/// Exact immutable form identity within the selected channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct Target {
    pub(super) sequence: u64,
    pub(super) id: MessageId,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Focus {
    Form(u64),
    Answer(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Control {
    Choice(usize, usize),
    Other(usize),
    Input(usize),
    Dismiss,
    AnswerAnyway,
    Send,
    Check,
    Retry,
}

#[derive(Default)]
pub(super) struct State {
    drafts: HashMap<ChannelId, HashMap<MessageId, Draft>>,
    pub(super) focus: Option<Focus>,
    pub(super) interaction: form::Interaction<Control>,
    pub(super) pointer_form: Option<u64>,
    focus_epoch: u64,
    composer_guarded: bool,
    refocused_by_enter: bool,
    transition_click: Option<TransitionClick>,
}

struct TransitionClick {
    owner: u64,
    sequence: u64,
    point: (u16, u16),
    from: Control,
}

impl TransitionClick {
    fn blocks(&self, control: Control, instant: bool) -> bool {
        match (self.from, control) {
            (Control::Dismiss, Control::AnswerAnyway) | (Control::AnswerAnyway, Control::Send) => {
                true
            }
            (Control::AnswerAnyway, Control::Choice(..)) => instant,
            _ => false,
        }
    }
}

impl State {
    pub(super) fn draft(&self, channel: &ChannelId, message: &MessageId) -> Option<&Draft> {
        self.drafts.get(channel)?.get(message)
    }

    pub(super) fn edit(
        &mut self,
        channel: &ChannelId,
        target: &Target,
        form: &QuestionForm,
    ) -> &mut Draft {
        self.drafts
            .entry(channel.clone())
            .or_default()
            .entry(target.id.clone())
            .or_insert_with(|| Draft::new(form, target.clone()))
    }

    pub(super) fn draft_mut(&mut self, channel: &ChannelId, target: &Target) -> Option<&mut Draft> {
        self.drafts.get_mut(channel)?.get_mut(&target.id)
    }

    pub(super) fn unknown_targets(&self, channel: &ChannelId) -> impl Iterator<Item = &Target> {
        self.drafts
            .get(channel)
            .into_iter()
            .flat_map(|drafts| drafts.values())
            .filter(|draft| matches!(draft.flight, Some(Flight::Checking(_))))
            .map(|draft| &draft.target)
    }

    pub(super) fn question_check_failed(
        &mut self,
        channel: &ChannelId,
        target: &Target,
        error: String,
    ) {
        if let Some(draft) = self.draft_mut(channel, target) {
            draft.check_failed(error);
        }
    }

    pub(super) fn has_unknown(&self) -> bool {
        self.drafts.values().any(|drafts| {
            drafts.values().any(|draft| {
                matches!(
                    draft.flight,
                    Some(
                        Flight::Pending(_, true)
                            | Flight::Checking(_)
                            | Flight::Unverified(_)
                            | Flight::Ready(_)
                    )
                )
            })
        })
    }

    pub(super) fn remove_channel(&mut self, channel: &ChannelId) {
        self.drafts.remove(channel);
    }

    pub(super) fn cancel_pointer(&mut self) {
        self.interaction.cancel_pointer();
        self.pointer_form = None;
    }

    pub(super) fn release_focus(&mut self) {
        self.focus_epoch = self.focus_epoch.wrapping_add(1);
        self.focus = None;
        self.interaction.focused = None;
        self.refocused_by_enter = false;
        self.cancel_pointer();
        self.resume_composer();
    }

    pub(super) fn composer_guarded(&self) -> bool {
        self.composer_guarded
    }

    pub(super) fn resume_composer(&mut self) {
        self.composer_guarded = false;
    }

    pub(super) fn reconcile(
        &mut self,
        channel: &ChannelId,
        target: &Target,
        state: &QuestionState,
        checked: bool,
    ) {
        let Some(drafts) = self.drafts.get_mut(channel) else {
            return;
        };
        if matches!(
            state,
            QuestionState::Answered { .. } | QuestionState::Withdrawn { .. }
        ) {
            drafts.remove(&target.id);
            if drafts.is_empty() {
                self.drafts.remove(channel);
            }
        } else if checked && let Some(draft) = drafts.get_mut(&target.id) {
            draft.checked(state);
        }
    }
}

struct Field {
    selected: u16,
    other: bool,
    text: TextInput,
}

impl Default for Field {
    fn default() -> Self {
        Self {
            selected: 0,
            other: false,
            text: TextInput::multiline(MAX_POST_BYTES),
        }
    }
}

pub(super) struct Submission {
    key: String,
    action: QuestionAction,
}

impl Submission {
    pub(super) fn request(&self, channel: &ChannelId, target: &Target) -> ChannelRequest {
        ChannelRequest::ResolveQuestion {
            channel_id: channel.clone(),
            message_id: target.id.clone(),
            idempotency_key: self.key.clone(),
            action: self.action.clone(),
        }
    }
}

enum Flight {
    Pending(Submission, bool),
    Checking(Submission),
    Unverified(Submission),
    Ready(Submission),
}

pub(super) struct Draft {
    target: Target,
    fields: Vec<Field>,
    anyway: bool,
    revision: u64,
    validation: Result<(), AnswerError>,
    flight: Option<Flight>,
    error: Option<String>,
}

impl Draft {
    fn new(form: &QuestionForm, target: Target) -> Self {
        Self {
            target,
            fields: (0..form.questions.len())
                .map(|_| Field::default())
                .collect(),
            anyway: false,
            revision: 1,
            validation: form.validate_answers(&QuestionAnswers::default()),
            flight: None,
            error: None,
        }
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    fn editable(&self, form: &QuestionForm) -> bool {
        self.flight.is_none()
            && match form.state {
                QuestionState::Open => true,
                QuestionState::Dismissed { .. } => self.anyway,
                _ => false,
            }
    }

    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn content_changed(&mut self, form: &QuestionForm) {
        self.validation = self
            .answers(form)
            .and_then(|answers| form.validate_answers(&answers));
        self.error = None;
        self.changed();
    }

    fn answers(&self, form: &QuestionForm) -> Result<QuestionAnswers, AnswerError> {
        let mut answers = QuestionAnswers::new();
        for (question, field) in form.questions.iter().zip(&self.fields) {
            let selected: Vec<_> = question
                .choices()
                .enumerate()
                .filter(|(index, _)| field.selected & (1 << index) != 0)
                .map(|(_, label)| label.to_owned())
                .collect();
            let typed = !field.text.value.trim().is_empty();
            if field.other && !typed {
                return Err(AnswerError::Incomplete);
            }
            let text =
                (question.kind == QuestionKind::Text && typed).then(|| field.text.value.clone());
            let other = (field.other && typed).then(|| field.text.value.clone());
            if !selected.is_empty() || text.is_some() || other.is_some() {
                answers.insert(
                    question.id.clone(),
                    QuestionAnswer {
                        selected,
                        other,
                        text,
                    },
                );
            }
        }
        Ok(answers)
    }

    fn answer(&self, form: &QuestionForm) -> Option<QuestionAction> {
        self.validation.as_ref().ok()?;
        let answers = self.answers(form).ok()?;
        Some(QuestionAction::Answer { answers })
    }

    fn input(&mut self, form: &QuestionForm, index: usize) -> Option<&mut TextInput> {
        if !self.editable(form) {
            return None;
        }
        let question = form.questions.get(index)?;
        let field = self.fields.get_mut(index)?;
        (question.kind == QuestionKind::Text || field.other).then_some(&mut field.text)
    }

    pub(super) fn insert(&mut self, form: &QuestionForm, index: usize, value: &str) {
        if let Some(input) = self.input(form, index) {
            if input.insert(value) {
                self.content_changed(form);
            } else if input.error().is_some() {
                self.changed();
            }
        }
    }

    pub(super) fn move_cursor(&mut self, form: &QuestionForm, index: usize, byte: usize) {
        if let Some(input) = self.input(form, index) {
            input.set_cursor_with_atomic_ranges(byte, std::iter::empty());
        }
    }

    pub(super) fn edit_input(&mut self, form: &QuestionForm, index: usize, action: EditAction) {
        if let Some(input) = self.input(form, index) {
            let was_error = input.error().is_some();
            if input.edit(action) {
                self.content_changed(form);
            } else if was_error != input.error().is_some() {
                self.changed();
            }
        }
    }

    pub(super) fn activate(&mut self, form: &QuestionForm, control: Control) -> Change {
        match control {
            Control::Retry if matches!(self.flight, Some(Flight::Ready(_))) => {
                let Some(Flight::Ready(submission)) = self.flight.take() else {
                    unreachable!()
                };
                self.flight = Some(Flight::Pending(submission, true));
                self.changed();
                return Change::Submit;
            }
            Control::Check if matches!(self.flight, Some(Flight::Unverified(_))) => {
                self.checking();
                return Change::Check;
            }
            Control::AnswerAnyway
                if self.flight.is_none()
                    && matches!(form.state, QuestionState::Dismissed { .. }) =>
            {
                self.anyway = true;
                self.error = None;
                self.changed();
                return Change::FocusFirst;
            }
            _ if !self.editable(form) => return Change::None,
            _ => {}
        }
        match control {
            Control::Choice(index, option) => {
                let Some(question) = form.questions.get(index) else {
                    return Change::None;
                };
                if question.choices().nth(option).is_none() {
                    return Change::None;
                }
                let field = &mut self.fields[index];
                let bit = 1 << option;
                if question.kind == QuestionKind::Many {
                    field.selected ^= bit;
                } else {
                    field.selected = if question.optional && !instant(form) && field.selected == bit
                    {
                        0
                    } else {
                        bit
                    };
                    field.other = false;
                }
                self.content_changed(form);
                if instant(form)
                    && let Some(action) = self.answer(form)
                {
                    return self.begin(action);
                }
                Change::None
            }
            Control::Other(index) => {
                let Some(question) = form.questions.get(index) else {
                    return Change::None;
                };
                if !question.other || question.kind == QuestionKind::Text {
                    return Change::None;
                }
                let field = &mut self.fields[index];
                field.other = !field.other;
                if field.other && question.kind != QuestionKind::Many {
                    field.selected = 0;
                }
                let focus = field.other;
                self.content_changed(form);
                if focus {
                    Change::FocusInput(index)
                } else {
                    Change::None
                }
            }
            Control::Dismiss if form.state == QuestionState::Open => {
                self.begin(QuestionAction::Dismiss {})
            }
            Control::Send => self
                .answer(form)
                .map_or(Change::None, |action| self.begin(action)),
            _ => Change::None,
        }
    }

    fn begin(&mut self, action: QuestionAction) -> Change {
        self.flight = Some(Flight::Pending(
            Submission {
                key: uuid::Uuid::new_v4().to_string(),
                action,
            },
            false,
        ));
        self.error = None;
        self.changed();
        Change::Submit
    }

    pub(super) fn pending(&self) -> Option<&Submission> {
        match &self.flight {
            Some(Flight::Pending(submission, _)) => Some(submission),
            _ => None,
        }
    }

    pub(super) fn fail(&mut self, error: String, unknown: bool) {
        if matches!(self.flight, Some(Flight::Pending(..)))
            && let Some(Flight::Pending(submission, retry)) = self.flight.take()
        {
            self.flight = if unknown {
                Some(Flight::Checking(submission))
            } else if retry {
                Some(Flight::Unverified(submission))
            } else {
                None
            };
            self.error = Some(if retry && !unknown {
                format!("Retry rejected: {error} · original outcome unknown")
            } else {
                error
            });
            self.changed();
        }
    }

    fn checking(&mut self) {
        if let Some(Flight::Unverified(submission)) = self.flight.take() {
            self.flight = Some(Flight::Checking(submission));
            self.error = None;
            self.changed();
        }
    }

    pub(super) fn check_failed(&mut self, error: String) {
        if matches!(self.flight, Some(Flight::Checking(_)))
            && let Some(Flight::Checking(submission)) = self.flight.take()
        {
            self.flight = Some(Flight::Unverified(submission));
            self.error = Some(error);
            self.changed();
        }
    }

    fn checked(&mut self, state: &QuestionState) {
        if let Some(Flight::Checking(submission)) = &self.flight {
            if matches!(state, QuestionState::Dismissed { .. })
                && submission.action == (QuestionAction::Dismiss {})
            {
                self.finish();
            } else if let Some(Flight::Checking(submission)) = self.flight.take() {
                self.flight = Some(Flight::Ready(submission));
                self.error = None;
                self.changed();
            }
        }
    }

    pub(super) fn finish(&mut self) {
        self.flight = None;
        self.error = None;
        self.anyway = false;
        self.changed();
    }
}

pub(super) enum Change {
    None,
    FocusFirst,
    FocusInput(usize),
    Submit,
    Check,
}

fn instant(form: &QuestionForm) -> bool {
    matches!(form.questions.as_slice(), [question] if question.kind == QuestionKind::YesNo)
}

fn action(
    id: Control,
    label: &'static str,
    enabled: bool,
    primary: bool,
) -> form::Action<'static, Control> {
    form::Action {
        id,
        label,
        enabled,
        selected: None,
        choice: if primary {
            Choice::Affirm
        } else {
            Choice::Cancel
        },
    }
}

pub(super) fn live_open_questions(channel: &ChannelSummary) -> Option<&OpenQuestions> {
    channel
        .open_questions
        .as_ref()
        .filter(|_| Chat::can_write(channel))
}

pub(super) fn attention_count(channel: &ChannelSummary) -> u32 {
    live_open_questions(channel)
        .filter(|open| open.needs_attention)
        .map_or(0, |open| open.count)
}

fn receipt_notice(receipt: &QuestionReceipt) -> Option<&'static str> {
    if !receipt.accepted {
        Some("The question was already resolved. Showing its current state.")
    } else if receipt.author_departed {
        Some("Saved. The asking agent has left.")
    } else if receipt.wake_count == 0 {
        Some("Saved. The agent wasn’t notified.")
    } else {
        None
    }
}

pub(super) fn count_label(count: u64) -> String {
    if count == 1 {
        "1 question".into()
    } else {
        format!("{count} questions")
    }
}

fn time(at_ms: u64) -> String {
    let minute = at_ms / 60_000 % 1_440;
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

pub(super) fn with_layout<R>(
    form: &QuestionForm,
    draft: Option<&Draft>,
    width: u16,
    writable: bool,
    use_layout: impl FnOnce(form::Inline<'_, Control>) -> R,
) -> R {
    use form::Row;
    let blank = TextInput::multiline(MAX_POST_BYTES);
    let flight = draft.and_then(|draft| draft.flight.as_ref());
    let editing = match form.state {
        QuestionState::Open => true,
        QuestionState::Dismissed { .. } => draft.is_some_and(|draft| draft.anyway),
        _ => false,
    };
    let enabled = editing && writable && flight.is_none();
    let answered = match &form.state {
        QuestionState::Answered { answers, .. } => Some(answers),
        _ => None,
    };
    let status = match &form.state {
        QuestionState::Open => None,
        QuestionState::Answered { at_ms, .. } => {
            Some((format!("You answered · {}", time(*at_ms)), Role::Success))
        }
        QuestionState::Dismissed { .. } if !editing => Some(("Dismissed".into(), Role::Muted)),
        QuestionState::Dismissed { .. } => None,
        QuestionState::Withdrawn { reason, .. } => Some((
            reason.as_ref().map_or_else(
                || "Withdrawn".into(),
                |reason| format!("Withdrawn · {reason}"),
            ),
            Role::Muted,
        )),
    };
    let mut yes_no = [None; MAX_QUESTIONS];
    for (index, question) in form.questions.iter().enumerate() {
        if question.kind == QuestionKind::YesNo {
            let field = draft.and_then(|draft| draft.fields.get(index));
            let instant = instant(form);
            let custom = field.is_some_and(|f| f.other);
            yes_no[index] = Some([
                form::Action {
                    selected: (!instant).then_some(field.is_some_and(|f| f.selected == 1)),
                    ..action(Control::Choice(index, 0), "Yes", enabled, instant)
                },
                form::Action {
                    selected: (!instant).then_some(field.is_some_and(|f| f.selected == 2)),
                    ..action(Control::Choice(index, 1), "No", enabled, false)
                },
                form::Action {
                    selected: Some(custom),
                    ..action(
                        Control::Other(index),
                        "Write something else",
                        enabled,
                        false,
                    )
                },
            ]);
        }
    }
    let mut footer = Vec::with_capacity(2);
    match flight {
        Some(Flight::Unverified(_)) => {
            footer.push(action(Control::Check, "Check status", writable, true))
        }
        Some(Flight::Ready(_)) => {
            footer.push(action(Control::Retry, "Retry same action", writable, true))
        }
        _ if editing => {
            if matches!(form.state, QuestionState::Open) {
                footer.push(action(Control::Dismiss, "Dismiss", enabled, false));
            }
            if !instant(form) || draft.is_some_and(|draft| draft.fields[0].other) {
                let ready = draft.map_or_else(
                    || form.questions.iter().all(|q| q.optional),
                    |draft| draft.validation.is_ok(),
                );
                footer.push(action(Control::Send, "Send answer", enabled && ready, true));
            }
        }
        _ if matches!(form.state, QuestionState::Dismissed { .. }) => {
            footer.push(action(
                Control::AnswerAnyway,
                "Answer anyway",
                writable,
                true,
            ));
        }
        _ => {}
    }
    let mut rows = Vec::new();
    let mut answer_anchored = false;
    for (index, question) in form.questions.iter().enumerate() {
        if index != 0 {
            rows.push(Row::Gap);
        }
        rows.push(Row::Text(&question.ask, Role::Title));
        if !editing {
            if let Some(answers) = answered {
                if let Some(answer) = answers.get(&question.id) {
                    let typed_lines = answer
                        .other
                        .as_deref()
                        .or(answer.text.as_deref())
                        .into_iter()
                        .flat_map(str::lines);
                    for line in answer
                        .selected
                        .iter()
                        .map(String::as_str)
                        .chain(typed_lines)
                    {
                        if !answer_anchored && !line.trim().is_empty() {
                            rows.push(Row::Anchor);
                            answer_anchored = true;
                        }
                        rows.push(if line.is_empty() {
                            Row::Gap
                        } else {
                            Row::Text(line, Role::Base)
                        });
                    }
                } else {
                    rows.push(Row::Text("No answer", Role::Muted));
                }
            }
            continue;
        }
        let field = draft.and_then(|draft| draft.fields.get(index));
        let other = field.is_some_and(|field| field.other);
        let radio = question.kind == QuestionKind::One;
        if question.optional {
            rows.push(Row::Text("Optional", Role::Muted));
        } else if question.kind == QuestionKind::Many {
            rows.push(Row::Text("Pick any", Role::Muted));
        }
        match question.kind {
            QuestionKind::YesNo => rows.push(Row::Actions(
                &yes_no[index].as_ref().expect("yes/no actions")[..2 + usize::from(question.other)],
            )),
            QuestionKind::Text => {}
            _ => {
                for (option, value) in question.options.iter().enumerate() {
                    rows.push(Row::Choice {
                        id: Control::Choice(index, option),
                        label: &value.label,
                        detail: value.detail.as_deref(),
                        radio,
                        selected: field.is_some_and(|f| f.selected & (1 << option) != 0),
                        enabled,
                    });
                }
                if question.other {
                    rows.push(Row::Choice {
                        id: Control::Other(index),
                        label: "Other…",
                        detail: None,
                        radio,
                        selected: other,
                        enabled,
                    });
                }
            }
        }
        if question.kind == QuestionKind::Text || other {
            let input = field.map_or(&blank, |field| &field.text);
            rows.push(Row::Input {
                id: Control::Input(index),
                input,
                min_rows: if other { 1 } else { 2 },
                enabled,
            });
            if let Some(error) = input.error() {
                rows.push(Row::Text(error, Role::Error));
            }
        }
    }
    if let Some((status, role)) = &status {
        if answered.is_some() && !answer_anchored {
            rows.push(Row::Anchor);
        }
        rows.push(Row::Text(status, *role));
    }
    if form.author_departed && (editing || matches!(form.state, QuestionState::Dismissed { .. })) {
        rows.push(Row::Text(
            "The asking agent has left. An answer is saved here without waking an agent.",
            Role::Muted,
        ));
    }
    let status = match flight {
        Some(Flight::Pending(..)) => Some(("Sending…", Role::Info)),
        Some(Flight::Checking(_)) => Some((
            "Submission outcome unknown · checking question status…",
            Role::Warning,
        )),
        Some(Flight::Ready(_)) => Some((
            "Submission not confirmed. You can retry the identical action.",
            Role::Warning,
        )),
        _ => None,
    };
    if let Some((status, role)) = status {
        rows.push(Row::Text(status, role));
    }
    let validation = draft
        .and_then(|d| d.validation.as_ref().err())
        .filter(|error| **error != AnswerError::Incomplete)
        .map(ToString::to_string);
    if let Some(error) = draft
        .and_then(|d| d.error.as_deref())
        .or(validation.as_deref())
    {
        rows.push(Row::Text(error, Role::Error));
    }
    if !footer.is_empty() {
        rows.push(Row::Gap);
        rows.push(Row::Actions(&footer));
    }
    use_layout(form::Inline::layout(width, rows))
}

impl Chat {
    pub(in crate::app) fn questions_focused(&self) -> bool {
        self.questions.focus.is_some()
    }

    pub(super) fn question_context(&self) -> Context {
        let Some(Focus::Form(sequence)) = self.questions.focus else {
            return Context::ChatQuestion;
        };
        let actionable = self.active.as_ref().is_some_and(|active| {
            active
                .history
                .entries
                .iter()
                .find(|entry| entry.sequence() == sequence)
                .is_some_and(|entry| {
                    let flight = self
                        .questions
                        .draft(&active.id, &entry.message.message.id)
                        .and_then(|draft| draft.flight.as_ref());
                    entry.message.question_form.as_ref().is_some_and(|form| {
                        !matches!(
                            form.state,
                            QuestionState::Answered { .. } | QuestionState::Withdrawn { .. }
                        ) && !matches!(flight, Some(Flight::Pending(..) | Flight::Checking(_)))
                    })
                })
        });
        if actionable && self.may_write(false) {
            Context::ChatQuestion
        } else {
            Context::ChatQuestionReview
        }
    }

    pub(in crate::app) fn blur_questions(&mut self) {
        if self.questions_focused() {
            self.cancel_question_jump();
            self.paint.clear_question_reveal();
            self.questions.release_focus();
            self.redraw();
        }
    }

    fn set_question_focus(&mut self, focus: Focus) {
        if self.questions.focus != Some(focus) {
            self.paint.clear_question_reveal();
            self.questions.release_focus();
            self.blur_file();
            if let Some(active) = &self.active
                && let Some(draft) = self.drafts.get_mut(&active.id)
            {
                draft.completion = None;
            }
            self.questions.focus = Some(focus);
        }
        self.redraw();
    }

    fn oldest_question(&self) -> Option<Target> {
        let open = live_open_questions(self.summary()?)?;
        Some(Target {
            sequence: open.oldest_sequence,
            id: open.oldest.clone(),
        })
    }

    pub(super) fn jump_oldest_question(&mut self, painted: bool) -> Effect {
        if let Some(target) = self.oldest_question()
            && (!painted || self.paint.oldest_question() == Some(&target))
        {
            self.set_question_focus(Focus::Form(target.sequence));
            self.jump_to_question(target, None);
            self.reveal_question_focus(None, false);
        }
        Effect::None
    }

    pub(super) fn follow_question_answer(&mut self, sequence: u64) -> Effect {
        let Some(answer) = self
            .active
            .as_ref()
            .and_then(|active| {
                active
                    .history
                    .entries
                    .iter()
                    .find(|entry| entry.sequence() == sequence)
            })
            .and_then(|entry| entry.message.question_answer.as_ref())
        else {
            return Effect::None;
        };
        let target = Target {
            sequence: answer.question_sequence,
            id: answer.question.clone(),
        };
        self.set_question_focus(Focus::Form(target.sequence));
        self.jump_to_question(target, Some(sequence));
        self.reveal_question_focus(None, false);
        Effect::None
    }

    pub(super) fn focus_question_answer(&mut self, backwards: bool) {
        let current = match self.questions.focus {
            Some(Focus::Answer(sequence)) => Some(sequence),
            _ => None,
        };
        let sequence = if backwards {
            self.paint
                .visible_answers()
                .filter(|sequence| current.is_none_or(|current| *sequence < current))
                .last()
                .or_else(|| self.paint.visible_answers().last())
        } else {
            self.paint
                .visible_answers()
                .find(|sequence| current.is_none_or(|current| *sequence > current))
                .or_else(|| self.paint.visible_answers().next())
        };
        if let Some(sequence) = sequence {
            self.set_question_focus(Focus::Answer(sequence));
        }
    }

    fn layout_question<R>(
        &self,
        sequence: u64,
        read_only: bool,
        use_layout: impl FnOnce(form::Inline<'_, Control>) -> R,
    ) -> Option<R> {
        let active = self.active.as_ref()?;
        let entry = active
            .history
            .entries
            .iter()
            .find(|entry| entry.sequence() == sequence)?;
        let form = entry.message.question_form.as_ref()?;
        let width = self.paint.question_width(sequence)?;
        let draft = self.questions.draft(&active.id, &entry.message.message.id);
        Some(with_layout(
            form,
            draft,
            width,
            self.may_write(read_only),
            use_layout,
        ))
    }

    fn reveal_question_focus(&mut self, control: Option<Control>, read_only: bool) {
        let Some(Focus::Form(sequence)) = self.questions.focus else {
            return;
        };
        let Some(selected) = self.layout_question(sequence, read_only, |layout| {
            control
                .filter(|control| layout.focus_row(*control).is_some())
                .or_else(|| layout.step(None, false))
        }) else {
            return;
        };
        self.questions.interaction.focused = selected;
        if let Some(control) = selected {
            self.paint.keep_question_control_visible(sequence, control);
        }
        self.redraw();
    }

    pub(in crate::app) fn question_enter_released(&mut self) {
        self.questions.refocused_by_enter = false;
    }

    pub(super) fn question_key(&mut self, event: &KeyEvent, read_only: bool) -> Effect {
        let Some(focus) = self.questions.focus else {
            return Effect::None;
        };
        if event.key == "Enter" && event.modifiers & 15 == 0 {
            if self.questions.refocused_by_enter {
                return Effect::None;
            }
        } else if event.action == KeyAction::Press {
            self.question_enter_released();
        }
        let context = self.question_context();
        let action = keyguide::lookup(context, event);
        match action {
            Some(Action::Chat(ChatAction::Back)) => {
                self.blur_questions();
                return Effect::None;
            }
            Some(Action::Chat(ChatAction::OldestQuestion)) => {
                return self.jump_oldest_question(false);
            }
            Some(Action::Chat(ChatAction::FocusQuestionAnswer)) => {
                self.focus_question_answer(false);
                return Effect::None;
            }
            Some(Action::History(history @ (HistoryAction::PageUp | HistoryAction::PageDown))) => {
                let rows = self.paint.page_rows().max(1) as isize;
                self.scroll(if history == HistoryAction::PageUp {
                    -rows
                } else {
                    rows
                });
                self.redraw();
                return Effect::None;
            }
            Some(Action::History(HistoryAction::Live)) => {
                self.questions.release_focus();
                self.live_tail();
                self.redraw();
                return Effect::None;
            }
            _ => {}
        }
        match focus {
            Focus::Answer(sequence) => {
                return match action {
                    Some(Action::Chat(ChatAction::Choose))
                        if self
                            .paint
                            .visible_answers()
                            .any(|visible| visible == sequence) =>
                    {
                        self.follow_question_answer(sequence)
                    }
                    Some(Action::Navigate(_))
                    | Some(Action::Chat(ChatAction::Edit(EditAction::Left | EditAction::Right))) => {
                        let backwards = matches!(
                            action,
                            Some(
                                Action::Navigate(Navigation::Previous)
                                    | Action::Chat(ChatAction::Edit(EditAction::Left))
                            )
                        );
                        self.focus_question_answer(backwards);
                        Effect::None
                    }
                    _ => Effect::None,
                };
            }
            Focus::Form(sequence) => {
                if context == Context::ChatQuestionReview {
                    return Effect::None;
                }
                let enter = action == Some(Action::Chat(ChatAction::Choose));
                let space = action == Some(Action::Chat(ChatAction::QuestionPick));
                let prior = self.questions.interaction.focused;
                let Some(control) = prior.filter(|control| {
                    self.layout_question(sequence, read_only, |layout| {
                        layout.focus_row(*control).is_some()
                    })
                    .unwrap_or(false)
                }) else {
                    if enter
                        || space
                        || matches!(
                            action,
                            Some(
                                Action::Navigate(_)
                                    | Action::Chat(ChatAction::Edit(
                                        EditAction::Left | EditAction::Right
                                    ))
                            )
                        )
                    {
                        let backwards = matches!(
                            action,
                            Some(
                                Action::Navigate(Navigation::Previous)
                                    | Action::Chat(ChatAction::Edit(EditAction::Left))
                            )
                        );
                        if let Some(next) = self
                            .layout_question(sequence, read_only, |layout| {
                                layout.step(None, backwards)
                            })
                            .flatten()
                        {
                            self.reveal_question_focus(Some(next), read_only);
                            self.questions.refocused_by_enter = enter;
                        }
                    }
                    return Effect::None;
                };
                let field = match control {
                    Control::Input(index) => Some(index),
                    _ => None,
                };
                if field.is_none() && (enter || space) {
                    let key = if enter {
                        form::Key::Enter
                    } else {
                        form::Key::Space
                    };
                    if let Some(selected) = self
                        .layout_question(sequence, read_only, |layout| {
                            layout.activation(control, key)
                        })
                        .flatten()
                    {
                        // A legacy terminal can report held Enter as new presses.
                        // Don't carry that activation across a change of controls.
                        self.questions.refocused_by_enter =
                            enter && matches!(selected, Control::AnswerAnyway | Control::Other(_));
                        return self.activate_question(sequence, selected, read_only, None);
                    }
                    return Effect::None;
                }
                let navigate = match action {
                    Some(Action::Navigate(
                        direction @ (Navigation::Previous | Navigation::Next),
                    )) => Some(direction == Navigation::Previous),
                    Some(Action::Chat(ChatAction::Edit(EditAction::Left))) if field.is_none() => {
                        Some(true)
                    }
                    Some(Action::Chat(ChatAction::Edit(EditAction::Right))) if field.is_none() => {
                        Some(false)
                    }
                    _ => None,
                };
                if let Some(backwards) = navigate {
                    if let Some(index) = field
                        && matches!(event.key.as_str(), "ArrowUp" | "ArrowDown")
                        && let Some(byte) = self
                            .layout_question(sequence, read_only, |layout| {
                                layout.vertical(control, backwards)
                            })
                            .flatten()
                    {
                        self.edit_question_input(read_only, |draft, form, _| {
                            draft.move_cursor(form, index, byte)
                        });
                    } else {
                        let next = self
                            .layout_question(sequence, read_only, |layout| {
                                layout.step(Some(control), backwards)
                            })
                            .flatten();
                        self.reveal_question_focus(next, read_only);
                    }
                    return Effect::None;
                }
                if field.is_some() {
                    if enter || action == Some(Action::Chat(ChatAction::Newline)) {
                        self.paste_question("\n", read_only);
                    } else if space {
                        self.paste_question(" ", read_only);
                    } else if let Some(Action::Chat(ChatAction::Edit(edit))) = action {
                        self.edit_question_input(read_only, |draft, form, index| {
                            draft.edit_input(form, index, edit)
                        });
                    } else if event.action != KeyAction::Release
                        && event.modifiers & 14 == 0
                        && event.text.chars().any(|ch| !ch.is_control())
                    {
                        self.paste_question(&event.text, read_only);
                    }
                }
            }
        }
        Effect::None
    }

    pub(super) fn paste_question(&mut self, value: &str, read_only: bool) {
        self.edit_question_input(read_only, |draft, form, index| {
            draft.insert(form, index, value)
        });
    }

    fn edit_question_input(
        &mut self,
        read_only: bool,
        edit: impl FnOnce(&mut Draft, &QuestionForm, usize),
    ) {
        let (Some(Focus::Form(sequence)), Some(Control::Input(index))) =
            (self.questions.focus, self.questions.interaction.focused)
        else {
            return;
        };
        if !self.is_attending() || !self.may_write(read_only) {
            return;
        }
        let Some(active) = &self.active else { return };
        let Some(entry) = active
            .history
            .entries
            .iter()
            .find(|entry| entry.sequence() == sequence)
        else {
            return;
        };
        let Some(form) = entry.message.question_form.as_ref() else {
            return;
        };
        let target = Target {
            sequence,
            id: entry.message.message.id.clone(),
        };
        edit(self.questions.edit(&active.id, &target, form), form, index);
        self.reveal_question_focus(Some(Control::Input(index)), read_only);
    }

    pub(in crate::app) fn observe_question_pointer(&mut self, point: (u16, u16)) {
        if self
            .questions
            .transition_click
            .as_ref()
            .is_some_and(|click| click.point != point)
        {
            self.questions.transition_click = None;
        }
    }

    pub(in crate::app) fn question_pointer(
        &mut self,
        point: Option<(u16, u16)>,
        action: MouseAction,
        read_only: bool,
    ) -> (bool, Effect) {
        let hit = point.and_then(|(x, y)| match self.paint.hit(x, y) {
            Some(Hit::QuestionForm(sequence)) => Some(sequence),
            _ => None,
        });
        let sequence = if action == MouseAction::Press {
            let Some(sequence) = hit else {
                return (false, Effect::None);
            };
            self.set_question_focus(Focus::Form(sequence));
            self.question_enter_released();
            self.questions.cancel_pointer();
            self.questions.pointer_form = Some(sequence);
            sequence
        } else {
            let Some(sequence) = self.questions.pointer_form else {
                return (false, Effect::None);
            };
            sequence
        };
        let result = (|| {
            let writable = self.is_attending() && self.may_write(read_only);
            let active = self.active.as_ref()?;
            let entry = active
                .history
                .entries
                .iter()
                .find(|entry| entry.sequence() == sequence)?;
            let form = entry.message.question_form.as_ref()?;
            let State {
                drafts,
                interaction,
                ..
            } = &mut self.questions;
            let draft = drafts
                .get(&active.id)
                .and_then(|drafts| drafts.get(&entry.message.message.id));
            let viewport = self
                .paint
                .question_view_current(sequence, form, draft, writable)?;
            let point = point.filter(|_| hit == Some(sequence));
            with_layout(form, draft, viewport.area.width, writable, |layout| {
                interaction.pointer(&layout, viewport, point, MouseButton::Left, action)
            })
        })();
        if action == MouseAction::Release {
            self.questions.cancel_pointer();
        }
        let effect = match result {
            Some(form::Pointer::Focus(Control::Input(index), Some(byte))) => {
                self.edit_question_input(read_only, |draft, form, _| {
                    draft.move_cursor(form, index, byte)
                });
                Effect::None
            }
            Some(form::Pointer::Activate(control)) => {
                let origin = point.map(|(x, y)| {
                    let outer = self.geometry();
                    (outer.x + x, outer.y + y)
                });
                self.activate_question(sequence, control, read_only, origin)
            }
            _ => Effect::None,
        };
        self.redraw();
        (true, effect)
    }

    fn activate_question(
        &mut self,
        sequence: u64,
        control: Control,
        read_only: bool,
        origin: Option<(u16, u16)>,
    ) -> Effect {
        if !self.is_attending() || !self.may_write(read_only) {
            return Effect::None;
        }
        let Some(active) = &self.active else {
            return Effect::None;
        };
        let Some(entry) = active
            .history
            .entries
            .iter()
            .find(|entry| entry.sequence() == sequence)
        else {
            return Effect::None;
        };
        // A decoded structured form is capability evidence for this runtime. Older
        // peers only return Markdown and cannot reach this mutation path.
        let Some(form) = entry.message.question_form.as_ref() else {
            return Effect::None;
        };
        if let Some(point) = origin
            && self
                .questions
                .transition_click
                .as_ref()
                .is_some_and(|click| {
                    click.point == point
                        && click.owner == self.epoch
                        && click.sequence == sequence
                        && click.blocks(control, instant(form))
                })
        {
            return Effect::None;
        }
        let channel = active.id.clone();
        let target = Target {
            sequence,
            id: entry.message.message.id.clone(),
        };
        let draft = self.questions.edit(&channel, &target, form);
        let change = draft.activate(form, control);
        if let Some(point) = origin
            && matches!(
                (&change, control),
                (Change::FocusFirst, Control::AnswerAnyway) | (Change::Submit, Control::Dismiss)
            )
        {
            // Terminal reports identify a cell, not a click count. Reflow may put
            // the next action under that unmoved pointer, even after a receipt.
            self.questions.transition_click = Some(TransitionClick {
                owner: self.epoch,
                sequence,
                point,
                from: control,
            });
        }
        self.redraw();
        match change {
            Change::None => Effect::None,
            Change::FocusFirst => {
                self.reveal_question_focus(None, read_only);
                Effect::None
            }
            Change::FocusInput(index) => {
                self.reveal_question_focus(Some(Control::Input(index)), read_only);
                Effect::None
            }
            Change::Submit => {
                let draft = self
                    .questions
                    .draft(&channel, &target.id)
                    .expect("pending question draft");
                let request = draft
                    .pending()
                    .expect("pending question submission")
                    .request(&channel, &target);
                self.paint.clear_question_reveal();
                self.questions.interaction.focused = None;
                Effect::Submit(
                    JobKind::QuestionResolve {
                        channel,
                        target,
                        focus_epoch: self.questions.focus_epoch,
                    },
                    Job::Request(request),
                )
            }
            Change::Check => {
                self.refresh_question(&channel, target);
                Effect::None
            }
        }
    }

    pub(in crate::app) fn has_unknown_question(&self) -> bool {
        self.questions.has_unknown()
    }

    pub(super) fn complete_question(
        &mut self,
        channel: ChannelId,
        target: Target,
        focus_epoch: u64,
        result: anyhow::Result<super::Completion>,
    ) -> Option<Feedback> {
        let response = match result {
            Ok(super::Completion::Response(
                bkpr_protocol::channels::ChannelResponse::QuestionResolved { receipt },
            )) if receipt.channel_id == channel && receipt.message_id == target.id => Ok(receipt),
            Err(error) => Err(error),
            _ => Err(transport::mark_outcome_unknown(anyhow::anyhow!(
                "Unexpected question submission receipt"
            ))),
        };
        let receipt = match response {
            Ok(receipt) => receipt,
            Err(error) => {
                let unknown = transport::outcome_unknown(&error);
                if let Some(draft) = self.questions.draft_mut(&channel, &target) {
                    draft.fail(super::error_text(&error), unknown);
                }
                if unknown {
                    self.refresh_question(&channel, target);
                }
                self.redraw();
                return Some(Feedback::Failure {
                    summary: "Couldn't submit the question response. Your draft was kept.".into(),
                    error,
                    unknown_summary: Some(
                        "Question submission outcome unknown. Checking its current state before offering a retry.",
                    ),
                });
            }
        };
        let history =
            if let Some(active) = self.active.as_mut().filter(|active| active.id == channel) {
                Some(&mut active.history)
            } else {
                self.recent_history
                    .iter_mut()
                    .find(|(id, _)| id == &channel)
                    .map(|(_, history)| history)
            };
        let applied = history.and_then(|history| {
            let index = history.entries.iter().position(|entry| {
                entry.sequence() == target.sequence && entry.message.message.id == target.id
            })?;
            let current = history.entries[index].message.question_form.as_deref()?;
            if receipt.revision < current.revision {
                Some(current.state.clone())
            } else {
                let mut form = current.clone();
                form.revision = receipt.revision;
                form.state = receipt.state.clone();
                form.author_departed = receipt.author_departed;
                history
                    .replace_question(index, form)
                    .then(|| receipt.state.clone())
            }
        });
        if let Some(draft) = self.questions.draft_mut(&channel, &target) {
            draft.finish();
        }
        self.questions.reconcile(
            &channel,
            &target,
            applied.as_ref().unwrap_or(&receipt.state),
            false,
        );
        if receipt.accepted
            && self.questions.focus_epoch == focus_epoch
            && self.questions.focus == Some(Focus::Form(target.sequence))
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.id == channel)
        {
            self.blur_questions();
            // Hosts lacking key event types cannot distinguish typematic Enter
            // from a fresh press. Wait for deliberate composer input or Esc.
            self.questions.composer_guarded = true;
        }
        if applied.is_none() {
            self.refresh_question(&channel, target);
        }
        self.redraw();
        receipt_notice(&receipt).map(|notice| Feedback::Toast(notice.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_protocol::channels::{Question, QuestionOption};

    fn question(kind: QuestionKind) -> Question {
        Question {
            id: "where".into(),
            ask: "Where should this appear?".into(),
            kind,
            options: if matches!(kind, QuestionKind::One | QuestionKind::Many) {
                ["Top", "Bottom"]
                    .map(|label| QuestionOption {
                        label: label.into(),
                        detail: None,
                    })
                    .into()
            } else {
                vec![]
            },
            other: true,
            optional: false,
        }
    }

    fn form(kind: QuestionKind) -> QuestionForm {
        QuestionForm {
            questions: vec![question(kind)],
            fallback_start: 0,
            state: QuestionState::Open,
            revision: 0,
            author_departed: false,
        }
    }

    fn target() -> Target {
        Target {
            sequence: 10,
            id: MessageId("original-form".into()),
        }
    }

    fn has_send(form: &QuestionForm, draft: &Draft) -> bool {
        with_layout(form, Some(draft), 32, true, |layout| {
            layout.activation(Control::Send, form::Key::Enter).is_some()
        })
    }

    #[test]
    fn exclusive_other_replaces_radio_but_independent_other_keeps_choices() {
        for kind in [QuestionKind::One, QuestionKind::Many] {
            let form = form(kind);
            let mut draft = Draft::new(&form, target());
            assert!(!has_send(&form, &draft));
            assert!(matches!(
                draft.activate(&form, Control::Choice(0, 0)),
                Change::None
            ));
            assert!(has_send(&form, &draft));
            assert!(matches!(
                draft.activate(&form, Control::Other(0)),
                Change::FocusInput(0)
            ));
            assert!(!has_send(&form, &draft));
            draft.insert(&form, 0, "In the middle");
            let answers = draft.answers(&form).unwrap();
            let answer = &answers["where"];
            assert_eq!(answer.other.as_deref(), Some("In the middle"));
            assert_eq!(
                answer.selected.len(),
                usize::from(kind == QuestionKind::Many)
            );
            assert!(has_send(&form, &draft));
        }
    }

    #[test]
    fn single_yes_no_submits_once_and_serializes_no_as_an_answer() {
        let form = form(QuestionKind::YesNo);
        let mut draft = Draft::new(&form, target());
        assert!(!has_send(&form, &draft));
        assert!(matches!(
            draft.activate(&form, Control::Choice(0, 1)),
            Change::Submit
        ));
        let submission = draft.pending().unwrap();
        let QuestionAction::Answer { answers } = &submission.action else {
            panic!("no answer")
        };
        assert_eq!(answers["where"].selected, ["No"]);
        assert!(matches!(
            draft.activate(&form, Control::Choice(0, 0)),
            Change::None
        ));
        assert!(matches!(
            draft.activate(&form, Control::Dismiss),
            Change::None
        ));
    }

    #[test]
    fn dismissal_leaves_a_local_draft_for_answer_anyway() {
        let mut form = form(QuestionKind::Text);
        let mut draft = Draft::new(&form, target());
        draft.insert(&form, 0, "Do not lose this");
        assert!(matches!(
            draft.activate(&form, Control::Dismiss),
            Change::Submit
        ));
        assert_eq!(draft.pending().unwrap().action, QuestionAction::Dismiss {});
        form.state = QuestionState::Dismissed { at_ms: 60_000 };
        draft.finish();
        assert!(!has_send(&form, &draft));
        assert!(matches!(
            draft.activate(&form, Control::AnswerAnyway),
            Change::FocusFirst
        ));
        assert!(has_send(&form, &draft));
        assert_eq!(
            draft.answers(&form).unwrap()["where"].text.as_deref(),
            Some("Do not lose this")
        );
    }

    #[test]
    fn oversized_markdown_and_known_failure_keep_the_original_text() {
        let form = form(QuestionKind::Text);
        let mut draft = Draft::new(&form, target());
        let oversized = "x\n".repeat(MAX_POST_BYTES / 4);
        draft.insert(&form, 0, &oversized);
        assert!(matches!(draft.validation, Err(AnswerError::TooLong)));
        assert!(!has_send(&form, &draft));
        assert_eq!(draft.fields[0].text.value, oversized);
        draft.edit_input(&form, 0, EditAction::Clear);
        draft.insert(&form, 0, "My exact answer");
        assert!(matches!(
            draft.activate(&form, Control::Send),
            Change::Submit
        ));
        draft.fail("Storage unavailable".into(), false);
        assert!(has_send(&form, &draft));
        assert_eq!(draft.fields[0].text.value, "My exact answer");
    }

    #[test]
    fn zero_wakes_does_not_infer_departure_or_make_a_late_submission_look_saved() {
        let mut receipt = QuestionReceipt {
            channel_id: ChannelId("desk".into()),
            message_id: target().id,
            accepted: true,
            state: QuestionState::Dismissed { at_ms: 100 },
            revision: 1,
            author_departed: false,
            wake_count: 0,
        };
        assert_eq!(
            receipt_notice(&receipt),
            Some("Saved. The agent wasn’t notified.")
        );
        receipt.wake_count = 1;
        assert_eq!(receipt_notice(&receipt), None);
        receipt.author_departed = true;
        receipt.wake_count = 0;
        assert_eq!(
            receipt_notice(&receipt),
            Some("Saved. The asking agent has left.")
        );
        receipt.accepted = false;
        assert_eq!(
            receipt_notice(&receipt),
            Some("The question was already resolved. Showing its current state.")
        );
    }

    #[test]
    fn unknown_outcome_requires_a_read_and_retries_the_identical_action() {
        let form = form(QuestionKind::Text);
        let mut draft = Draft::new(&form, target());
        draft.insert(&form, 0, "Committed or not");
        assert!(matches!(
            draft.activate(&form, Control::Send),
            Change::Submit
        ));
        let request = |draft: &Draft| {
            draft
                .pending()
                .unwrap()
                .request(&ChannelId("desk".into()), &target())
        };
        let original = request(&draft);
        draft.fail("Lost receipt".into(), true);
        assert!(!has_send(&form, &draft));
        assert!(matches!(
            draft.activate(&form, Control::Retry),
            Change::None
        ));
        draft.check_failed("Couldn't read question".into());
        assert!(matches!(
            draft.activate(&form, Control::Check),
            Change::Check
        ));
        draft.checked(&QuestionState::Open);
        assert!(matches!(
            draft.activate(&form, Control::Retry),
            Change::Submit
        ));
        assert_eq!(request(&draft), original);
        draft.fail("Daemon busy".into(), false);
        assert!(matches!(draft.activate(&form, Control::Send), Change::None));
        assert!(matches!(
            draft.activate(&form, Control::Check),
            Change::Check
        ));
        draft.checked(&QuestionState::Open);
        assert!(matches!(
            draft.activate(&form, Control::Retry),
            Change::Submit
        ));
        assert_eq!(request(&draft), original);
    }
}
