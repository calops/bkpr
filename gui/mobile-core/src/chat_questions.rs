//! What the user fills into the forms of agents' posts, and what became of sending it.
//!
//! Questions and states come from the host. Only the selections, the typed text and the outcome
//! of an attempt live here, and none of them ever makes a form look answered.

use crate::chat_draft::{Scope, Target};
use bkpr_foreground_transport::{
    AnswerError, MAX_POST_BYTES, Question, QuestionAnswer, QuestionAnswers, QuestionDecision,
    QuestionForm, QuestionKind, QuestionState, QuestionStatus,
};
use chrono::{DateTime, Local};
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

/// Forms whose unsent answers are kept. Another one takes the place of the longest untouched.
const KEPT_FORMS: usize = 64;

/// One choice of a question.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum Choice {
    /// The option with this exact label.
    Option(String),
    /// The user's own text.
    Other,
}

/// What is filled in for one question.
#[derive(Clone, Debug, Default, Hash, PartialEq, Eq)]
pub struct Field {
    selected: Vec<String>,
    other: bool,
    text: String,
}

impl Field {
    /// Whether `choice` is selected.
    pub fn has(&self, choice: &Choice) -> bool {
        match choice {
            Choice::Option(label) => self.selected.contains(label),
            Choice::Other => self.other,
        }
    }

    /// The typed text, which stays while Other is not selected.
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// Where an attempt to change a form stands.
#[derive(Clone, Debug, Default, Hash, PartialEq, Eq)]
pub enum FormPhase {
    /// Nothing was sent.
    #[default]
    Editing,
    /// Sent; the outcome is pending.
    Sending,
    /// The outcome is unknown, and the form is being read again.
    Checking,
    /// The outcome is unknown, and so is the form's state.
    Unknown,
    /// Known not to have changed the form, for this reason. It can be sent again.
    Failed(String),
}

/// The unsent answers to one form.
pub struct FormDraft {
    scope: Scope,
    message: String,
    fields: BTreeMap<String, Field>,
    /// The user chose to answer this dismissed form.
    pub reopened: bool,
    /// The latest attempt.
    pub phase: FormPhase,
    /// The latest decision sent, with its idempotency key.
    sent: Option<(QuestionDecision, String)>,
}

impl Hash for FormDraft {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (&self.fields, self.reopened, &self.phase, self.dismisses()).hash(state);
    }
}

impl FormDraft {
    /// Whether nothing waits for an outcome, so the answers may change and be sent.
    pub fn editable(&self) -> bool {
        matches!(self.phase, FormPhase::Editing | FormPhase::Failed(_))
    }

    /// What is filled in for a question.
    pub fn field(&self, question: &str) -> Option<&Field> {
        self.fields.get(question)
    }

    fn dismisses(&self) -> bool {
        matches!(self.sent, Some((QuestionDecision::Dismiss, _)))
    }

    /// What the form reports about the latest attempt, if anything.
    pub fn notice(&self) -> Option<String> {
        let dismisses = self.dismisses();
        Some(match &self.phase {
            FormPhase::Editing => return None,
            FormPhase::Sending if dismisses => "Dismissing…".into(),
            FormPhase::Sending => "Sending…".into(),
            FormPhase::Checking if dismisses => "Couldn't confirm the dismissal. Checking…".into(),
            FormPhase::Checking => "Couldn't confirm your answer. Checking…".into(),
            FormPhase::Unknown if dismisses => {
                "Couldn't confirm the dismissal. Check before trying again.".into()
            }
            FormPhase::Unknown => {
                "Couldn't confirm your answer. It's kept here. Check before sending it again."
                    .into()
            }
            FormPhase::Failed(error) if dismisses => format!("Not dismissed: {error}"),
            FormPhase::Failed(error) => format!("Not sent: {error}"),
        })
    }
}

/// Why a form can't be sent as it is filled in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Blocked {
    /// Something required is still empty, which the form shows by itself.
    Incomplete,
    /// What to change.
    Refused(String),
}

/// The complete answers of `draft` to `form`, as the host would accept them.
pub fn answers(form: &QuestionForm, draft: Option<&FormDraft>) -> Result<QuestionAnswers, Blocked> {
    answers_with(form, draft, |_| None)
}

/// Like [`answers`], with what `typing` gives for a question by ID in place of its drafted text:
/// what its editor shows before the input method finished it.
pub fn answers_with(
    form: &QuestionForm,
    draft: Option<&FormDraft>,
    typing: impl Fn(&str) -> Option<String>,
) -> Result<QuestionAnswers, Blocked> {
    let untouched = Field::default();
    let mut answers = QuestionAnswers::new();
    for question in &form.questions {
        let field = (draft.and_then(|draft| draft.field(&question.id))).unwrap_or(&untouched);
        let text = || {
            let typing = typing(&question.id);
            let text = (typing.as_deref().unwrap_or(&field.text)).replace("\r\n", "\n");
            (!text.trim().is_empty()).then_some(text)
        };
        let answer = if question.kind == QuestionKind::Text {
            QuestionAnswer {
                text: text(),
                ..QuestionAnswer::default()
            }
        } else {
            let other = field.other.then(text);
            if other == Some(None) {
                return Err(Blocked::Incomplete);
            }
            QuestionAnswer {
                selected: (question.choices())
                    .filter(|label| field.selected.iter().any(|chosen| chosen == label))
                    .map(str::to_owned)
                    .collect(),
                other: other.flatten(),
                text: None,
            }
        };
        if answer != QuestionAnswer::default() {
            answers.insert(question.id.clone(), answer);
        }
    }
    match form.validate_answers(&answers) {
        Ok(()) => Ok(answers),
        Err(AnswerError::Incomplete) => Err(Blocked::Incomplete),
        Err(AnswerError::TooLong) => Err(Blocked::Refused(format!(
            "This answer is too long to send. The limit is {} KiB with its formatting.",
            MAX_POST_BYTES / 1024
        ))),
        Err(AnswerError::Invalid(reason)) => Err(Blocked::Refused(format!(
            "This answer can't be sent: {reason}."
        ))),
    }
}

/// What to tell the user about a decision the host has just saved without waking the agent, which
/// is still there. One that left is reported by its form.
pub fn unnoticed(accepted: bool, woken: bool, status: &QuestionStatus) -> Option<&'static str> {
    (accepted && !woken && !status.author_departed).then_some("Saved. The agent wasn't notified.")
}

/// The only question of `form`, if a tap on Yes or No answers all of it.
pub fn sole_yes_no(form: &QuestionForm) -> Option<&Question> {
    match form.questions.as_slice() {
        [question] if question.kind == QuestionKind::YesNo => Some(question),
        _ => None,
    }
}

/// Whether the user can answer `form` now, or after asking to for a dismissed one.
pub fn answerable(state: &QuestionState) -> bool {
    matches!(state, QuestionState::Open | QuestionState::Dismissed { .. })
}

/// The local time of a form's change, as posts show theirs.
pub fn local_time(at_ms: u64) -> Option<DateTime<Local>> {
    DateTime::from_timestamp_millis(i64::try_from(at_ms).ok()?)
        .map(|time| time.with_timezone(&Local))
}

/// The unsent answers of every channel of a remote.
#[derive(Default)]
pub struct Forms {
    /// The longest untouched first.
    drafts: Vec<FormDraft>,
}

impl Forms {
    fn index(&self, target: Target<'_>, message: &str) -> Option<usize> {
        (self.drafts.iter())
            .position(|draft| draft.message == message && draft.scope.target() == target)
    }

    /// The draft of one form, once the user did anything with it.
    pub fn draft(&self, target: Target<'_>, message: &str) -> Option<&FormDraft> {
        self.index(target, message).map(|index| &self.drafts[index])
    }

    /// The draft of one form, to record where its attempt stands.
    pub fn draft_mut(&mut self, target: Target<'_>, message: &str) -> Option<&mut FormDraft> {
        self.index(target, message)
            .map(|index| &mut self.drafts[index])
    }

    /// The draft of one form to change, or `None` while an attempt is open.
    fn edit(&mut self, target: Target<'_>, message: &str) -> Option<&mut FormDraft> {
        let draft = match self.index(target, message) {
            Some(index) if !self.drafts[index].editable() => return None,
            Some(index) => self.drafts.remove(index),
            None => {
                if self.drafts.len() >= KEPT_FORMS {
                    let idle = self.drafts.iter().position(FormDraft::editable)?;
                    self.drafts.remove(idle);
                }
                FormDraft {
                    scope: Scope::from(target),
                    message: message.to_owned(),
                    fields: BTreeMap::new(),
                    reopened: false,
                    phase: FormPhase::Editing,
                    sent: None,
                }
            }
        };
        self.drafts.push(draft);
        self.drafts.last_mut()
    }

    /// Select `choice` of `question`, or deselect it where that leaves a possible answer.
    pub fn choose(
        &mut self,
        target: Target<'_>,
        message: &str,
        question: &Question,
        choice: &Choice,
    ) {
        let Some(draft) = self.edit(target, message) else {
            return;
        };
        draft.phase = FormPhase::Editing;
        let field = draft.fields.entry(question.id.clone()).or_default();
        let selected = field.has(choice);
        if question.kind != QuestionKind::Many {
            if selected && !question.optional {
                return;
            }
            field.selected.clear();
            field.other = false;
        }
        match choice {
            Choice::Other => field.other = !selected,
            Choice::Option(label) if selected => field.selected.retain(|chosen| chosen != label),
            Choice::Option(label) => field.selected.push(label.clone()),
        }
    }

    /// Take the text typed for a question. Returns whether the draft has it.
    pub fn write(&mut self, target: Target<'_>, message: &str, question: &str, text: &str) -> bool {
        let known = self.draft(target, message);
        if (known.and_then(|draft| draft.field(question))).map_or("", Field::text) == text {
            return true;
        }
        let Some(draft) = self.edit(target, message) else {
            return false;
        };
        draft.phase = FormPhase::Editing;
        let field = draft.fields.entry(question.to_owned()).or_default();
        text.clone_into(&mut field.text);
        true
    }

    /// Show the controls of a dismissed form, or put them away with what is filled in kept.
    pub fn reopen(&mut self, target: Target<'_>, message: &str, open: bool) {
        if let Some(draft) = self.edit(target, message) {
            draft.reopened = open;
            draft.phase = FormPhase::Editing;
        }
    }

    /// Freeze the form for one attempt at `decision`. Returns the idempotency key to send it
    /// with: that of the last attempt if this repeats it exactly, or else `key`.
    pub fn begin(
        &mut self,
        target: Target<'_>,
        message: &str,
        decision: &QuestionDecision,
        key: String,
    ) -> Option<String> {
        let draft = self.edit(target, message)?;
        draft.phase = FormPhase::Sending;
        let key = match draft.sent.take() {
            Some((sent, used)) if sent == *decision => used,
            _ => key,
        };
        draft.sent = Some((decision.clone(), key.clone()));
        Some(key)
    }

    /// Take a state of the form from the host. A settled one ends its draft. With an open attempt
    /// only a `conclusive` read can show that nothing was committed. Returns what to tell the user
    /// about an attempt that came too late.
    pub fn observe(
        &mut self,
        target: Target<'_>,
        message: &str,
        status: &QuestionStatus,
        conclusive: bool,
    ) -> Option<&'static str> {
        let index = self.index(target, message)?;
        if !answerable(&status.state) {
            let draft = self.drafts.remove(index);
            if draft.editable() {
                return None;
            }
            return match (&status.state, draft.sent?.0) {
                (QuestionState::Answered { answers, .. }, QuestionDecision::Answer(sent))
                    if *answers == sent =>
                {
                    None
                }
                (QuestionState::Answered { .. }, QuestionDecision::Answer(_)) => {
                    Some("Your answer wasn't sent. This was already answered elsewhere.")
                }
                (QuestionState::Answered { .. }, QuestionDecision::Dismiss) => {
                    Some("Not dismissed. This was already answered elsewhere.")
                }
                (_, QuestionDecision::Answer(_)) => {
                    Some("Your answer wasn't sent. The question was withdrawn.")
                }
                (_, QuestionDecision::Dismiss) => Some("The question was withdrawn."),
            };
        }
        let draft = &mut self.drafts[index];
        if matches!(status.state, QuestionState::Dismissed { .. }) && draft.dismisses() {
            draft.phase = FormPhase::Editing;
            draft.reopened = false;
            draft.sent = None;
        } else if conclusive && !draft.editable() {
            draft.phase = FormPhase::Failed(if draft.dismisses() {
                "the question is still open.".into()
            } else {
                "your answer didn't arrive. You can send it again.".into()
            });
        }
        None
    }

    /// The forms of a channel with something filled in or sent.
    pub fn drafted(&self, target: Target<'_>) -> Vec<String> {
        (self.drafts.iter())
            .filter(|draft| draft.scope.target() == target)
            .map(|draft| draft.message.clone())
            .collect()
    }

    /// Whether an attempt has no confirmed outcome.
    pub fn uncertain(&self) -> bool {
        !self.drafts.iter().all(FormDraft::editable)
    }

    /// The forms of a channel whose latest attempt has an unknown outcome.
    pub fn unknown(&self, target: Target<'_>) -> Vec<String> {
        (self.drafts.iter())
            .filter(|draft| draft.phase == FormPhase::Unknown && draft.scope.target() == target)
            .map(|draft| draft.message.clone())
            .collect()
    }

    /// Keep the drafts whose scope passes.
    pub(crate) fn retain(&mut self, keep: impl Fn(&Scope) -> bool) {
        self.drafts.retain(|draft| keep(&draft.scope));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_foreground_transport::{ANSWER_NO, ANSWER_YES, MessageId, QuestionOption};

    const MESSAGE: &str = "message";

    fn target(channel: &str) -> Target<'_> {
        Target {
            session: "session",
            daemon: "daemon",
            instance: "instance",
            workspace: "workspace",
            channel,
        }
    }

    fn question(id: &str, kind: QuestionKind, options: &[&str]) -> Question {
        Question {
            id: id.into(),
            ask: format!("{id}?"),
            kind,
            options: (options.iter())
                .map(|label| QuestionOption {
                    label: (*label).into(),
                    detail: None,
                })
                .collect(),
            other: true,
            optional: false,
        }
    }

    fn form(questions: Vec<Question>) -> QuestionForm {
        QuestionForm {
            questions,
            fallback_start: 0,
            state: QuestionState::Open,
            revision: 1,
            author_departed: false,
        }
    }

    fn status(state: QuestionState) -> QuestionStatus {
        QuestionStatus {
            state,
            revision: 2,
            author_departed: false,
        }
    }

    fn option(label: &str) -> Choice {
        Choice::Option(label.into())
    }

    #[test]
    fn only_a_complete_form_has_answers_and_they_keep_display_order() {
        let desk = target("desk");
        let mut optional = question("note", QuestionKind::Text, &[]);
        optional.optional = true;
        let form = form(vec![
            question("where", QuestionKind::One, &["Here", "There"]),
            question("checks", QuestionKind::Many, &["Unit", "Lint"]),
            optional,
        ]);
        let mut forms = Forms::default();
        let read = |forms: &Forms| answers(&form, forms.draft(desk, MESSAGE));
        assert_eq!(read(&forms), Err(Blocked::Incomplete));
        let [place, checks, _] = form.questions.as_slice() else {
            unreachable!();
        };
        forms.choose(desk, MESSAGE, place, &option("Here"));
        forms.choose(desk, MESSAGE, place, &option("There"));
        // A required choice can only move.
        forms.choose(desk, MESSAGE, place, &option("There"));
        assert_eq!(read(&forms), Err(Blocked::Incomplete));
        for choice in [option("Lint"), option("Unit")] {
            forms.choose(desk, MESSAGE, checks, &choice);
        }
        let complete = read(&forms).unwrap();
        assert_eq!(complete["where"].selected, ["There"]);
        assert_eq!(complete["checks"].selected, ["Unit", "Lint"]);
        assert!(!complete.contains_key("note"));

        // Other without text is no answer, even beside another one.
        forms.choose(desk, MESSAGE, checks, &Choice::Other);
        forms.write(desk, MESSAGE, "checks", " \n");
        assert_eq!(read(&forms), Err(Blocked::Incomplete));
        forms.write(desk, MESSAGE, "checks", "Smoke\r\ntoo");
        assert_eq!(
            read(&forms).unwrap()["checks"].other.as_deref(),
            Some("Smoke\ntoo")
        );
        assert!(forms.draft(target("team"), MESSAGE).is_none());
    }

    #[test]
    fn an_optional_choice_can_be_taken_back() {
        let desk = target("desk");
        let mut ship = question("ship", QuestionKind::YesNo, &[]);
        ship.optional = true;
        let form = form(vec![ship.clone()]);
        let mut forms = Forms::default();
        forms.choose(desk, MESSAGE, &ship, &option(ANSWER_YES));
        forms.choose(desk, MESSAGE, &ship, &option(ANSWER_YES));
        assert!(
            answers(&form, forms.draft(desk, MESSAGE))
                .unwrap()
                .is_empty()
        );
        assert_eq!(sole_yes_no(&form), Some(&ship));
    }

    #[test]
    fn an_answer_too_long_once_formatted_is_blocked_and_kept() {
        let desk = target("desk");
        let why = question("why", QuestionKind::Text, &[]);
        let form = form(vec![why]);
        let mut forms = Forms::default();
        // Every line gains a quote mark in the post that records the answer.
        let text = "a\n".repeat(MAX_POST_BYTES / 2 - 8);
        assert!(text.len() < MAX_POST_BYTES);
        forms.write(desk, MESSAGE, "why", &text);
        let draft = forms.draft(desk, MESSAGE);
        assert!(matches!(answers(&form, draft), Err(Blocked::Refused(_))));
        assert_eq!(draft.unwrap().field("why").unwrap().text(), text);
    }

    fn dismissed() -> QuestionStatus {
        status(QuestionState::Dismissed { at_ms: 1 })
    }

    #[test]
    fn an_unknown_attempt_blocks_changes_until_a_read_settles_it() {
        let desk = target("desk");
        let ship = question("ship", QuestionKind::YesNo, &[]);
        let form = form(vec![ship.clone()]);
        let mut forms = Forms::default();
        forms.choose(desk, MESSAGE, &ship, &option(ANSWER_YES));
        let yes = QuestionDecision::Answer(answers(&form, forms.draft(desk, MESSAGE)).unwrap());
        let key = forms.begin(desk, MESSAGE, &yes, "first".into());
        assert_eq!(key.as_deref(), Some("first"));
        assert!(forms.begin(desk, MESSAGE, &yes, "second".into()).is_none());
        forms.draft_mut(desk, MESSAGE).unwrap().phase = FormPhase::Unknown;
        assert!(forms.uncertain());
        assert_eq!(forms.unknown(desk), [MESSAGE]);

        forms.choose(desk, MESSAGE, &ship, &option(ANSWER_NO));
        assert!(!forms.write(desk, MESSAGE, "ship", "late"));
        // Live delivery can still show the form as it was before the attempt.
        forms.observe(desk, MESSAGE, &status(QuestionState::Open), false);
        assert!(forms.uncertain());
        forms.observe(desk, MESSAGE, &status(QuestionState::Open), true);
        let draft = forms.draft(desk, MESSAGE).unwrap();
        assert!(draft.editable() && draft.notice().unwrap().starts_with("Not sent: "));
        assert!(draft.field("ship").unwrap().has(&option(ANSWER_YES)));

        // Only an identical decision repeats the key.
        let again = forms.begin(desk, MESSAGE, &yes, "second".into());
        assert_eq!(again.as_deref(), Some("first"));
        forms.observe(desk, MESSAGE, &status(QuestionState::Open), true);
        let dismiss = forms.begin(desk, MESSAGE, &QuestionDecision::Dismiss, "third".into());
        assert_eq!(dismiss.as_deref(), Some("third"));
        forms.observe(desk, MESSAGE, &dismissed(), false);
        assert!(!forms.uncertain());
    }

    #[test]
    fn a_dismissed_form_keeps_its_draft_and_a_settled_one_ends_it() {
        let desk = target("desk");
        let mut forms = Forms::default();
        forms.write(desk, MESSAGE, "why", "half an answer");
        forms.observe(desk, MESSAGE, &dismissed(), false);
        forms.reopen(desk, MESSAGE, true);
        let draft = forms.draft(desk, MESSAGE).unwrap();
        assert!(draft.reopened);
        assert_eq!(draft.field("why").unwrap().text(), "half an answer");
        let answered = QuestionState::Answered {
            answer_id: MessageId("answer".into()),
            at_ms: 1,
            answers: QuestionAnswers::new(),
        };
        let told = forms.observe(desk, MESSAGE, &status(answered), false);
        assert!(told.is_none() && forms.draft(desk, MESSAGE).is_none());
    }

    #[test]
    fn an_attempt_that_lost_to_another_answer_says_so_and_one_that_won_does_not() {
        let desk = target("desk");
        let given = |label: &str| {
            QuestionAnswers::from([(
                "ship".to_owned(),
                QuestionAnswer {
                    selected: vec![label.into()],
                    ..QuestionAnswer::default()
                },
            )])
        };
        let answered = status(QuestionState::Answered {
            answer_id: MessageId("answer".into()),
            at_ms: 1,
            answers: given(ANSWER_YES),
        });
        for (sent, told) in [(ANSWER_YES, false), (ANSWER_NO, true)] {
            let mut forms = Forms::default();
            let decision = QuestionDecision::Answer(given(sent));
            forms.begin(desk, MESSAGE, &decision, "key".into());
            let notice = forms.observe(desk, MESSAGE, &answered, true);
            assert_eq!(notice.is_some(), told, "{sent}");
        }
    }

    #[test]
    fn kept_forms_are_bounded_without_dropping_an_open_attempt() {
        let desk = target("desk");
        let mut forms = Forms::default();
        let name = |index: usize| format!("message-{index}");
        for index in 0..KEPT_FORMS {
            forms.write(desk, &name(index), "why", "text");
        }
        forms.begin(desk, &name(0), &QuestionDecision::Dismiss, "key".into());
        forms.write(desk, "one more", "why", "text");
        assert!(forms.draft(desk, &name(0)).is_some());
        assert!(forms.draft(desk, &name(1)).is_none());
        assert!(forms.draft(desk, "one more").is_some());
    }
}
