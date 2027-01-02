//! Native codecs for structured questions and their answers.

use super::*;

pub(super) fn write_questions(
    b: &mut Builder,
    values: &[Question],
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<[Offset<g::Question>]>> {
    write_vector(b, values, budget, |b, value, budget| {
        budget.node(depth)?;
        let id = write_text(b, &value.id, budget)?;
        let ask = write_text(b, &value.ask, budget)?;
        let options = write_nonempty(b, &value.options, budget, |b, option, budget| {
            budget.node(depth + 1)?;
            let label = write_text(b, &option.label, budget)?;
            let detail = write_optional_text(b, option.detail.as_deref(), budget)?;
            Ok(g::QuestionOption::create(b, label, detail))
        })?;
        Ok(g::Question::create(
            b,
            id,
            ask,
            g::QuestionKind::from(value.kind),
            options,
            value.other,
            value.optional,
        ))
    })
}

/// The owning post or form validates the questions as a whole.
pub(super) fn read_questions<'a>(
    values: Vector<'a, planus::Result<g::QuestionRef<'a>>>,
    budget: &mut Budget,
    depth: usize,
) -> Result<Vec<Question>> {
    read_vector(values, MAX_QUESTIONS, budget, |value, budget| {
        budget.node(depth)?;
        Ok(Question {
            id: read_id(value.id()?, budget)?,
            ask: read_text(value.ask()?, budget)?,
            kind: value.kind()?.into(),
            options: value
                .options()?
                .map(|options| {
                    read_vector(options, MAX_QUESTION_OPTIONS, budget, |option, budget| {
                        budget.node(depth + 1)?;
                        Ok(QuestionOption {
                            label: read_text(option.label()?, budget)?,
                            detail: read_optional_text(option.detail()?, budget)?,
                        })
                    })
                })
                .transpose()?
                .unwrap_or_default(),
            other: value.other()?,
            optional: value.optional()?,
        })
    })
}

fn write_answers(
    b: &mut Builder,
    answers: &QuestionAnswers,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<[Offset<g::QuestionAnswer>]>> {
    valid_answers(answers)?;
    let answers: Vec<_> = answers.iter().collect();
    write_vector(b, &answers, budget, |b, (id, answer), budget| {
        budget.node(depth)?;
        let id = write_text(b, id, budget)?;
        let selected = write_nonempty(b, &answer.selected, budget, |b, label, budget| {
            write_text(b, label, budget)
        })?;
        let other = write_optional_text(b, answer.other.as_deref(), budget)?;
        let text = write_optional_text(b, answer.text.as_deref(), budget)?;
        Ok(g::QuestionAnswer::create(b, id, selected, other, text))
    })
}

fn read_answers<'a>(
    values: Vector<'a, planus::Result<g::QuestionAnswerRef<'a>>>,
    budget: &mut Budget,
    depth: usize,
) -> Result<QuestionAnswers> {
    let entries = read_vector(values, MAX_QUESTIONS, budget, |value, budget| {
        budget.node(depth)?;
        Ok((
            read_id(value.question_id()?, budget)?,
            QuestionAnswer {
                selected: value
                    .selected()?
                    .map(|labels| {
                        read_vector(labels, MAX_QUESTION_OPTIONS, budget, |label, budget| {
                            read_text(label, budget)
                        })
                    })
                    .transpose()?
                    .unwrap_or_default(),
                other: read_optional_text(value.other()?, budget)?,
                text: read_optional_text(value.text()?, budget)?,
            },
        ))
    })?;
    let count = entries.len();
    let answers = QuestionAnswers::from_iter(entries);
    ensure!(answers.len() == count, "duplicate answer to a question");
    valid_answers(&answers)?;
    Ok(answers)
}

fn write_state(
    b: &mut Builder,
    state: &QuestionState,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::QuestionState>> {
    use g::QuestionState as G;
    budget.node(depth)?;
    state.validate()?;
    Ok(match state {
        QuestionState::Open => {
            let offset = g::QuestionStateOpen::create(b);
            G::create_question_state_open(b, offset)
        }
        QuestionState::Answered {
            answer_id,
            at_ms,
            answers,
        } => {
            let id = write_text(b, answer_id.as_ref(), budget)?;
            let answers = write_answers(b, answers, budget, depth + 1)?;
            let offset = g::QuestionStateAnswered::create(b, id, *at_ms, answers);
            G::create_question_state_answered(b, offset)
        }
        QuestionState::Dismissed { at_ms } => {
            let offset = g::QuestionStateDismissed::create(b, *at_ms);
            G::create_question_state_dismissed(b, offset)
        }
        QuestionState::Withdrawn { at_ms, reason } => {
            let reason = write_optional_text(b, reason.as_deref(), budget)?;
            let offset = g::QuestionStateWithdrawn::create(b, *at_ms, reason);
            G::create_question_state_withdrawn(b, offset)
        }
    })
}

fn read_state(
    value: g::QuestionStateRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<QuestionState> {
    use g::QuestionStateRef as R;
    budget.node(depth)?;
    let state = match value {
        R::QuestionStateOpen(_) => QuestionState::Open,
        R::QuestionStateAnswered(v) => QuestionState::Answered {
            answer_id: MessageId(read_id(v.answer_id()?, budget)?),
            at_ms: v.at_ms()?,
            answers: read_answers(v.answers()?, budget, depth + 1)?,
        },
        R::QuestionStateDismissed(v) => QuestionState::Dismissed { at_ms: v.at_ms()? },
        R::QuestionStateWithdrawn(v) => QuestionState::Withdrawn {
            at_ms: v.at_ms()?,
            reason: read_optional_text(v.reason()?, budget)?,
        },
    };
    state.validate()?;
    Ok(state)
}

/// The owning message validates the form against its text.
pub(super) fn write_form(
    b: &mut Builder,
    form: &QuestionForm,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::QuestionForm>> {
    budget.node(depth)?;
    let questions = write_questions(b, &form.questions, budget, depth + 1)?;
    let state = write_state(b, &form.state, budget, depth + 1)?;
    Ok(g::QuestionForm::create(
        b,
        questions,
        form.fallback_start,
        state,
        form.revision,
        form.author_departed,
    ))
}

pub(super) fn read_form(
    value: g::QuestionFormRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<QuestionForm> {
    budget.node(depth)?;
    Ok(QuestionForm {
        questions: read_questions(value.questions()?, budget, depth + 1)?,
        fallback_start: value.fallback_start()?,
        state: read_state(value.state()?, budget, depth + 1)?,
        revision: value.revision()?,
        author_departed: value.author_departed()?,
    })
}

pub(super) fn write_answered(
    b: &mut Builder,
    value: &AnsweredQuestion,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::AnsweredQuestion>> {
    budget.node(depth)?;
    let question = write_text(b, value.question.as_ref(), budget)?;
    let asker = write_participant(b, &value.asker, budget, depth + 1)?;
    let answers = write_answers(b, &value.answers, budget, depth + 1)?;
    Ok(g::AnsweredQuestion::create(
        b,
        question,
        value.question_sequence,
        asker,
        answers,
    ))
}

pub(super) fn read_answered(
    value: g::AnsweredQuestionRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<AnsweredQuestion> {
    budget.node(depth)?;
    Ok(AnsweredQuestion {
        question: MessageId(read_id(value.question()?, budget)?),
        question_sequence: value.question_sequence()?,
        asker: read_participant(value.asker()?, budget, depth + 1)?,
        answers: read_answers(value.answers()?, budget, depth + 1)?,
    })
}

pub(super) fn write_action(
    b: &mut Builder,
    action: &QuestionAction,
    budget: &mut Budget,
    depth: usize,
) -> Result<UnionOffset<g::QuestionAction>> {
    use g::QuestionAction as G;
    budget.node(depth)?;
    Ok(match action {
        QuestionAction::Answer { answers } => {
            let answers = write_answers(b, answers, budget, depth + 1)?;
            let offset = g::QuestionActionAnswer::create(b, answers);
            G::create_question_action_answer(b, offset)
        }
        QuestionAction::Dismiss {} => {
            let offset = g::QuestionActionDismiss::create(b);
            G::create_question_action_dismiss(b, offset)
        }
        QuestionAction::Withdraw { reason } => {
            let reason = write_optional_text(b, reason.as_deref(), budget)?;
            let offset = g::QuestionActionWithdraw::create(b, reason);
            G::create_question_action_withdraw(b, offset)
        }
    })
}

pub(super) fn read_action(
    value: g::QuestionActionRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<QuestionAction> {
    use g::QuestionActionRef as R;
    budget.node(depth)?;
    Ok(match value {
        R::QuestionActionAnswer(v) => QuestionAction::Answer {
            answers: read_answers(v.answers()?, budget, depth + 1)?,
        },
        R::QuestionActionDismiss(_) => QuestionAction::Dismiss {},
        R::QuestionActionWithdraw(v) => QuestionAction::Withdraw {
            reason: read_optional_text(v.reason()?, budget)?,
        },
    })
}

pub(super) fn write_receipt(
    b: &mut Builder,
    receipt: &QuestionReceipt,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::ChannelResponseQuestionResolved>> {
    receipt.validate()?;
    let channel = write_text(b, receipt.channel_id.as_ref(), budget)?;
    let message = write_text(b, receipt.message_id.as_ref(), budget)?;
    let state = write_state(b, &receipt.state, budget, depth)?;
    Ok(g::ChannelResponseQuestionResolved::create(
        b,
        channel,
        message,
        receipt.accepted,
        state,
        receipt.revision,
        receipt.author_departed,
        receipt.wake_count,
    ))
}

pub(super) fn read_receipt(
    value: g::ChannelResponseQuestionResolvedRef<'_>,
    budget: &mut Budget,
    depth: usize,
) -> Result<QuestionReceipt> {
    let receipt = QuestionReceipt {
        channel_id: ChannelId(read_id(value.channel_id()?, budget)?),
        message_id: MessageId(read_id(value.message_id()?, budget)?),
        accepted: value.accepted()?,
        state: read_state(value.state()?, budget, depth)?,
        revision: value.revision()?,
        author_departed: value.author_departed()?,
        wake_count: value.wake_count()?,
    };
    receipt.validate()?;
    Ok(receipt)
}

pub(super) fn write_open(
    b: &mut Builder,
    open: &OpenQuestions,
    last_sequence: u64,
    budget: &mut Budget,
    depth: usize,
) -> Result<Offset<g::OpenQuestions>> {
    budget.node(depth)?;
    open.validate(last_sequence)?;
    let oldest = write_text(b, open.oldest.as_ref(), budget)?;
    Ok(g::OpenQuestions::create(
        b,
        open.count,
        oldest,
        open.oldest_sequence,
        open.needs_attention,
    ))
}

pub(super) fn read_open(
    value: g::OpenQuestionsRef<'_>,
    last_sequence: u64,
    budget: &mut Budget,
    depth: usize,
) -> Result<OpenQuestions> {
    budget.node(depth)?;
    let open = OpenQuestions {
        count: value.count()?,
        oldest: MessageId(read_id(value.oldest()?, budget)?),
        oldest_sequence: value.oldest_sequence()?,
        needs_attention: value.needs_attention()?,
    };
    open.validate(last_sequence)?;
    Ok(open)
}

fn read_optional_text(value: Option<&str>, budget: &mut Budget) -> Result<Option<String>> {
    value.map(|value| read_text(value, budget)).transpose()
}

fn write_nonempty<T, G: ?Sized>(
    b: &mut Builder,
    values: &[T],
    budget: &mut Budget,
    write: impl FnMut(&mut Builder, &T, &mut Budget) -> Result<Offset<G>>,
) -> Result<Option<Offset<[Offset<G>]>>> {
    (!values.is_empty())
        .then(|| write_vector(b, values, budget, write))
        .transpose()
}
