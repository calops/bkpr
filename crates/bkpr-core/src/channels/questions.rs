//! Durable forms asked by agents: state, submissions, wakes and departures.
//!
//! A form's state, its answer post, its wake and its change record commit together.
use super::{
    ChannelAuthority, ChannelId, ChannelPost, ChannelResponse, ChannelRoutes, ChannelSummary,
    MessageId, MessageSummary, ParticipantKind, PostIntent, RosterScope, Store, StoredChannel,
    WAKE_CAPACITY, WakeTarget, WorkspaceParticipant, catalog, insert_post, insert_wakes, json,
    new_id, optional_wake_access, require_user, unix_time_ms,
};
use anyhow::{Context, Result, bail, ensure};
use bkpr_protocol::channels::{
    AnsweredQuestion, OpenQuestions, Question, QuestionAction, QuestionForm, QuestionReceipt,
    QuestionState,
};
use pulldown_cmark::{Event, Options, Parser, Tag};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json as value};
use sha2::{Digest, Sha256};

/// A wake leaves structured answers above this size to an explicit read.
const MAX_WAKE_ANSWERS: usize = 4096;

struct StoredForm {
    form: QuestionForm,
    launch: String,
    sequence: u64,
    channel: String,
}

/// One requested change to a form, with its caller-chosen retry key.
pub(super) struct Submission {
    pub(super) channel_id: ChannelId,
    pub(super) message_id: MessageId,
    pub(super) key: String,
    pub(super) action: QuestionAction,
}

pub(super) fn migrate(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(include_str!("questions.sql"))?;
    for (table, column, kind) in [
        ("channels", "question_change", "INTEGER NOT NULL DEFAULT 0"),
        ("notification_work", "question_outcome", "TEXT"),
    ] {
        let present: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
            [table, column],
            |row| row.get(0),
        )?;
        if !present {
            tx.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind};"))?;
        }
    }
    Ok(())
}

/// Append the Markdown version of a form to the post that asks it, and return its offset.
pub(super) fn append_fallback(
    post: &mut ChannelPost,
    authority: &ChannelAuthority,
    direct: bool,
) -> Result<u32> {
    ensure!(
        authority.actor.kind == ParticipantKind::Agent,
        "questions require agent authority"
    );
    ensure!(
        !direct,
        "questions need a channel that the user is a member of"
    );
    let (body, start) = Question::append_markdown(&post.questions, &post.text)?;
    ensure!(
        starts_new_block(&body, start as usize),
        "the post text leaves a code or HTML block open, which would hide its questions; close it"
    );
    post.text = body;
    Ok(start)
}

/// Whether the questions appended at `offset` start a top-level paragraph of their own.
fn starts_new_block(body: &str, offset: usize) -> bool {
    let appended = &body[offset..];
    let first = body.len() - appended.trim_start_matches('\n').len();
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    let mut depth = 0_usize;
    for (event, range) in Parser::new_ext(body, options).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 && range.start >= first {
                    return range.start == first && matches!(tag, Tag::Paragraph);
                }
                depth += 1;
            }
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
    false
}

/// Record the form of a post inserted by the same transaction.
pub(super) fn insert_form(
    tx: &Transaction<'_>,
    channel: &ChannelId,
    message: &MessageSummary,
    launch: &str,
    (questions, fallback_start): (&[Question], u32),
    attention: bool,
) -> Result<()> {
    tx.execute(
        "INSERT INTO question_forms(message_id,channel_id,sequence,launch_id,questions,
                                    fallback_start,attention,status,state)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            message.id.as_ref(),
            channel.as_ref(),
            message.sequence,
            launch,
            serde_json::to_string(questions)?,
            fallback_start,
            attention,
            status(&QuestionState::Open),
            serde_json::to_string(&QuestionState::Open)?,
        ],
    )?;
    Ok(())
}

fn status(state: &QuestionState) -> &'static str {
    match state {
        QuestionState::Open => "open",
        QuestionState::Dismissed { .. } => "dismissed",
        QuestionState::Answered { .. } => "answered",
        QuestionState::Withdrawn { .. } => "withdrawn",
    }
}

fn stored_form(connection: &Connection, id: &MessageId) -> Result<Option<StoredForm>> {
    Ok(connection
        .prepare(
            "SELECT questions,fallback_start,state,revision,author_departed,launch_id,sequence,channel_id
             FROM question_forms WHERE message_id=?1",
        )?
        .query_row([id.as_ref()], |row| {
            Ok(StoredForm {
                form: QuestionForm {
                    questions: json(row, 0)?,
                    fallback_start: row.get(1)?,
                    state: json(row, 2)?,
                    revision: row.get(3)?,
                    author_departed: row.get(4)?,
                },
                launch: row.get(5)?,
                sequence: row.get(6)?,
                channel: row.get(7)?,
            })
        })
        .optional()?)
}

/// The form a message asks, if it asks one.
pub(super) fn form(
    connection: &Connection,
    message: &MessageSummary,
) -> Result<Option<Box<QuestionForm>>> {
    if message.author.kind != ParticipantKind::Agent || message.intent != PostIntent::Question {
        return Ok(None);
    }
    Ok(stored_form(connection, &message.id)?.map(|stored| Box::new(stored.form)))
}

/// The form a message answers, if it was submitted as an answer.
pub(super) fn answer(
    connection: &Connection,
    message: &MessageSummary,
) -> Result<Option<Box<AnsweredQuestion>>> {
    if message.author.kind != ParticipantKind::User || message.reply_to.is_none() {
        return Ok(None);
    }
    let found = connection
        .prepare(
            "SELECT f.message_id,f.sequence,f.state,p.summary FROM question_answers a
             JOIN question_forms f ON f.message_id=a.question_id
             JOIN posts p ON p.id=f.message_id WHERE a.message_id=?1",
        )?
        .query_row([message.id.as_ref()], |row| {
            Ok((
                MessageId(row.get(0)?),
                row.get(1)?,
                json::<QuestionState>(row, 2)?,
                json::<MessageSummary>(row, 3)?.author,
            ))
        })
        .optional()?;
    found
        .map(|(question, question_sequence, state, asker)| {
            let QuestionState::Answered { answers, .. } = state else {
                bail!("channel answer has no matching form state");
            };
            Ok(Box::new(AnsweredQuestion {
                question,
                question_sequence,
                asker,
                answers,
            }))
        })
        .transpose()
}

/// Bounded form state for an agent, whose page already carries the Markdown version.
pub(super) fn agent_form(
    connection: &Connection,
    message: &MessageSummary,
) -> Result<Option<Value>> {
    let Some(form) = form(connection, message)? else {
        return Ok(None);
    };
    let mut reply = value!({
        "status": status(&form.state),
        "author_departed": form.author_departed,
    });
    match &form.state {
        QuestionState::Open | QuestionState::Dismissed { .. } => {}
        QuestionState::Answered { answer_id, .. } => reply["answer_id"] = value!(answer_id),
        QuestionState::Withdrawn { reason, .. } => reply["reason"] = value!(reason),
    }
    Ok(Some(reply))
}

/// Complete structured answers for an agent.
pub(super) fn agent_answer(
    connection: &Connection,
    message: &MessageSummary,
) -> Result<Option<Value>> {
    let Some(answer) = answer(connection, message)? else {
        return Ok(None);
    };
    Ok(Some(value!({
        "question": answer.question,
        "question_sequence": answer.question_sequence,
        "answers": answer.answers,
    })))
}

/// Keep a wake small: replace long answers with a hint to read the message.
pub(super) fn bound_wake_answer(answer: &mut Option<Value>) -> Result<()> {
    if let Some(Value::Object(answer)) = answer
        && serde_json::to_string(&answer["answers"])?.len() > MAX_WAKE_ANSWERS
    {
        answer.remove("answers");
        answer.insert("answers_omitted".into(), value!(true));
    }
    Ok(())
}

/// Add the open forms that the user can still act on to summaries read from the same store state.
pub(super) fn project_open<'a>(
    connection: &Connection,
    workspace_open: bool,
    channels: impl IntoIterator<Item = &'a mut ChannelSummary>,
) -> Result<()> {
    // A continued catalog snapshot can describe a channel before its newest posts.
    let mut open = connection.prepare(
        "SELECT count(*),min(sequence),max(attention),
                (SELECT question_change FROM channels WHERE id=?1)
         FROM question_forms WHERE channel_id=?1 AND status='open' AND sequence<=?2",
    )?;
    let mut oldest = connection.prepare(
        "SELECT message_id FROM question_forms
         WHERE channel_id=?1 AND status='open' AND sequence=?2",
    )?;
    for channel in channels {
        let (count, sequence, attention, change): (u32, Option<u64>, Option<bool>, u64) = open
            .query_row(params![channel.id.as_ref(), channel.last_sequence], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
        channel.question_change = change;
        let writable = workspace_open
            && channel
                .role_thread
                .as_ref()
                .is_none_or(|thread| !thread.archived);
        channel.open_questions = match sequence.filter(|_| writable) {
            Some(oldest_sequence) => Some(OpenQuestions {
                count,
                oldest: MessageId(
                    oldest.query_row(params![channel.id.as_ref(), oldest_sequence], |row| {
                        row.get(0)
                    })?,
                ),
                oldest_sequence,
                needs_attention: attention == Some(true),
            }),
            None => None,
        };
    }
    Ok(())
}

/// Advance the form's revision and journal the change for subscribers and the catalog.
fn record_change(tx: &Transaction<'_>, channel: &ChannelId, message: &MessageId) -> Result<u64> {
    let revision: u64 = tx
        .prepare(
            "UPDATE channels SET change_sequence=change_sequence+1,
                                 question_change=change_sequence+1
             WHERE id=?1 RETURNING change_sequence",
        )?
        .query_row([channel.as_ref()], |row| row.get(0))?;
    tx.prepare("INSERT INTO question_changes(channel_id,sequence,message_id) VALUES(?1,?2,?3)")?
        .execute(params![channel.as_ref(), revision, message.as_ref()])?;
    tx.prepare("UPDATE question_forms SET revision=?2 WHERE message_id=?1")?
        .execute(params![message.as_ref(), revision])?;
    catalog::record_question_change(tx, channel)?;
    Ok(revision)
}

/// Mark the answerable forms of launches that have ended, and return whether any changed.
pub(super) fn record_departures(
    tx: &Transaction<'_>,
    active: &dyn Fn(&str) -> bool,
) -> Result<bool> {
    let launches = tx
        .prepare(
            "SELECT DISTINCT launch_id FROM question_forms
             WHERE author_departed=0 AND status IN ('open','dismissed')",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut changed = false;
    for launch in launches.iter().filter(|launch| !active(launch)) {
        let forms = tx
            .prepare(
                "UPDATE question_forms SET author_departed=1
                 WHERE launch_id=?1 AND author_departed=0 AND status IN ('open','dismissed')
                 RETURNING channel_id,message_id",
            )?
            .query_map([launch], |row| {
                Ok((ChannelId(row.get(0)?), MessageId(row.get(1)?)))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (channel, message) in &forms {
            record_change(tx, channel, message)?;
        }
        changed |= !forms.is_empty();
    }
    Ok(changed)
}

impl Store {
    fn answerable_forms_wait_on_launches(&self) -> Result<bool> {
        Ok(self
            .connection
            .prepare(
                "SELECT EXISTS(SELECT 1 FROM question_forms
                 WHERE author_departed=0 AND status IN ('open','dismissed'))",
            )?
            .query_row([], |row| row.get(0))?)
    }

    /// Commit the first submission that settles a form, with its post and wake.
    pub(super) fn resolve_question(
        &mut self,
        channel: &StoredChannel,
        submission: Submission,
        authority: ChannelAuthority,
        admit: &dyn Fn(&str, RosterScope<'_>) -> Result<ChannelAuthority>,
        routes: &ChannelRoutes<'_>,
    ) -> Result<(ChannelResponse, bool)> {
        let Submission {
            channel_id,
            message_id,
            key,
            action,
        } = submission;
        let stored = stored_form(&self.connection, &message_id)?
            .filter(|stored| stored.channel == channel_id.as_ref())
            .context("this channel message has no questions")?;
        let withdraws = matches!(action, QuestionAction::Withdraw { .. });
        // A rebind can change an agent's participant ID, but never its launch.
        let principal = if withdraws {
            authority
                .launch_id
                .as_ref()
                .filter(|launch| **launch == stored.launch)
                .context("only the agent launch that asked can withdraw its questions")?
                .clone()
        } else {
            require_user(&authority)?;
            authority.actor.id.as_ref().to_owned()
        };
        let fingerprint: [u8; 32] =
            Sha256::digest(serde_json::to_vec(&(&channel_id, &message_id, &action))?).into();
        let retry = self
            .connection
            .prepare(
                "SELECT fingerprint,wake_count FROM question_submissions
                 WHERE principal=?1 AND request_key=?2",
            )?
            .query_row([&principal, &key], |row| {
                Ok((
                    row.get_ref(0)?.as_blob()? == fingerprint,
                    row.get::<_, u32>(1)?,
                ))
            })
            .optional()?;
        let receipt =
            |form: QuestionForm, accepted, wake_count| ChannelResponse::QuestionResolved {
                receipt: QuestionReceipt {
                    channel_id: channel_id.clone(),
                    message_id: message_id.clone(),
                    accepted,
                    state: form.state,
                    revision: form.revision,
                    author_departed: form.author_departed,
                    wake_count,
                },
            };
        if let Some((identical, wake_count)) = retry {
            ensure!(
                identical,
                "question submission conflicts with an existing retry key"
            );
            return Ok((receipt(stored.form, true, wake_count), false));
        }
        let settles = match stored.form.state {
            QuestionState::Open => true,
            QuestionState::Dismissed { .. } => matches!(action, QuestionAction::Answer { .. }),
            QuestionState::Answered { .. } | QuestionState::Withdrawn { .. } => false,
        };
        if !settles {
            return Ok((receipt(stored.form, false, 0), false));
        }
        self.require_compose(&channel_id, channel, &authority)?;
        let body = match &action {
            QuestionAction::Answer { answers } => Some(stored.form.answer_markdown(answers)?),
            QuestionAction::Dismiss {} | QuestionAction::Withdraw { .. } => None,
        };

        let mut binding_guard = None;
        let mut asker = None;
        if !withdraws && !stored.form.author_departed {
            let mut reclaimed = false;
            // Pins the asker's binding until the change and its wake commit.
            while let Some(guard) =
                optional_wake_access((routes.fence_user_mentions)(&channel.workspace_id, &[]))?
            {
                asker = self.live_asker(&channel_id, channel, &stored.launch, admit)?;
                if asker.is_none() || self.wake_capacity()? > 0 {
                    binding_guard = Some(guard);
                    break;
                }
                ensure!(!reclaimed, WAKE_CAPACITY);
                // Reconciliation may inspect registry state, so unpin the binding first.
                drop(guard);
                self.reclaim_wake_capacity(routes.binding_live)?;
                reclaimed = true;
                asker = None;
            }
        }
        let wakes: Vec<_> = asker.iter().filter_map(WakeTarget::addressed).collect();
        let wake_count = u32::try_from(wakes.len())?;

        let at_ms = unix_time_ms()?;
        let mut form = stored.form;
        let tx = self.connection.transaction()?;
        let (state, wake) = match action {
            QuestionAction::Answer { answers } => {
                let message = MessageSummary {
                    id: MessageId(new_id()),
                    sequence: channel.last_sequence + 1,
                    author: authority.actor,
                    posted_at_ms: at_ms,
                    intent: PostIntent::Note,
                    mentions: Vec::new(),
                    mention_spans: Vec::new(),
                    coordinator_addressee: None,
                    event: None,
                    reply_to: Some(message_id.clone()),
                    attachments: Vec::new(),
                    source: None,
                    role: None,
                };
                insert_post(
                    &tx,
                    &channel_id,
                    &message,
                    // Control characters keep this apart from every client-chosen key.
                    &format!("\u{1}answer:{}", message_id.as_ref()),
                    &fingerprint,
                    body.as_deref().context("missing answer body")?,
                    (wake_count, false, None),
                )?;
                tx.execute(
                    "INSERT INTO question_answers(message_id,question_id) VALUES(?1,?2)",
                    [message.id.as_ref(), message_id.as_ref()],
                )?;
                let state = QuestionState::Answered {
                    answer_id: message.id.clone(),
                    at_ms,
                    answers,
                };
                (state, (message.id, message.sequence))
            }
            QuestionAction::Dismiss {} => (
                QuestionState::Dismissed { at_ms },
                (message_id.clone(), stored.sequence),
            ),
            QuestionAction::Withdraw { reason } => (
                QuestionState::Withdrawn { at_ms, reason },
                (message_id.clone(), stored.sequence),
            ),
        };
        tx.execute(
            "UPDATE question_forms SET status=?2,state=?3 WHERE message_id=?1",
            params![
                message_id.as_ref(),
                status(&state),
                serde_json::to_string(&state)?
            ],
        )?;
        form.revision = record_change(&tx, &channel_id, &message_id)?;
        insert_wakes(
            &tx,
            &channel_id,
            (&wake.0, wake.1),
            &wakes,
            true,
            Some(status(&state)),
        )?;
        tx.execute(
            "INSERT INTO question_submissions(principal,request_key,fingerprint,wake_count)
             VALUES(?1,?2,?3,?4)",
            params![principal, key, fingerprint, wake_count],
        )?;
        tx.commit()?;
        if !wakes.is_empty() {
            (routes.publish)(&wakes);
        }
        drop(binding_guard);
        form.state = state;
        Ok((receipt(form, true, wake_count), true))
    }

    /// The current binding of the exact launch that asked, if it can still read the channel.
    fn live_asker(
        &self,
        id: &ChannelId,
        channel: &StoredChannel,
        launch: &str,
        admit: &dyn Fn(&str, RosterScope<'_>) -> Result<ChannelAuthority>,
    ) -> Result<Option<WorkspaceParticipant>> {
        if channel.role_thread
            && self
                .active_role_thread(&channel.workspace_id, id)
                .is_none_or(|grant| grant.holder.launch_id != launch)
        {
            return Ok(None);
        }
        let Some(current) =
            optional_wake_access(admit(&channel.workspace_id, RosterScope::Tenure(launch)))?
        else {
            return Ok(None);
        };
        if !current.workspace_open || !current.writable {
            return Ok(None);
        }
        let Some(asker) = current.participants.into_iter().find(|entry| {
            entry.actor.kind == ParticipantKind::Agent && entry.launch_id.as_deref() == Some(launch)
        }) else {
            return Ok(None);
        };
        let member = channel.workspace_wide
            || channel.role_thread
            || self.explicit_member(id, &asker.actor.id)?;
        Ok(member.then_some(asker))
    }

    /// Record launches that have ended since their questions were asked.
    pub(in crate::channels) fn retire_askers(
        &mut self,
        active: &dyn Fn(&str) -> bool,
    ) -> Result<bool> {
        if !self.answerable_forms_wait_on_launches()? {
            return Ok(false);
        }
        let tx = self.connection.transaction()?;
        let changed = record_departures(&tx, active)?;
        tx.commit()?;
        Ok(changed)
    }
}
