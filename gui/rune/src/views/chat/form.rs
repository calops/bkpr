//! The questions an agent's post asks, in every state of their form, and the line of the post
//! that answers one.

use super::post::POST_INSET;
use super::{JUMP_ROOM, TRANSCRIPT, hold};
use crate::app::AppState;
use crate::chat::{Chat, Row, Scroll, form_key};
use crate::icons;
use crate::model::{ChannelRef, Model, Page};
use crate::theme::{self, Palette};
use crate::ui::{
    ChoiceMark, action_surface, announced, body, choice_mark, choice_row, disabled_button,
    form_pill, mono, sans,
};
use bkpr_foreground_transport::{
    ANSWER_NO, ANSWER_YES, AnsweredQuestion, Question, QuestionAnswer, QuestionForm, QuestionKind,
    QuestionState,
};
use bkpr_mobile_core::chat_questions::{
    Blocked, Choice, Field, FormDraft, FormPhase, answerable, answers_with, local_time, sole_yes_no,
};
use rune::{Autocapitalize, El, TextEdit, Tx, col, icon, row, text, text_input};
use std::cell::Cell;
use std::hash::{Hash, Hasher};
use std::mem::discriminant;
use std::rc::Rc;
use std::time::Instant;

/// Inset of a card's content from its border.
const CARD_INSET: f32 = 14.0;
const ACTION_HEIGHT: f32 = 44.0;
const QUESTION_SIZE: f32 = 15.0;
const NOTE_SIZE: f32 = 13.0;
const ACTION_SIZE: f32 = 14.0;
const SOMETHING_ELSE: &str = "Write something else…";

/// How far apart two taps of one run may land, as where Rune counts the taps on one element.
const TAP_SLOP: f32 = 40.0;

/// Where and when a press went down.
///
/// Rune counts a run of taps only on one element. Opening a form puts others under the finger, and
/// the rest of a double tap must not decide there.
#[derive(Clone, Copy)]
pub(crate) struct FormPress {
    pub(crate) at: (f32, f32),
    pub(crate) began: Instant,
}

impl FormPress {
    /// The press `tx` handles. A key or an accessibility action is none.
    fn of(tx: &Tx) -> Option<Self> {
        let press = tx.press_point()?;
        Some(Self {
            at: (press.window_x, press.window_y),
            began: press.started_at().unwrap_or_else(Instant::now),
        })
    }

    /// Whether this is the next press of a run that `last` belongs to.
    fn follows(self, last: Self, tx: &Tx) -> bool {
        let since = self.began.saturating_duration_since(last.began);
        let [dx, dy] = [self.at.0 - last.at.0, self.at.1 - last.at.1];
        since.as_secs_f64() <= tx.double_click_interval() && dx.hypot(dy) <= TAP_SLOP
    }
}

struct AnswerField {
    post: String,
    question: String,
    edit: TextEdit,
}

/// The editors of the forms in the shown transcript. Their text belongs to the drafts in
/// `Chat::composer`, which outlive them.
#[derive(Default)]
pub struct AnswerFields {
    at: Option<ChannelRef>,
    fields: Vec<AnswerField>,
    /// Takes what a field that is gone still types.
    spare: TextEdit,
}

impl AnswerFields {
    /// Have exactly one editor for each text that can be typed into the shown forms.
    pub(crate) fn follow(&mut self, model: &Model) {
        let chat = (model.chat.as_ref()).filter(|_| model.page == Page::Chat);
        let at = chat.and_then(Chat::channel_ref);
        let same = match (&self.at, &at) {
            (Some(was), Some(is)) => {
                was.remote == is.remote
                    && was.session == is.session
                    && was.channel.id == is.channel.id
                    && was.channel.workspace_id == is.channel.workspace_id
            }
            (was, is) => was.is_none() && is.is_none(),
        };
        if !same {
            self.fields.clear();
        }
        self.at = at;
        let Some(chat) = chat else {
            return;
        };
        let mut kept = std::mem::take(&mut self.fields);
        for (row, form) in chat
            .rows()
            .filter_map(|row| Some((row, row.form.as_ref()?)))
        {
            let draft = chat.form_draft(&row.id);
            if !controls(chat, form, draft) {
                continue;
            }
            for question in &form.questions {
                let field = draft.and_then(|draft| draft.field(&question.id));
                if question.kind != QuestionKind::Text
                    && !field.is_some_and(|field| field.has(&Choice::Other))
                {
                    continue;
                }
                let text = field.map_or("", Field::text);
                let known = (kept.iter())
                    .position(|field| field.post == row.id && field.question == question.id);
                let mut field = match known {
                    Some(index) => kept.swap_remove(index),
                    None => AnswerField {
                        post: row.id.clone(),
                        question: question.id.clone(),
                        edit: TextEdit::new(text).with_return_inserts_newline(true),
                    },
                };
                if field.edit.display().0 != text {
                    field.edit.cancel_composition();
                    field.edit.clear_composing_region();
                    field.edit.replace_text(text);
                }
                self.fields.push(field);
            }
        }
    }

    /// Save words that an input method hasn't finished in the drafts they belong to, as `chat`
    /// may be about to send or leave them.
    pub(crate) fn save_unfinished(&self, chat: &mut Chat) {
        for field in self.fields.iter().filter(|field| field.edit.is_composing()) {
            chat.write_answer(&field.post, &field.question, &field.edit.display().0);
        }
    }

    /// The editor of one answer.
    pub(crate) fn get(&self, post: &str, question: &str) -> Option<&TextEdit> {
        (self.fields.iter())
            .find(|field| field.post == post && field.question == question)
            .map(|field| &field.edit)
    }

    pub(crate) fn get_mut(&mut self, post: &str, question: &str) -> &mut TextEdit {
        let mut fields = self.fields.iter_mut();
        match fields.find(|field| field.post == post && field.question == question) {
            Some(field) => &mut field.edit,
            None => {
                self.spare = TextEdit::new("");
                &mut self.spare
            }
        }
    }

    /// The key of the editor being written in.
    pub(crate) fn focused(&self) -> Option<String> {
        (self.fields.iter())
            .find(|field| field.edit.focused)
            .map(|field| field_key(&field.post, &field.question))
    }
}

/// Key of the element an answer is typed into.
pub(crate) fn field_key(post: &str, question: &str) -> String {
    format!("answer-text-{post}-{question}")
}

/// Whether `form` shows what it takes to answer it.
fn controls(chat: &Chat, form: &QuestionForm, draft: Option<&FormDraft>) -> bool {
    if !chat.writable() {
        return false;
    }
    match form.state {
        QuestionState::Open => true,
        QuestionState::Dismissed { .. } => draft.is_some_and(|draft| draft.reopened),
        _ => false,
    }
}

/// Hash what the form of `row`, or the answer it is, shows besides its own questions.
pub(super) fn hash_view(s: &AppState, chat: &Chat, row: &Row, hash: &mut impl Hasher) {
    if let Some(form) = &row.form {
        let draft = chat.form_draft(&row.id);
        (
            discriminant(&form.state),
            form.revision,
            form.author_departed,
            chat.writable(),
            chat.may_fill(&row.id),
            draft,
        )
            .hash(hash);
        for question in &form.questions {
            s.answers.get(&row.id, &question.id).hash(hash);
        }
    }
    if row.answer.is_some() {
        chat.is_unreachable(&row.id).hash(hash);
    }
}

/// What a card draws with.
struct Card<'a> {
    s: &'a AppState,
    chat: &'a Chat,
    row: &'a Row,
    form: &'a QuestionForm,
    draft: Option<&'a FormDraft>,
    /// Whether the answers may change.
    fills: bool,
    /// Whether an attempt may start.
    resolves: bool,
    p: &'a Palette,
    scale: f32,
}

/// The form of `row`.
pub(super) fn card(
    s: &AppState,
    chat: &Chat,
    row: &Row,
    form: &QuestionForm,
    p: &Palette,
    scale: f32,
) -> El {
    let card = Card {
        s,
        chat,
        row,
        form,
        draft: chat.form_draft(&row.id),
        fills: chat.may_fill(&row.id),
        resolves: chat.may_resolve(&row.id),
        p,
        scale,
    };
    let open = controls(chat, form, card.draft);
    let content = if open { card.open() } else { card.settled() };
    col()
        .key(form_key(&row.id))
        .role("group")
        .label(if form.questions.len() == 1 {
            format!("Question from {}", row.author)
        } else {
            format!("{} questions from {}", form.questions.len(), row.author)
        })
        .w_full()
        .mt(4.0)
        .px(CARD_INSET)
        .pt(CARD_INSET)
        .pb(if open { 9.0 } else { CARD_INSET })
        .gap(8.0)
        .radius(14.0)
        .fill(p.canvas)
        .border(1.0, if open { p.amber.alpha(0.55) } else { p.rule })
        .children(content)
}

impl Card<'_> {
    fn note(&self, words: impl Into<String>) -> El {
        body(words, NOTE_SIZE * self.scale, self.p.secondary).w_full()
    }

    fn field(&self, question: &Question) -> Option<&Field> {
        self.draft.and_then(|draft| draft.field(&question.id))
    }

    fn open(&self) -> Vec<El> {
        let sole = sole_yes_no(self.form);
        let writes = |question| {
            (self.field(question)).is_some_and(|field: &Field| field.has(&Choice::Other))
        };
        // First, and as tall as when it offered to open the form: what decides is then below the
        // spot that was pressed, however late another tap lands there.
        let mut content: Vec<_> = match self.form.state {
            QuestionState::Dismissed { at_ms } => vec![self.dismissed(at_ms, true)],
            _ => Vec::new(),
        };
        content.extend(
            (self.form.questions.iter()).map(|question| self.question(question, sole.is_some())),
        );
        if sole.is_none() {
            content.extend(self.departed());
        }
        let typing = |question: &str| {
            let edit = self.s.answers.get(&self.row.id, question)?;
            edit.is_composing().then(|| edit.display().0)
        };
        let filled = answers_with(self.form, self.draft, typing);
        let blocked = match &filled {
            Err(Blocked::Refused(why)) => Some(why.clone()),
            _ => None,
        };
        let notice = (self.draft.and_then(FormDraft::notice)).or(blocked);
        if let Some(notice) = notice {
            content.push(
                announced(self.note(notice).role("status"))
                    .key("form-notice")
                    .w_full(),
            );
        }
        content.push(match sole.filter(|question| !writes(question)) {
            Some(question) => self.short_actions(question),
            None => self.actions(filled.is_ok()),
        });
        content
    }

    fn departed(&self) -> Option<El> {
        let name = &self.row.author;
        self.form.author_departed.then(|| {
            self.note(format!(
                "{name} has left. Your answer will be saved here, but {name} won't see it."
            ))
            .key("departed")
        })
    }

    fn question(&self, question: &Question, sole: bool) -> El {
        let (p, scale) = (self.p, self.scale);
        let hint = match (question.kind, question.optional) {
            (QuestionKind::Many, true) => Some("Pick any · Optional"),
            (QuestionKind::Many, false) => Some("Pick any"),
            (_, true) => Some("Optional"),
            _ => None,
        };
        let heading = col()
            .w_full()
            .gap(2.0)
            .child(
                text(question.ask.clone())
                    .role("heading")
                    .level(3)
                    .font(sans(QUESTION_SIZE * scale, 700.0))
                    .color(p.ink)
                    .wrap_anywhere()
                    .w_full(),
            )
            .children(hint.map(|hint| self.note(hint).key("hint")));
        let first = self.form.questions.first() == Some(question);
        let question_el = col()
            .key(format!("question-{}", question.id))
            .w_full()
            .pt(if first { 0.0 } else { 8.0 })
            .gap(8.0)
            .child(heading)
            .children(self.departed().filter(|_| sole));
        match question.kind {
            QuestionKind::Text => question_el.child(self.editor(question, 88.0)),
            QuestionKind::YesNo => question_el.child(self.yes_no(question, sole)).children(
                (question.other && (!sole || self.has_other(question)))
                    .then(|| self.other(question)),
            ),
            QuestionKind::One | QuestionKind::Many => {
                let options = (question.options.iter())
                    .map(|option| self.option(question, &option.label, option.detail.as_deref()));
                let list = col()
                    .w_full()
                    .gap(7.0)
                    .children(options)
                    .children(question.other.then(|| self.other(question)));
                question_el.child(if question.kind == QuestionKind::One {
                    list.role("radiogroup").label(question.ask.clone())
                } else {
                    list.role("group").label(question.ask.clone())
                })
            }
        }
    }

    fn has_other(&self, question: &Question) -> bool {
        (self.field(question)).is_some_and(|field| field.has(&Choice::Other))
    }

    fn mark(&self, question: &Question) -> ChoiceMark {
        if question.kind == QuestionKind::Many {
            ChoiceMark::Check
        } else {
            ChoiceMark::Radio
        }
    }

    fn choose(
        &self,
        question: &Question,
        choice: Choice,
    ) -> impl Fn(&mut AppState, &mut Tx) + use<> {
        let (post, question) = (self.row.id.clone(), question.id.clone());
        move |s, tx| {
            if repeats(s, tx) {
                return;
            }
            attend(s, tx);
            s.chat(|chat, _| {
                chat.choose_answer(&post, &question, &choice);
                Vec::new()
            });
            if choice == Choice::Other && s.answers.get(&post, &question).is_some() {
                tx.focus_when_shown(field_key(&post, &question), false);
            }
        }
    }

    fn option(&self, question: &Question, label: &str, detail: Option<&str>) -> El {
        let (p, scale) = (self.p, self.scale);
        let choice = Choice::Option(label.to_owned());
        let checked = self.field(question).is_some_and(|field| field.has(&choice));
        let words = col()
            .grow(1.0)
            .min_w(0.0)
            .gap(1.0)
            .child(
                body(label, QUESTION_SIZE * scale, p.ink)
                    .wrap_anywhere()
                    .w_full(),
            )
            .children(detail.map(|detail| self.note(detail).key("detail").wrap_anywhere()));
        choice_row(
            &format!("option-{}-{}-{label}", self.row.id, question.id),
            &match detail {
                Some(detail) => format!("{label}, {detail}"),
                None => label.to_owned(),
            },
            self.mark(question),
            checked,
            self.fills,
            words,
            scale,
            p,
            self.choose(question, choice),
        )
    }

    /// The choice to write something, with the editor in place of its label once it is made.
    fn other(&self, question: &Question) -> El {
        let (p, scale) = (self.p, self.scale);
        let label = if question.kind == QuestionKind::YesNo {
            SOMETHING_ELSE
        } else {
            "Other…"
        };
        let key = format!("other-{}-{}", self.row.id, question.id);
        if !self.has_other(question) {
            return choice_row(
                &key,
                label,
                self.mark(question),
                false,
                self.fills,
                body(label, QUESTION_SIZE * scale, p.ink)
                    .grow(1.0)
                    .min_w(0.0),
                scale,
                p,
                self.choose(question, Choice::Other),
            );
        }
        let kind = self.mark(question);
        let mark = row()
            .key(format!("{key}-mark"))
            .role(kind.role())
            .label(label)
            .checked(true)
            .size(ACTION_HEIGHT, ACTION_HEIGHT)
            .shrink_by(0.0)
            .center()
            .radius(theme::TILE_RADIUS)
            .child(choice_mark(kind, true, self.fills, scale, p));
        let mark = if self.fills {
            mark.focusable(true)
                .on_press(self.choose(question, Choice::Other))
        } else {
            mark.disabled(true)
        };
        row()
            .key(key)
            .w_full()
            .items_start()
            .pr(11.0)
            .pb(6.0)
            .radius(theme::TILE_RADIUS)
            .fill(p.accent.alpha(0.14))
            .border(1.0, p.accent)
            .child(mark)
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .child(self.editor(question, 0.0))
                    .child(rune::el().w_full().h(1.0).fill(p.accent)),
            )
    }

    /// The editor for an answer in words, in a box of its own where `room` asks for one.
    fn editor(&self, question: &Question, room: f32) -> El {
        let (p, scale) = (self.p, self.scale);
        let Some(edit) = self.s.answers.get(&self.row.id, &question.id) else {
            // Every change of the chat makes the editors its forms need before they are drawn.
            return rune::el();
        };
        let (post, id) = (self.row.id.clone(), question.id.clone());
        let (typed_post, typed_id) = (post.clone(), id.clone());
        let editor = text_input(edit, sans(QUESTION_SIZE * scale, 400.0))
            .key(field_key(&post, &id))
            .label(format!("Your answer to: {}", question.ask))
            .placeholder("Your answer", p.muted)
            .color(p.ink)
            .w_full()
            .wrap_anywhere()
            .autocapitalize(Autocapitalize::Sentences)
            .autocorrect(true)
            .disabled(!self.fills)
            .on_edit(move |s: &mut AppState| s.answers.get_mut(&post, &id))
            .on_input_change(move |s: &mut AppState, tx: &mut Tx| {
                attend(s, tx);
                s.answer_typed(&typed_post, &typed_id);
            });
        if room > 0.0 {
            editor
                .min_h(room)
                .px(11.0)
                .py(10.0)
                .radius(theme::TILE_RADIUS)
                .fill(p.card_face)
                .border(1.0, p.rule)
                .focus_border(p.accent)
        } else {
            editor.min_h(ACTION_HEIGHT).py(11.0)
        }
    }

    /// Yes and No side by side. The only question of a form is answered by pressing one.
    fn yes_no(&self, question: &Question, sole: bool) -> El {
        let (p, scale) = (self.p, self.scale);
        let key = if sole {
            decision_key(&self.row.id)
        } else {
            "choices".into()
        };
        let enabled = if sole { self.resolves } else { self.fills };
        let button = |label: &'static str| {
            let choice = Choice::Option(label.into());
            let checked = !sole && self.field(question).is_some_and(|field| field.has(&choice));
            let face =
                row()
                    .grow(1.0)
                    .min_w(0.0)
                    .min_h(ACTION_HEIGHT)
                    .px(10.0)
                    .py(8.0)
                    .center()
                    .radius(ACTION_HEIGHT / 2.0)
                    .border(1.0, if checked { p.accent } else { p.rule })
                    .gap(8.0)
                    .fill(if checked {
                        p.accent.alpha(0.14)
                    } else {
                        rune::Color::TRANSPARENT
                    })
                    // Color alone would not tell the chosen one.
                    .children(checked.then(|| {
                        choice_mark(ChoiceMark::Radio, true, enabled, scale, p).key("chosen")
                    }))
                    .child(
                        text(label)
                            .font(sans(QUESTION_SIZE * scale, 500.0))
                            .color(if enabled { p.ink } else { p.muted }),
                    );
            let key = format!("option-{}-{}-{label}", self.row.id, question.id);
            let post = self.row.id.clone();
            let choose = self.choose(question, choice);
            let button = action_surface(
                face,
                &key,
                label,
                enabled,
                p,
                move |s: &mut AppState, tx: &mut Tx| {
                    if sole {
                        submit(s, &post, tx, |chat, post| chat.answer_now(post, label));
                    } else {
                        choose(s, tx);
                    }
                },
            );
            let button = if sole {
                button
            } else {
                button.role("radio").checked(checked)
            };
            if enabled {
                button
            } else {
                disabled_button(button)
            }
        };
        row()
            .key(key)
            .w_full()
            .gap(9.0)
            .child(button(ANSWER_YES))
            .child(button(ANSWER_NO))
    }

    /// What else can be done with a form that Yes or No answers.
    fn short_actions(&self, question: &Question) -> El {
        row()
            .key(actions_key(&self.row.id))
            .w_full()
            .gap(9.0)
            .flex_wrap()
            .children(question.other.then(|| {
                self.text_action(
                    "other",
                    SOMETHING_ELSE,
                    self.fills,
                    self.choose(question, Choice::Other),
                )
            }))
            .child(rune::el().grow(1.0))
            .child(self.withdrawal())
            .children(self.check())
    }

    fn actions(&self, complete: bool) -> El {
        let post = self.row.id.clone();
        row()
            .key(actions_key(&self.row.id))
            .w_full()
            .gap(9.0)
            .justify_end()
            .flex_wrap()
            .children(self.check())
            .child(self.withdrawal())
            .child(form_pill(
                &format!("send-{post}"),
                "Send answer",
                true,
                complete && self.resolves,
                self.scale,
                self.p,
                move |s: &mut AppState, tx: &mut Tx| {
                    submit(s, &post, tx, |chat, post| chat.answer_form(post));
                },
            ))
    }

    /// Dismiss an open form, or put away the controls of one that was dismissed.
    fn withdrawal(&self) -> El {
        let post = self.row.id.clone();
        if matches!(self.form.state, QuestionState::Open) {
            form_pill(
                &format!("dismiss-{post}"),
                "Dismiss",
                false,
                self.resolves,
                self.scale,
                self.p,
                move |s: &mut AppState, tx: &mut Tx| {
                    submit(s, &post, tx, |chat, post| chat.dismiss_form(post));
                },
            )
        } else {
            form_pill(
                &format!("cancel-{post}"),
                "Cancel",
                false,
                self.fills,
                self.scale,
                self.p,
                move |s: &mut AppState, tx: &mut Tx| reopen(s, &post, false, tx),
            )
        }
    }

    /// The way on from an attempt whose outcome is still unknown.
    fn check(&self) -> Option<El> {
        let unknown = self
            .draft
            .is_some_and(|draft| draft.phase == FormPhase::Unknown);
        let post = self.row.id.clone();
        unknown.then(|| {
            form_pill(
                &format!("check-{post}"),
                "Check again",
                true,
                self.chat.live(),
                self.scale,
                self.p,
                move |s: &mut AppState, tx: &mut Tx| {
                    leave_control(tx);
                    s.chat(|chat, _| chat.check_form(&post));
                },
            )
        })
    }

    fn text_action(
        &self,
        name: &str,
        label: &str,
        enabled: bool,
        action: impl Fn(&mut AppState, &mut Tx) + 'static,
    ) -> El {
        let p = self.p;
        let button = action_surface(
            row()
                .min_h(ACTION_HEIGHT)
                .min_w(0.0)
                .max_w_full()
                .shrink_by(1.0)
                .radius(theme::TILE_RADIUS)
                .center_y()
                .child(
                    body(
                        label,
                        ACTION_SIZE * self.scale,
                        if enabled { p.accent } else { p.muted },
                    )
                    .min_w(0.0)
                    .max_w_full()
                    .shrink_by(1.0),
                ),
            &format!("{name}-{}", self.row.id),
            label,
            enabled,
            p,
            action,
        );
        if enabled {
            button
        } else {
            disabled_button(button)
        }
    }

    fn settled(&self) -> Vec<El> {
        let (p, scale) = (self.p, self.scale);
        let given = match &self.form.state {
            QuestionState::Answered { answers, .. } => Some(answers),
            _ => None,
        };
        let mut content: Vec<_> = (self.form.questions.iter())
            .map(|question| {
                let answer = given.map(|answers| {
                    let words = answers.get(&question.id).map(spoken);
                    let ink = if words.is_some() { p.ink } else { p.muted };
                    body(
                        words.unwrap_or_else(|| "No answer".into()),
                        QUESTION_SIZE * scale,
                        ink,
                    )
                    .wrap_anywhere()
                    .selectable(true)
                    .w_full()
                });
                col()
                    .key(format!("question-{}", question.id))
                    .w_full()
                    .gap(2.0)
                    .child(self.note(question.ask.clone()).wrap_anywhere())
                    .children(answer)
            })
            .collect();
        match &self.form.state {
            QuestionState::Answered { at_ms, .. } => content.push(
                row()
                    .key("outcome")
                    .w_full()
                    .gap(5.0)
                    .center_y()
                    .child(
                        icon(&icons::CHECK, 14.0 * scale)
                            .color(p.green)
                            .a11y_hidden(),
                    )
                    .child(
                        body(
                            format!("You answered{}", at(*at_ms)),
                            NOTE_SIZE * scale,
                            p.green,
                        )
                        .min_w(0.0),
                    ),
            ),
            QuestionState::Dismissed { at_ms } => content.push(self.dismissed(*at_ms, false)),
            QuestionState::Withdrawn { at_ms, reason } => content.push(
                col()
                    .key("outcome")
                    .w_full()
                    .gap(2.0)
                    .child(self.note(format!("Withdrawn{}", at(*at_ms))))
                    .children(reason.as_ref().map(|reason| {
                        body(reason.clone(), NOTE_SIZE * scale, p.ink)
                            .key("reason")
                            .wrap_anywhere()
                            .w_full()
                    })),
            ),
            QuestionState::Open => {}
        }
        if !self.chat.writable() && answerable(&self.form.state) {
            content.extend(self.unanswerable());
        }
        content
    }

    /// When the form was dismissed, and the way to answer it still unless that is `taken`.
    fn dismissed(&self, at_ms: u64, taken: bool) -> El {
        let (p, scale) = (self.p, self.scale);
        let post = self.row.id.clone();
        let line = row()
            .key(outcome_key(&post))
            .w_full()
            .gap(12.0)
            .center_y()
            .flex_wrap()
            .child(body(
                format!("Dismissed{}", at(at_ms)),
                NOTE_SIZE * scale,
                p.secondary,
            ));
        if taken {
            let words = body("Answering anyway", ACTION_SIZE * scale, p.secondary).min_w(0.0);
            let words = row()
                .min_h(ACTION_HEIGHT)
                .min_w(0.0)
                .center_y()
                .child(words);
            line.child(words.key("answering"))
        } else if self.chat.writable() {
            let open = move |s: &mut AppState, tx: &mut Tx| reopen(s, &post, true, tx);
            line.child(self.text_action("reopen", "Answer anyway", self.fills, open))
        } else {
            line
        }
    }

    /// What was filled in, and why it can't be sent from a channel that takes no posts.
    fn unanswerable(&self) -> Vec<El> {
        let mut content = Vec::new();
        for question in &self.form.questions {
            let Some(field) = self.field(question) else {
                continue;
            };
            let options = question.options.iter().map(|option| option.label.as_str());
            let chosen = (options.chain([ANSWER_YES, ANSWER_NO]))
                .filter(|label| field.has(&Choice::Option((*label).to_owned())));
            let writes = question.kind == QuestionKind::Text || field.has(&Choice::Other);
            let words: Vec<_> = (chosen.chain(writes.then(|| field.text())))
                .filter(|words| !words.is_empty())
                .collect();
            if !words.is_empty() {
                content.push(
                    body(words.join(", "), QUESTION_SIZE * self.scale, self.p.ink)
                        .key(format!("kept-{}", question.id))
                        .selectable(true)
                        .w_full(),
                );
            }
        }
        let why = if content.is_empty() {
            "This channel is now read-only, so this can't be answered."
        } else {
            "Not sent: this channel is now read-only. Your answer is kept here."
        };
        // An attempt from before may still have arrived.
        let doubt = (self.draft.filter(|draft| !draft.editable())).and_then(FormDraft::notice);
        let why = doubt.unwrap_or_else(|| why.into());
        content.push(announced(self.note(why).role("status")).key("read-only"));
        content.extend(self.check());
        content
    }
}

/// The time of a change, after what happened.
fn at(ms: u64) -> String {
    match local_time(ms) {
        Some(time) => format!(" · {}", time.format("%H:%M")),
        None => String::new(),
    }
}

fn actions_key(post: &str) -> String {
    format!("form-actions-{post}")
}

fn decision_key(post: &str) -> String {
    format!("form-decision-{post}")
}

fn outcome_key(post: &str) -> String {
    format!("form-outcome-{post}")
}

/// The rows of a post's form that send something, one of which may be missing.
pub(super) fn deciding(post: &str) -> [String; 2] {
    [actions_key(post), decision_key(post)]
}

/// Keep what sends the form of `post` where it is on the screen through a change of that form,
/// such as a notice above it.
pub(crate) fn keep_actions(s: &AppState, post: &str, tx: &mut Tx) {
    if (s.model.chat.as_ref()).is_none_or(|chat| chat.position.follows || chat.scroll.is_some()) {
        return;
    }
    let key = actions_key(post);
    tx.read_presented(key.clone(), move |s: &mut AppState, shown, tx| {
        let [top, bottom] = s.chat_band.get();
        // Up to the composer, as nothing floats over them.
        if let Some(([_, y, _, h], _)) = shown
            && y >= top
            && y + h <= bottom + JUMP_ROOM
        {
            tx.keep_on_screen(key);
        }
    });
}

/// An answer as one line of text, in the order the form shows.
fn spoken(answer: &QuestionAnswer) -> String {
    (answer.selected.iter())
        .chain(&answer.other)
        .chain(&answer.text)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Keep the transcript in place while the user fills in a form, so posts that arrive don't move it
/// from under their finger.
fn attend(s: &mut AppState, tx: &mut Tx) {
    let followed = (s.model.chat.as_ref()).is_some_and(|chat| chat.position.follows);
    if followed {
        hold(s, tx);
        if let Some(chat) = &mut s.model.chat {
            chat.rests_at_end = true;
        }
    }
}

/// Whether this press is the rest of a double tap that opened or closed a form.
fn repeats(s: &mut AppState, tx: &Tx) -> bool {
    let press = FormPress::of(tx);
    let repeats = (press.zip(s.form_press)).is_some_and(|(press, last)| press.follows(last, tx));
    if repeats {
        s.form_press = press;
    }
    repeats
}

/// Start an attempt at the form of `post`. Where the form was filled in at the end of the chat,
/// that is followed again.
fn submit(
    s: &mut AppState,
    post: &str,
    tx: &mut Tx,
    attempt: impl FnOnce(&mut Chat, &str) -> Vec<crate::model::Command>,
) {
    if repeats(s, tx) {
        return;
    }
    keep_actions(s, post, tx);
    let mut sent = false;
    s.chat(|chat, _| {
        let commands = attempt(chat, post);
        sent = !commands.is_empty();
        if sent && chat.rests_at_end {
            chat.rests_at_end = false;
            chat.position.follows = true;
            chat.scroll = Some(Scroll::Latest);
        }
        commands
    });
    if sent {
        leave_control(tx);
    }
}

/// Give up the focus of a control that goes or takes no more input. Rune would hand it to another
/// field, which opens the soft keyboard.
fn leave_control(tx: &mut Tx) {
    tx.focus(TRANSCRIPT, false);
}

fn reopen(s: &mut AppState, post: &str, open: bool, tx: &mut Tx) {
    if repeats(s, tx) {
        return;
    }
    s.form_press = FormPress::of(tx);
    attend(s, tx);
    leave_control(tx);
    s.chat(|chat, _| {
        chat.reopen_form(post, open);
        Vec::new()
    });
    if open {
        show_opened(post, tx);
    }
}

/// Show the end of the form of `post`, which opens. If that is out of sight, the card grows
/// upwards: its last row, which sends no Yes or No, takes the place of the one that was pressed.
fn show_opened(post: &str, tx: &mut Tx) {
    let (card, actions) = (form_key(post), actions_key(post));
    tx.read_layout(outcome_key(post), move |_: &mut AppState, pressed, tx| {
        let Some([_, y, _, h]) = pressed else {
            return;
        };
        let pressed = y + h;
        let top = Rc::new(Cell::new(None));
        let found = Rc::clone(&top);
        // Reads asked for by another see the open form.
        tx.read_layout(card, move |_: &mut AppState, card, _| found.set(card));
        tx.read_layout(actions, move |s: &mut AppState, actions, tx| {
            let (Some([_, card, ..]), Some([_, y, _, h])) = (top.get(), actions) else {
                return;
            };
            let [top, bottom] = s.chat_band.get();
            let Some(chat) = s.model.chat.as_ref().filter(|_| y + h > bottom) else {
                return;
            };
            let by = (y + h - pressed).min(card - top).max(0.0);
            tx.scroll_to_instant(TRANSCRIPT, 0.0, chat.position.offset + by);
        });
    });
}

/// The line that stands for a post that answers a form. `details` is what the post says, shown
/// where the form can't be.
pub(super) fn answer_line(
    chat: &Chat,
    post: &Row,
    answer: &AnsweredQuestion,
    time: Option<El>,
    details: impl FnOnce() -> El,
    p: &Palette,
    scale: f32,
) -> El {
    let id = post.id.clone();
    let asker = &answer.asker.display_name;
    let (ink, face, rim) = p.chat_user();
    let line = row()
        .w_full()
        .min_h(ACTION_HEIGHT)
        .px(POST_INSET)
        .py(8.0)
        .gap(8.0)
        .center_y()
        .radius(14.0)
        .fill(face)
        .border(1.0, rim)
        .child(
            text("You")
                .font(mono(13.5 * scale, 700.0))
                .color(ink)
                .shrink_by(0.0),
        )
        .child(
            text(format!("answered {asker}"))
                .font(sans(13.5 * scale, 400.0))
                .color(p.secondary)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .children(time.map(|time| time.shrink_by(0.0)));
    let line = action_surface(
        line,
        &format!("answer-{id}"),
        &format!("You answered {asker}. Show the question"),
        true,
        p,
        {
            let id = id.clone();
            move |s: &mut AppState| s.chat(|chat, _| chat.find_question(&id))
        },
    );
    let unreachable = chat.is_unreachable(&id).then(|| {
        col()
            .key("answer-details")
            .w_full()
            .px(POST_INSET)
            .gap(6.0)
            .child(announced(
                body(
                    "Couldn't open the question. This is what you answered:",
                    NOTE_SIZE * scale,
                    p.secondary,
                )
                .w_full(),
            ))
            .child(details())
    });
    col().w_full().gap(8.0).child(line).children(unreachable)
}
