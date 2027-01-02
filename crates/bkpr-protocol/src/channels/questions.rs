//! Structured questions on channel posts: validation, answers and their Markdown versions.

use super::{
    ChannelId, MAX_POST_BYTES, MessageId, Participant, ParticipantKind, valid_id, valid_post_text,
};
use anyhow::{Context, Result, ensure};
use icu_properties::{
    CodePointMapData, CodePointSetData,
    props::{DefaultIgnorableCodePoint, GeneralCategory, GeneralCategoryGroup},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, fmt::Write};

/// Maximum questions in one form.
pub const MAX_QUESTIONS: usize = 8;
/// Maximum options in one question.
pub const MAX_QUESTION_OPTIONS: usize = 12;
/// Maximum UTF-8 bytes in the reason given when withdrawing a form.
pub const MAX_QUESTION_REASON_BYTES: usize = 1024;
/// Affirmative answer of a [`QuestionKind::YesNo`] question.
pub const ANSWER_YES: &str = "Yes";
/// Negative answer of a [`QuestionKind::YesNo`] question.
pub const ANSWER_NO: &str = "No";

/// Structured answers by [`Question::id`]. An optional question left empty has no entry.
pub type QuestionAnswers = BTreeMap<String, QuestionAnswer>;

/// How a question is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionKind {
    /// Exactly one option, or custom text.
    One,
    /// Any number of options, custom text or both.
    Many,
    /// [`ANSWER_YES`], [`ANSWER_NO`] or custom text.
    YesNo,
    /// Free text only.
    Text,
}

/// One choice of a [`QuestionKind::One`] or [`QuestionKind::Many`] question.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionOption {
    /// Single-line plain text, unique in its question and used to identify the choice.
    pub label: String,
    /// Single-line plain text explaining the choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One question for the user. All questions of a post form one unit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    /// Identity chosen by the agent, unique in the form.
    pub id: String,
    /// Single-line plain text. Longer context belongs in the post body.
    pub ask: String,
    /// How the question is answered.
    pub kind: QuestionKind,
    /// Choices in display order; empty unless the kind takes options.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<QuestionOption>,
    /// Whether a choice also accepts custom text. Cannot be disabled for
    /// [`QuestionKind::Text`].
    #[serde(default = "enabled", skip_serializing_if = "is_enabled")]
    pub other: bool,
    /// Whether the user can leave this question empty.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

fn enabled() -> bool {
    true
}

fn is_enabled(value: &bool) -> bool {
    *value
}

impl Question {
    /// Labels that can be selected, in display order.
    pub fn choices(&self) -> impl Iterator<Item = &str> {
        let fixed: &[&str] = match self.kind {
            QuestionKind::YesNo => &[ANSWER_YES, ANSWER_NO],
            _ => &[],
        };
        fixed
            .iter()
            .copied()
            .chain(self.options.iter().map(|option| option.label.as_str()))
    }

    /// Validate the limits, identities and plain text of a whole form.
    pub fn validate_all(questions: &[Self]) -> Result<()> {
        ensure!(
            (1..=MAX_QUESTIONS).contains(&questions.len()),
            "a form takes 1 to {MAX_QUESTIONS} questions"
        );
        for (index, question) in questions.iter().enumerate() {
            valid_id(&question.id).context("invalid question ID")?;
            ensure!(
                !questions[..index].iter().any(|q| q.id == question.id),
                "duplicate question ID"
            );
            question.validate()?;
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        valid_line(&self.ask)?;
        match self.kind {
            QuestionKind::One | QuestionKind::Many => ensure!(
                (1..=MAX_QUESTION_OPTIONS).contains(&self.options.len()),
                "a choice takes 1 to {MAX_QUESTION_OPTIONS} options"
            ),
            QuestionKind::YesNo | QuestionKind::Text => ensure!(
                self.options.is_empty(),
                "only \"one\" and \"many\" questions take options"
            ),
        }
        ensure!(
            self.other || self.kind != QuestionKind::Text,
            "a \"text\" question always accepts text"
        );
        for (index, option) in self.options.iter().enumerate() {
            valid_line(&option.label)?;
            option.detail.as_deref().map_or(Ok(()), valid_line)?;
            ensure!(
                !self.options[..index]
                    .iter()
                    .any(|other| other.label == option.label),
                "duplicate option label"
            );
        }
        Ok(())
    }

    /// Return the body of a post asking `questions` and the UTF-8 byte offset where its
    /// Markdown version starts. Everything before that offset is exactly `text`.
    /// Fails if the form is invalid or the whole body exceeds [`MAX_POST_BYTES`].
    pub fn append_markdown(questions: &[Self], text: &str) -> Result<(String, u32)> {
        Self::validate_all(questions)?;
        let mut body = text.to_owned();
        for question in questions {
            separate(&mut body);
            question.write_markdown(&mut body)?;
        }
        separate(&mut body);
        body.push_str("_Reply to this message to answer._");
        ensure!(
            body.len() <= MAX_POST_BYTES,
            "the post and its questions exceed {MAX_POST_BYTES} bytes"
        );
        Ok((body, u32::try_from(text.len())?))
    }

    fn write_markdown(&self, body: &mut String) -> Result<()> {
        let hint = match self.kind {
            QuestionKind::One => "pick one",
            QuestionKind::Many => "pick any",
            QuestionKind::YesNo => "yes or no",
            QuestionKind::Text => "write an answer",
        };
        let optional = if self.optional { ", optional" } else { "" };
        write!(body, "**{}** ({hint}{optional})", Escaped(&self.ask))?;
        if self.kind == QuestionKind::Text {
            return Ok(());
        }
        separate(body);
        let mut number = 0;
        for label in self.choices() {
            number += 1;
            if number > 1 {
                body.push('\n');
            }
            write!(body, "{number}. {}", Escaped(label))?;
            let option = self.options.get(number - 1);
            if let Some(detail) = option.and_then(|option| option.detail.as_ref()) {
                write!(body, ": {}", Escaped(detail))?;
            }
        }
        if self.other {
            write!(body, "\n{}. Something else", number + 1)?;
        }
        Ok(())
    }

    fn validate_answer(&self, answer: &QuestionAnswer) -> Result<()> {
        answer.validate()?;
        if self.kind == QuestionKind::Text {
            ensure!(
                answer.text.is_some() && answer.selected.is_empty() && answer.other.is_none(),
                "a \"text\" question takes only text"
            );
            return Ok(());
        }
        ensure!(answer.text.is_none(), "a choice takes custom text as other");
        ensure!(
            self.other || answer.other.is_none(),
            "this question doesn't accept custom text"
        );
        ensure!(
            answer
                .selected
                .iter()
                .all(|label| self.choices().any(|choice| choice == label)),
            "answer selects an unknown option"
        );
        ensure!(
            self.kind == QuestionKind::Many
                || answer.selected.len() + usize::from(answer.other.is_some()) == 1,
            "this question takes exactly one answer"
        );
        Ok(())
    }

    fn content_bytes(&self) -> usize {
        self.id.len()
            + self.ask.len()
            + self
                .options
                .iter()
                .map(|option| option.label.len() + option.detail.as_ref().map_or(0, String::len))
                .sum::<usize>()
    }
}

/// The user's answer to one question. At least one field is set.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionAnswer {
    /// Exact labels of the selected choices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<String>,
    /// Custom text given instead of, or in addition to, the offered choices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
    /// Answer to a [`QuestionKind::Text`] question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl QuestionAnswer {
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.selected.is_empty() || self.other.is_some() || self.text.is_some(),
            "an empty answer must be omitted"
        );
        ensure!(
            self.selected.len() <= MAX_QUESTION_OPTIONS,
            "too many selected options"
        );
        for (index, label) in self.selected.iter().enumerate() {
            valid_line(label)?;
            ensure!(
                !self.selected[..index].contains(label),
                "duplicate selected option"
            );
        }
        for text in [&self.other, &self.text].into_iter().flatten() {
            ensure!(!text.trim().is_empty(), "answer text is empty");
            valid_post_text(text)?;
        }
        Ok(())
    }

    fn content_bytes(&self) -> usize {
        self.selected.iter().map(String::len).sum::<usize>()
            + self.other.as_ref().map_or(0, String::len)
            + self.text.as_ref().map_or(0, String::len)
    }
}

/// Check bounds only, for messages which don't carry the questions.
pub(crate) fn valid_answers(answers: &QuestionAnswers) -> Result<()> {
    ensure!(answers.len() <= MAX_QUESTIONS, "too many answers");
    for (id, answer) in answers {
        valid_id(id)?;
        answer.validate()?;
    }
    ensure!(
        answers_bytes(answers) <= MAX_POST_BYTES,
        "answers exceed byte limit"
    );
    Ok(())
}

fn answers_bytes(answers: &QuestionAnswers) -> usize {
    answers
        .iter()
        .map(|(id, answer)| id.len() + answer.content_bytes())
        .sum()
}

/// Backend-owned state of a whole form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum QuestionState {
    /// Waiting for the user.
    Open,
    /// Answered by the user. Final.
    Answered {
        /// The user's answer post in the same channel.
        answer_id: MessageId,
        /// Commit time in Unix milliseconds.
        at_ms: u64,
        /// The committed answers.
        answers: QuestionAnswers,
    },
    /// Dismissed by the user without an answer, which is neither a refusal nor consent.
    /// The user can still answer.
    Dismissed {
        /// Commit time in Unix milliseconds.
        at_ms: u64,
    },
    /// Withdrawn by the launch that asked. Final.
    Withdrawn {
        /// Commit time in Unix milliseconds.
        at_ms: u64,
        /// Short single-line explanation from the agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl QuestionState {
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::Open | Self::Dismissed { .. } => Ok(()),
            Self::Answered {
                answer_id, answers, ..
            } => {
                valid_id(answer_id.as_ref())?;
                valid_answers(answers)
            }
            Self::Withdrawn { reason, .. } => valid_reason(reason.as_deref()),
        }
    }

    fn content_bytes(&self) -> usize {
        match self {
            Self::Open | Self::Dismissed { .. } => 0,
            Self::Answered {
                answer_id, answers, ..
            } => answer_id.as_ref().len() + answers_bytes(answers),
            Self::Withdrawn { reason, .. } => reason.as_ref().map_or(0, String::len),
        }
    }
}

/// Questions asked by a post, with their current state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionForm {
    /// Questions in display order.
    pub questions: Vec<Question>,
    /// UTF-8 byte offset in the message text where the Markdown version starts.
    /// Everything before it is exactly the agent's own text, which may be empty.
    pub fallback_start: u32,
    /// Current state of the whole form.
    pub state: QuestionState,
    /// Change-stream position of the last change to `state` or `author_departed`, or zero.
    /// Discard a copy of this form with a lower revision than the one already held.
    pub revision: u64,
    /// The launch that asked has ended, so an answer can no longer wake it. Never reverts,
    /// even if another launch continues the same conversation. This is the last status
    /// recorded while the form could still be answered: once it is answered or withdrawn,
    /// false doesn't mean that the launch is still there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub author_departed: bool,
}

/// Why answers cannot be submitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnswerError {
    /// A required question has no answer.
    Incomplete,
    /// The answer post would exceed [`MAX_POST_BYTES`] in its Markdown version, which can
    /// be longer than the text entered.
    TooLong,
    /// The answers don't fit the questions or contain unsupported text.
    Invalid(String),
}

impl fmt::Display for AnswerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incomplete => f.write_str("a required question has no answer"),
            Self::TooLong => write!(f, "the answer exceeds {MAX_POST_BYTES} bytes"),
            Self::Invalid(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for AnswerError {}

impl QuestionForm {
    /// Check that `answers` is a complete and acceptable submission for this form,
    /// with the same rules as the backend. This doesn't check the form's state.
    pub fn validate_answers(&self, answers: &QuestionAnswers) -> Result<(), AnswerError> {
        self.answer_markdown(answers).map(drop)
    }

    /// Validate `answers` and return the body of the post that records them.
    pub fn answer_markdown(&self, answers: &QuestionAnswers) -> Result<String, AnswerError> {
        if answers_bytes(answers) > MAX_POST_BYTES {
            return Err(AnswerError::TooLong);
        }
        let body = self
            .write_answers(answers)
            .map_err(|error| AnswerError::Invalid(error.to_string()))?
            .ok_or(AnswerError::Incomplete)?;
        if body.len() > MAX_POST_BYTES {
            return Err(AnswerError::TooLong);
        }
        Ok(body)
    }

    /// Return nothing if a required question has no answer.
    fn write_answers(&self, answers: &QuestionAnswers) -> Result<Option<String>> {
        valid_answers(answers)?;
        ensure!(
            answers
                .keys()
                .all(|id| self.questions.iter().any(|question| question.id == *id)),
            "answer to an unknown question"
        );
        let mut body = String::new();
        for question in &self.questions {
            separate(&mut body);
            write!(body, "**{}**", Escaped(&question.ask))?;
            separate(&mut body);
            let Some(answer) = answers.get(&question.id) else {
                if !question.optional {
                    return Ok(None);
                }
                body.push_str("_No answer_");
                continue;
            };
            question.validate_answer(answer)?;
            let mut first = true;
            for label in &answer.selected {
                if !std::mem::take(&mut first) {
                    body.push('\n');
                }
                write!(body, "- {}", Escaped(label))?;
            }
            if let Some(text) = answer.other.as_ref().or(answer.text.as_ref()) {
                if !first {
                    separate(&mut body);
                }
                // The user's own Markdown, kept inside its answer.
                for (index, line) in text.trim().split('\n').enumerate() {
                    write!(body, "{}> {line}", if index == 0 { "" } else { "\n" })?;
                }
            }
        }
        Ok(Some(body))
    }

    pub(crate) fn validate(&self, text: &str) -> Result<()> {
        Question::validate_all(&self.questions)?;
        self.state.validate()?;
        ensure!(
            text.get(self.fallback_start as usize..)
                .is_some_and(|fallback| !fallback.is_empty()),
            "invalid question fallback offset"
        );
        Ok(())
    }

    pub(super) fn content_bytes(&self) -> usize {
        self.questions
            .iter()
            .map(Question::content_bytes)
            .sum::<usize>()
            + size_of::<u32>()
            + size_of::<u64>()
            + self.state.content_bytes()
    }
}

/// Structured content of a post that answers a form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnsweredQuestion {
    /// Post that asked, which this post also replies to.
    pub question: MessageId,
    /// Post sequence of `question`, to read the history around it.
    pub question_sequence: u64,
    /// Agent that asked, with its label when it did.
    pub asker: Participant,
    /// The committed answers.
    pub answers: QuestionAnswers,
}

impl AnsweredQuestion {
    pub(crate) fn validate(&self) -> Result<()> {
        valid_id(self.question.as_ref())?;
        ensure!(self.question_sequence > 0, "zero question sequence");
        self.asker.validate()?;
        ensure!(
            self.asker.kind == ParticipantKind::Agent,
            "only agents can ask questions"
        );
        valid_answers(&self.answers)
    }

    pub(super) fn content_bytes(&self) -> usize {
        self.question.as_ref().len()
            + size_of::<u64>()
            + self.asker.id.as_ref().len()
            + self.asker.display_name.len()
            + answers_bytes(&self.answers)
    }
}

/// Requested change to a form. The first committed submission wins.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum QuestionAction {
    /// Answer an open or dismissed form as the session user.
    Answer {
        /// Complete answers, checked as in [`QuestionForm::validate_answers`].
        answers: QuestionAnswers,
    },
    /// Close an open form without an answer, as the session user.
    Dismiss {},
    /// Close an open form as the exact launch that asked.
    Withdraw {
        /// Single-line explanation for the user, at most [`MAX_QUESTION_REASON_BYTES`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl QuestionAction {
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::Answer { answers } => valid_answers(answers),
            Self::Dismiss {} => Ok(()),
            Self::Withdraw { reason } => valid_reason(reason.as_deref()),
        }
    }
}

impl fmt::Debug for QuestionAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let action = match self {
            Self::Answer { .. } => "Answer",
            Self::Dismiss {} => "Dismiss",
            Self::Withdraw { .. } => "Withdraw",
        };
        f.debug_struct(action).finish_non_exhaustive()
    }
}

/// Open forms in a channel, independent of the read position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenQuestions {
    /// Number of open forms, not of their questions. Never zero.
    pub count: u32,
    /// Oldest post with an open form.
    pub oldest: MessageId,
    /// Post sequence of `oldest`, to read the history around it.
    pub oldest_sequence: u64,
    /// Whether the channel's policy asks to show these forms outside the channel.
    pub needs_attention: bool,
}

impl OpenQuestions {
    pub(crate) fn validate(&self, last_sequence: u64) -> Result<()> {
        valid_id(self.oldest.as_ref())?;
        ensure!(
            self.count > 0
                && (1..=last_sequence).contains(&self.oldest_sequence)
                && u64::from(self.count) <= last_sequence - self.oldest_sequence + 1,
            "invalid open question count"
        );
        Ok(())
    }
}

/// Result of a [`QuestionAction`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestionReceipt {
    /// Exact owning channel.
    pub channel_id: ChannelId,
    /// Post that asked.
    pub message_id: MessageId,
    /// Whether this submission was committed, now or by an identical earlier attempt.
    /// When false, another submission had already settled the form and nothing changed.
    pub accepted: bool,
    /// State when this reply was made, whichever submission caused it.
    pub state: QuestionState,
    /// Revision of the form at the same time, as in [`QuestionForm::revision`].
    pub revision: u64,
    /// As in [`QuestionForm::author_departed`], at the same time.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub author_departed: bool,
    /// Number of wake targets recorded when this submission was committed. This isn't
    /// the number reached, and zero alone doesn't mean that the agent has left.
    pub wake_count: u32,
}

impl QuestionReceipt {
    pub(crate) fn validate(&self) -> Result<()> {
        valid_id(self.channel_id.as_ref())?;
        valid_id(self.message_id.as_ref())?;
        self.state.validate()?;
        ensure!(
            self.accepted || self.wake_count == 0,
            "a rejected submission cannot wake an agent"
        );
        ensure!(
            !self.accepted || self.state != QuestionState::Open,
            "an accepted submission cannot leave the form open"
        );
        Ok(())
    }
}

/// Start a new Markdown block after any existing content.
fn separate(body: &mut String) {
    if !body.is_empty() {
        body.push_str("\n\n");
    }
}

fn valid_reason(reason: Option<&str>) -> Result<()> {
    let Some(reason) = reason else {
        return Ok(());
    };
    ensure!(
        reason.len() <= MAX_QUESTION_REASON_BYTES,
        "a withdrawal reason exceeds {MAX_QUESTION_REASON_BYTES} bytes"
    );
    valid_line(reason)
}

/// Plain text which fits on one line, so it cannot start a Markdown block of its own, and
/// which shows something, in the order it is stored.
fn valid_line(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= MAX_POST_BYTES
            && value.trim() == value
            && !value
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')),
        "question text must be a single line without surrounding spaces"
    );
    ensure!(
        !value
            .chars()
            .any(|c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')),
        "question text cannot override the direction of text"
    );
    ensure!(
        value.chars().any(is_visible),
        "question text must contain a visible character"
    );
    Ok(())
}

fn is_visible(c: char) -> bool {
    // The blank braille pattern is a symbol to Unicode, but has no dots.
    const BRAILLE_BLANK: char = '\u{2800}';
    let category = CodePointMapData::<GeneralCategory>::new().get(c);
    c != BRAILLE_BLANK
        && !GeneralCategoryGroup::Separator
            .union(GeneralCategoryGroup::Other)
            .contains(category)
        && !CodePointSetData::new::<DefaultIgnorableCodePoint>().contains(c)
}

/// Single-line plain text as inline Markdown. Other punctuation has no inline meaning.
struct Escaped<'a>(&'a str);

impl fmt::Display for Escaped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // At the start of a list item, a number or bullet would open a nested list.
        let digits = self.0.bytes().take_while(u8::is_ascii_digit).count();
        for (index, c) in self.0.char_indices() {
            let inline = matches!(
                c,
                '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '&' | '~' | '|' | '$'
            );
            let block = (index == 0 && matches!(c, '#' | '+' | '-' | '='))
                || (digits > 0 && index == digits && matches!(c, '.' | ')'));
            if inline || block {
                f.write_char('\\')?;
            }
            f.write_char(c)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
