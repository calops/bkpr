use super::{role_tests, *};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

const YES_NO: &str = "\n\n**Start now?** (yes or no)\n\n1. Yes\n2. No\n3. Something else\n\n\
                      _Reply to this message to answer._";

fn ask(key: &str) -> ChannelPost {
    ChannelPost {
        text: "Some context.".into(),
        intent: PostIntent::Question,
        questions: serde_json::from_value(
            json!([{"id": "go", "ask": "Start now?", "kind": "yes_no"}]),
        )
        .unwrap(),
        ..post(key)
    }
}

fn yes() -> QuestionAction {
    answered("Yes")
}

fn answered(label: &str) -> QuestionAction {
    QuestionAction::Answer {
        answers: serde_json::from_value(json!({"go": {"selected": [label]}})).unwrap(),
    }
}

fn dismiss() -> QuestionAction {
    QuestionAction::Dismiss {}
}

fn withdraw(reason: Option<&str>) -> QuestionAction {
    QuestionAction::Withdraw {
        reason: reason.map(Into::into),
    }
}

fn read(channel: &ChannelId, message: &MessageId, supports_questions: bool) -> ChannelRequest {
    ChannelRequest::Read {
        supports_attachment_spans: false,
        supports_events: true,
        supports_questions,
        supports_file_attachments: true,
        channel_id: channel.clone(),
        message_id: message.clone(),
    }
}

/// What the live registry would report for the launch that asks.
struct Live {
    launches: BTreeSet<&'static str>,
    participant: Participant,
    binding: u64,
}

impl Fixture {
    fn ask(&self, channel: &ChannelId, key: &str) -> MessageSummary {
        posted(self.as_actor(&self.a, send(channel, ask(key))).unwrap())
    }

    fn resolve(
        &self,
        actor: &Participant,
        channel: &ChannelId,
        message: &MessageId,
        key: &str,
        action: QuestionAction,
    ) -> Result<QuestionReceipt> {
        let response = self.as_actor(
            actor,
            ChannelRequest::ResolveQuestion {
                channel_id: channel.clone(),
                message_id: message.clone(),
                idempotency_key: key.into(),
                action,
            },
        )?;
        let ChannelResponse::QuestionResolved { receipt } = response else {
            panic!("question receipt")
        };
        Ok(receipt)
    }

    fn message(&self, channel: &ChannelId, message: &MessageId) -> ChannelMessage {
        let ChannelResponse::Message { message } =
            self.request(read(channel, message, true)).unwrap()
        else {
            panic!("message reply")
        };
        *message
    }

    fn form(&self, channel: &ChannelId, message: &MessageId) -> QuestionForm {
        *self.message(channel, message).question_form.unwrap()
    }

    fn summary(&self, channel: &ChannelId) -> ChannelSummary {
        self.list(&self.user)
            .into_iter()
            .find(|entry| entry.id == *channel)
            .unwrap()
    }

    fn wide_named(&self, name: &str) -> ChannelId {
        let ChannelResponse::Channel { channel } = self
            .request(ChannelRequest::Create {
                workspace_id: WORKSPACE.into(),
                name: name.into(),
                membership: MembershipMode::WorkspaceWide,
                members: Vec::new(),
                settings: quiet(),
            })
            .unwrap()
        else {
            panic!("create reply")
        };
        channel.id
    }

    fn live(&self) -> Arc<Mutex<BTreeSet<&'static str>>> {
        let live = Arc::new(Mutex::new(BTreeSet::from(["launch-a", "launch-b"])));
        let seen = live.clone();
        self.engine
            .set_launch_liveness(move |id| seen.lock().unwrap().contains(id));
        live
    }

    fn catalog(&self, read: CatalogRead<'_>) -> ChannelResponse {
        let workspaces = || Ok([WORKSPACE.into()].into_iter().collect());
        self.engine
            .catalog_request(read, self.user.id.as_ref(), 64, 0, workspaces, || false)
            .unwrap()
    }

    fn catalog_cursor(&self) -> ChannelCatalogCursor {
        let ChannelResponse::CatalogSnapshot { cursor, .. } =
            self.catalog(CatalogRead::Snapshot(None))
        else {
            panic!("catalog snapshot")
        };
        cursor
    }

    fn resolve_live(
        &self,
        channel: &ChannelId,
        message: &MessageId,
        action: QuestionAction,
        live: &Live,
        published: &Mutex<Vec<(String, u64)>>,
    ) -> QuestionReceipt {
        let fence = Mutex::new(());
        let (response, _) = self
            .engine
            .request_routed(
                ChannelRequest::ResolveQuestion {
                    channel_id: channel.clone(),
                    message_id: message.clone(),
                    idempotency_key: format!("live-{}", message.as_ref()),
                    action,
                },
                |workspace, scope| {
                    let mut authority = self.authority(&self.user, workspace)?;
                    let super::super::RosterScope::Tenure(launch) = scope else {
                        authority.participants.clear();
                        return Ok(authority);
                    };
                    assert!(fence.try_lock().is_err(), "the binding must be fenced");
                    authority.participants.clear();
                    if live.launches.contains(launch) {
                        authority.participants.push(WorkspaceParticipant {
                            actor: live.participant.clone(),
                            launch_id: Some(launch.into()),
                            binding_revision: live.binding,
                            model: None,
                        });
                    }
                    Ok(authority)
                },
                |_| true,
                || false,
                super::super::ChannelRoutes {
                    workspace: None,
                    exact_mentions: None,
                    publish: &|targets| {
                        published.lock().unwrap().extend(
                            targets
                                .iter()
                                .map(|target| (target.launch.to_owned(), target.binding)),
                        );
                    },
                    binding_live: &|launch, binding| {
                        live.launches.contains(launch) && binding == live.binding
                    },
                    direct_peer: &|_| Ok(None),
                    fence_user_mentions: &|_, _| Ok(fence.lock().unwrap()),
                },
            )
            .unwrap();
        let ChannelResponse::QuestionResolved { receipt } = response else {
            panic!("question receipt")
        };
        receipt
    }
}

#[test]
fn a_form_is_stored_with_a_version_older_clients_can_read() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let asked = f.ask(&channel, "ask");
    assert_eq!(f.ask(&channel, "ask").id, asked.id);

    let current = f.message(&channel, &asked.id);
    assert_eq!(current.text, format!("Some context.{YES_NO}"));
    let form = current.question_form.unwrap();
    assert_eq!(
        &current.text[..form.fallback_start as usize],
        "Some context."
    );
    assert_eq!(form.questions, ask("").questions);
    assert_eq!(form.state, QuestionState::Open);
    assert!(!form.author_departed);

    let ChannelResponse::Message { message: older } =
        f.request(read(&channel, &asked.id, false)).unwrap()
    else {
        panic!("message reply")
    };
    assert_eq!(older.text, current.text);
    assert_eq!((older.question_form, older.question_answer), (None, None));

    let ChannelRequest::History {
        channel_id, limit, ..
    } = messages(&channel, None, 8)
    else {
        unreachable!()
    };
    let ChannelResponse::History { messages, .. } = f
        .request(ChannelRequest::History {
            supports_attachment_spans: false,
            supports_events: false,
            supports_questions: true,
            supports_file_attachments: true,
            channel_id,
            before: None,
            after: None,
            limit,
        })
        .unwrap()
    else {
        panic!("history reply")
    };
    assert_eq!(messages[0].question_form, Some(form.clone()));
}

#[test]
fn text_that_would_hide_the_questions_is_refused() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let attempt = |text: &str, questions: Value| {
        f.as_actor(
            &f.a,
            send(
                &channel,
                ChannelPost {
                    text: text.into(),
                    questions: serde_json::from_value(questions).unwrap(),
                    ..ask(&format!("key {}", text.escape_debug()))
                },
            ),
        )
    };
    let plain = json!([{"id": "go", "ask": "Start now?", "kind": "yes_no"}]);
    for text in [
        "```rust\nlet a = 1;",
        "~~~\ncode",
        "<!-- a note",
        "<script>",
        "<pre>",
        "text\n\n<?php",
        "<![CDATA[",
    ] {
        let error = attempt(text, plain.clone()).unwrap_err().to_string();
        assert!(
            error.contains("would hide its questions"),
            "{text}: {error}"
        );
    }
    // The comment ends inside the first question, which stays hidden.
    attempt(
        "<!-- a note",
        json!([
            {"id": "a", "ask": "One --> two?", "kind": "text"},
            {"id": "b", "ask": "Visible?", "kind": "text"}
        ]),
    )
    .unwrap_err();
    assert_eq!(f.summary(&channel).last_sequence, 0);

    for text in [
        "```rust\nlet a = 1;\n```",
        "<!-- a note --> done",
        "<div>\n\nbox",
        "- a list\n  - nested",
        "> a quote",
        "| a | b |\n| - | - |\n| 1 | 2 |",
        "    indented code",
        "# Title",
        "an unclosed `backtick and **star",
        "",
    ] {
        attempt(text, plain.clone()).unwrap_or_else(|error| panic!("{text}: {error}"));
    }
}

#[test]
fn only_agents_ask_and_never_in_a_direct_thread() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    f.as_actor(&f.user, send(&channel, ask("user")))
        .unwrap_err();
    let error = f
        .engine
        .with_store(|store| {
            store.post_direct(
                ask("direct"),
                f.authority(&f.b, WORKSPACE)?,
                "launch-a",
                WORKSPACE,
                super::super::ChannelRoutes {
                    workspace: Some(WORKSPACE),
                    exact_mentions: None,
                    publish: &|_| {},
                    binding_live: &|_, _| true,
                    direct_peer: &|_| Ok(None),
                    fence_user_mentions: &|_, _| unreachable!("agent direct post"),
                },
                None,
                || {
                    Ok(WorkspaceParticipant {
                        actor: f.a.clone(),
                        launch_id: Some("launch-a".into()),
                        binding_revision: 1,
                        model: None,
                    })
                },
            )
        })
        .unwrap_err()
        .to_string();
    assert!(error.contains("the user is a member of"), "{error}");
    assert!(f.list(&f.user).iter().all(|entry| !entry.direct));
}

#[test]
fn an_answer_is_a_user_reply_which_wakes_only_the_asker() {
    let f = Fixture::new();
    // The user policy would wake every agent for an ordinary post.
    let channel = f.wide(waking());
    let asked = f.ask(&channel, "ask");
    let receipt = f
        .resolve(&f.user, &channel, &asked.id, "one", yes())
        .unwrap();
    assert!(receipt.accepted);
    assert_eq!(receipt.wake_count, 1);
    let QuestionState::Answered {
        answer_id, answers, ..
    } = &receipt.state
    else {
        panic!("answered state")
    };
    let form = f.form(&channel, &asked.id);
    assert_eq!(
        (&form.state, form.revision),
        (&receipt.state, receipt.revision)
    );
    assert!(receipt.revision > 0);

    let answer = f.message(&channel, answer_id);
    assert_eq!(answer.message.author, f.user);
    assert_eq!(answer.message.intent, PostIntent::Note);
    assert_eq!(answer.message.reply_to, Some(asked.id.clone()));
    assert_eq!(answer.text, "**Start now?**\n\n- Yes");
    assert_eq!(
        answer.question_answer.as_deref(),
        Some(&AnsweredQuestion {
            question: asked.id.clone(),
            question_sequence: asked.sequence,
            asker: f.a.clone(),
            answers: answers.clone(),
        })
    );
    assert_eq!(
        f.work(answer_id),
        [("participant-a".into(), Some("launch-a".into()), true, true)]
    );

    // An ordinary reply to a form leaves it open.
    let other = f.ask(&channel, "other");
    f.request(send(
        &channel,
        ChannelPost {
            reply_to: Some(other.id.clone()),
            ..post("reply")
        },
    ))
    .unwrap();
    assert_eq!(f.form(&channel, &other.id).state, QuestionState::Open);
}

#[test]
fn a_dismissal_and_a_later_answer_reach_the_asker_as_separate_outcomes() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let asked = f.ask(&channel, "ask");
    let before = f.summary(&channel).last_sequence;
    let dismissed = f
        .resolve(&f.user, &channel, &asked.id, "dismiss", dismiss())
        .unwrap();
    assert!(matches!(dismissed.state, QuestionState::Dismissed { .. }));
    assert_eq!((dismissed.accepted, dismissed.wake_count), (true, 1));
    assert_eq!(f.summary(&channel).last_sequence, before);

    // The user changes their mind before the agent reads the first wake.
    let answered = f
        .resolve(&f.user, &channel, &asked.id, "answer", yes())
        .unwrap();
    assert_eq!((answered.accepted, answered.wake_count), (true, 1));
    assert!(answered.revision > dismissed.revision);
    let QuestionState::Answered { answer_id, .. } = answered.state else {
        panic!("answered state")
    };

    let claim = f.wake_claim("both", 1);
    let wake = f.claim(&claim).unwrap();
    assert_eq!(wake.pending_count, 2);
    assert_eq!(wake.addressed_message_id, Some(answer_id.clone()));
    let lookup = f.wake_lookup(&claim, Some(2048)).unwrap();
    assert_eq!(
        lookup["messages"],
        json!([
            {"id": asked.id, "sequence": asked.sequence, "addressed": true,
                "question_outcome": "dismissed"},
            {"id": answer_id, "sequence": before + 1, "addressed": true,
                "question_outcome": "answered"},
        ])
    );
    assert_eq!(lookup["post"]["question_outcome"], "answered");
    assert_eq!(
        lookup["post"]["question_answer"],
        json!({"question": asked.id, "question_sequence": asked.sequence,
            "answers": {"go": {"selected": ["Yes"]}}})
    );
    assert!(f.claim(&f.wake_claim("again", 2)).is_none());
}

#[test]
fn a_dismissal_wake_names_its_outcome_beside_the_current_state() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let asked = f.ask(&channel, "ask");
    f.resolve(&f.user, &channel, &asked.id, "dismiss", dismiss())
        .unwrap();
    let claim = f.wake_claim("dismissal", 1);
    f.claim(&claim).unwrap();
    f.resolve(&f.user, &channel, &asked.id, "answer", yes())
        .unwrap();

    let lookup = f.wake_lookup(&claim, Some(2048)).unwrap();
    assert_eq!(lookup["post"]["question_outcome"], "dismissed");
    assert_eq!(lookup["post"]["question_form"]["status"], "answered");
    // The asker owes this delivery an acknowledgement, although it wrote the post.
    let acknowledge = || {
        f.engine.with_store(|store| {
            store.acknowledge_channel_post(
                &channel,
                &asked.id,
                claim.recipient,
                WORKSPACE,
                &|workspace| f.authority(&f.a, workspace),
            )
        })
    };
    assert!(acknowledge().unwrap());
    assert!(!acknowledge().unwrap());
}

#[test]
fn the_first_submission_wins_and_only_its_exact_retry_is_accepted() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let asked = f.ask(&channel, "ask");
    let first = f
        .resolve(&f.user, &channel, &asked.id, "phone", dismiss())
        .unwrap();
    let second = f
        .resolve(&f.user, &channel, &asked.id, "laptop", dismiss())
        .unwrap();
    assert_eq!((second.accepted, second.wake_count), (false, 0));
    assert_eq!(
        (&second.state, second.revision),
        (&first.state, first.revision)
    );

    let answer = f
        .resolve(&f.user, &channel, &asked.id, "tablet", yes())
        .unwrap();
    let posts = f.summary(&channel).last_sequence;
    for (key, action, accepted) in [
        ("phone", dismiss(), true),
        ("tablet", yes(), true),
        ("late", answered("No"), false),
        ("late", dismiss(), false),
    ] {
        let reply = f
            .resolve(&f.user, &channel, &asked.id, key, action)
            .unwrap();
        assert_eq!(
            (reply.accepted, reply.wake_count),
            (accepted, u32::from(accepted)),
            "{key}"
        );
        assert_eq!(
            (&reply.state, reply.revision),
            (&answer.state, answer.revision)
        );
    }
    for (message, action) in [
        (&asked.id, answered("No")),
        (&asked.id, dismiss()),
        (&f.ask(&channel, "other").id, yes()),
    ] {
        let error = f
            .resolve(&f.user, &channel, message, "tablet", action)
            .unwrap_err()
            .to_string();
        assert!(error.contains("existing retry key"), "{error}");
    }
    assert_eq!(f.summary(&channel).last_sequence, posts + 1);
    assert_eq!(f.work(&asked.id).len(), 1);
}

#[test]
fn an_incomplete_or_misplaced_submission_changes_nothing() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let elsewhere = f.wide_named("elsewhere");
    let asked = f.ask(&channel, "ask");
    let note = posted(f.as_actor(&f.a, send(&channel, post("note"))).unwrap());
    let empty = QuestionAction::Answer {
        answers: QuestionAnswers::new(),
    };
    for (channel, message, action) in [
        (&channel, &asked.id, empty),
        (&channel, &asked.id, answered("Maybe")),
        (&channel, &note.id, dismiss()),
        (&elsewhere, &asked.id, dismiss()),
    ] {
        f.resolve(&f.user, channel, message, "key", action)
            .unwrap_err();
    }
    let form = f.form(&channel, &asked.id);
    assert_eq!((form.state, form.revision), (QuestionState::Open, 0));
    assert_eq!(f.summary(&channel).last_sequence, 2);
    // A refused key is still free.
    assert!(
        f.resolve(&f.user, &channel, &asked.id, "key", yes())
            .unwrap()
            .accepted
    );
}

#[test]
fn only_the_launch_that_asked_withdraws_an_open_form_and_nobody_is_woken() {
    let f = Fixture::new();
    let channel = f.wide(ChannelSettings {
        agent_wake: WakePolicy::All,
        ..waking()
    });
    let asked = f.ask(&channel, "ask");
    for (actor, action) in [
        (&f.b, withdraw(None)),
        (&f.user, withdraw(None)),
        (&f.a, dismiss()),
        (&f.a, yes()),
    ] {
        f.resolve(actor, &channel, &asked.id, "foreign", action)
            .unwrap_err();
    }
    let posts = f.summary(&channel).last_sequence;
    let receipt = f
        .resolve(
            &f.a,
            &channel,
            &asked.id,
            "withdraw",
            withdraw(Some("Found it in the docs")),
        )
        .unwrap();
    assert_eq!((receipt.accepted, receipt.wake_count), (true, 0));
    assert!(matches!(
        &receipt.state,
        QuestionState::Withdrawn { reason: Some(reason), .. } if reason == "Found it in the docs"
    ));
    assert_eq!(f.form(&channel, &asked.id).state, receipt.state);
    assert_eq!(f.summary(&channel).last_sequence, posts);
    assert!(
        f.work(&asked.id)
            .iter()
            .all(|(who, ..)| who == "participant-b")
    );
    assert!(f.summary(&channel).open_questions.is_none());
    let late = f
        .resolve(&f.user, &channel, &asked.id, "late", yes())
        .unwrap();
    assert_eq!((late.accepted, &late.state), (false, &receipt.state));

    let dismissed = f.ask(&channel, "dismissed");
    f.resolve(&f.user, &channel, &dismissed.id, "no", dismiss())
        .unwrap();
    let late = f
        .resolve(&f.a, &channel, &dismissed.id, "late", withdraw(None))
        .unwrap();
    assert!(!late.accepted && matches!(late.state, QuestionState::Dismissed { .. }));
}

#[test]
fn the_wake_follows_the_exact_launch_through_a_new_binding() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let asked = f.ask(&channel, "ask");
    let rebound = Participant {
        id: ParticipantId("participant-new-conversation".into()),
        ..f.a.clone()
    };
    let published = Mutex::default();
    let live = Live {
        launches: BTreeSet::from(["launch-a", "launch-b"]),
        participant: rebound,
        binding: 7,
    };
    let receipt = f.resolve_live(&channel, &asked.id, dismiss(), &live, &published);
    assert_eq!(receipt.wake_count, 1);
    assert_eq!(*published.lock().unwrap(), [("launch-a".to_owned(), 7)]);
    assert_eq!(f.work(&asked.id)[0].0, "participant-new-conversation");

    // Another launch of the same conversation is not the one that asked.
    let asked = f.ask(&channel, "other");
    let live = Live {
        launches: BTreeSet::from(["launch-resumed"]),
        participant: f.a.clone(),
        binding: 1,
    };
    published.lock().unwrap().clear();
    let receipt = f.resolve_live(&channel, &asked.id, dismiss(), &live, &published);
    assert_eq!((receipt.accepted, receipt.wake_count), (true, 0));
    assert!(published.lock().unwrap().is_empty());
    assert!(f.work(&asked.id).is_empty());
}

#[test]
fn an_asker_outside_the_channel_is_not_woken() {
    let f = Fixture::new();
    let channel = f.create(
        &f.user,
        WORKSPACE,
        MembershipMode::Explicit,
        vec![f.a.id.clone()],
        quiet(),
    );
    let asked = f.ask(&channel, "ask");
    f.request(ChannelRequest::SetMembership {
        channel_id: channel.clone(),
        membership: MembershipMode::Explicit,
        members: vec![f.b.id.clone()],
    })
    .unwrap();
    let receipt = f
        .resolve(&f.user, &channel, &asked.id, "one", yes())
        .unwrap();
    assert_eq!((receipt.accepted, receipt.wake_count), (true, 0));
    assert!(!receipt.author_departed);
}

#[test]
fn a_departed_asker_is_reported_once_and_its_form_can_still_be_answered() {
    let f = Fixture::new();
    let live = f.live();
    let channel = f.wide(quiet());
    let asked = f.ask(&channel, "ask");
    let withdrawn = f.ask(&channel, "withdrawn");
    f.resolve(&f.a, &channel, &withdrawn.id, "done", withdraw(None))
        .unwrap();
    let cursor = f.catalog_cursor();

    live.lock().unwrap().remove("launch-a");
    f.engine.reconcile_retired_work();
    // The catalog alone must report it: a client can watch nothing else.
    let ChannelResponse::CatalogChanges {
        changes, cursor, ..
    } = f.catalog(CatalogRead::Changes(&cursor))
    else {
        panic!("catalog changes")
    };
    assert!(matches!(
        &changes[..],
        [ChannelCatalogChange::Upsert { channel: changed }]
            if changed.id == channel && changed.question_change > 0
    ));
    let form = f.form(&channel, &asked.id);
    assert!(form.author_departed);
    assert_eq!(form.state, QuestionState::Open);
    assert!(!f.form(&channel, &withdrawn.id).author_departed);

    f.engine.reconcile_retired_work();
    let ChannelResponse::CatalogChanges { changes, .. } = f.catalog(CatalogRead::Changes(&cursor))
    else {
        panic!("catalog changes")
    };
    assert!(changes.is_empty());

    let receipt = f
        .resolve(&f.user, &channel, &asked.id, "one", yes())
        .unwrap();
    assert!(receipt.accepted && receipt.author_departed);
    assert_eq!(receipt.wake_count, 0);
    assert!(receipt.revision > form.revision);
}

#[test]
fn forms_survive_a_restart_that_their_askers_do_not() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let asked = f.ask(&channel, "ask");
    let dismissed = f.ask(&channel, "dismissed");
    let first = f
        .resolve(&f.user, &channel, &dismissed.id, "one", dismiss())
        .unwrap();
    let f = f.reopen();
    for message in [&asked.id, &dismissed.id] {
        assert!(f.form(&channel, message).author_departed);
    }
    assert!(f.form(&channel, &dismissed.id).revision > first.revision);
    let revision = f.form(&channel, &asked.id).revision;
    let f = f.reopen();
    assert_eq!(f.form(&channel, &asked.id).revision, revision);

    let retry = f
        .resolve(&f.user, &channel, &dismissed.id, "one", dismiss())
        .unwrap();
    assert_eq!((retry.accepted, retry.wake_count), (true, 1));
    assert!(retry.author_departed);
    // The fixture still offers launch-a, which cannot be the launch that asked.
    let receipt = f
        .resolve(&f.user, &channel, &asked.id, "two", yes())
        .unwrap();
    assert_eq!((receipt.accepted, receipt.wake_count), (true, 0));
}

#[test]
fn summaries_count_open_forms_with_the_attention_policy_they_were_posted_under() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let set = |attention_questions| {
        f.request(ChannelRequest::SetSettings {
            channel_id: channel.clone(),
            settings: ChannelSettings {
                attention_questions,
                ..quiet()
            },
        })
        .unwrap();
    };
    set(false);
    let first = f.ask(&channel, "first");
    set(true);
    let open = |f: &Fixture| f.summary(&channel).open_questions;
    let quiet_form = OpenQuestions {
        count: 1,
        oldest: first.id.clone(),
        oldest_sequence: first.sequence,
        needs_attention: false,
    };
    assert_eq!(open(&f), Some(quiet_form.clone()));
    let second = f.ask(&channel, "second");
    set(false);
    f.request(mark(&channel, second.sequence)).unwrap();
    assert_eq!(
        open(&f),
        Some(OpenQuestions {
            count: 2,
            needs_attention: true,
            ..quiet_form
        })
    );
    let ChannelResponse::CatalogSnapshot { channels, .. } = f.catalog(CatalogRead::Snapshot(None))
    else {
        panic!("catalog snapshot")
    };
    let snapshot = channels.into_iter().find(|entry| entry.id == channel);
    assert_eq!(snapshot, Some(f.summary(&channel)));

    let receipt = f
        .resolve(&f.user, &channel, &first.id, "one", dismiss())
        .unwrap();
    assert_eq!(f.summary(&channel).question_change, receipt.revision);
    assert_eq!(
        open(&f),
        Some(OpenQuestions {
            count: 1,
            oldest: second.id.clone(),
            oldest_sequence: second.sequence,
            needs_attention: true,
        })
    );
    f.resolve(&f.user, &channel, &second.id, "two", yes())
        .unwrap();
    assert_eq!(open(&f), None);
    let agent = f.list(&f.a).into_iter().find(|entry| entry.id == channel);
    assert_eq!(agent.unwrap().question_change, 0);
}

#[test]
fn a_continued_catalog_snapshot_ignores_forms_newer_than_its_posts() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let fetch = |after: Option<&ChannelCatalogPage>| {
        f.engine
            .catalog_request(
                CatalogRead::Snapshot(after),
                f.user.id.as_ref(),
                1,
                0,
                || Ok([WORKSPACE.into()].into_iter().collect()),
                || false,
            )
            .unwrap()
    };
    let mut page = fetch(None);
    f.ask(&channel, "ask");
    loop {
        let ChannelResponse::CatalogSnapshot {
            channels,
            next_after,
            ..
        } = page
        else {
            panic!("catalog snapshot")
        };
        for entry in channels.iter().filter(|entry| entry.last_sequence == 0) {
            assert_eq!(entry.open_questions, None);
        }
        let Some(after) = next_after else { break };
        page = fetch(Some(&after));
    }
}

#[test]
fn form_changes_reach_only_subscribers_that_understand_them() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let asked = f.ask(&channel, "ask");
    let changes = |after, supports| {
        let ChannelRequest::Subscribe {
            channel_id,
            after,
            limit,
            wait_ms,
            ..
        } = subscribe(&channel, Some(after), 8, 0)
        else {
            unreachable!()
        };
        let ChannelResponse::Changes {
            cursor, changes, ..
        } = f
            .request(ChannelRequest::Subscribe {
                channel_id,
                after,
                limit,
                wait_ms,
                supports_questions: supports,
            })
            .unwrap()
        else {
            panic!("changes reply")
        };
        (cursor.sequence, changes)
    };
    let (start, _) = changes(0, true);
    let receipt = f
        .resolve(&f.user, &channel, &asked.id, "one", dismiss())
        .unwrap();
    assert_eq!(
        changes(start, true),
        (
            receipt.revision,
            vec![ChannelChange {
                sequence: receipt.revision,
                kind: ChannelChangeKind::Question,
                message_id: Some(asked.id.clone()),
            }]
        )
    );
    assert_eq!(changes(start, false), (receipt.revision, Vec::new()));
}

#[test]
fn a_failed_commit_leaves_the_form_open_for_the_same_submission() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let asked = f.ask(&channel, "ask");
    for (key, action) in [("dismiss", dismiss()), ("answer", yes())] {
        f.sql(
            "CREATE TRIGGER reject_wake BEFORE INSERT ON notification_work
             BEGIN SELECT RAISE(ABORT,'wake blocked'); END;",
        );
        let before = (f.form(&channel, &asked.id), f.summary(&channel));
        let error = f
            .resolve(&f.user, &channel, &asked.id, key, action.clone())
            .unwrap_err()
            .to_string();
        assert!(error.contains("wake blocked"), "{error}");
        assert_eq!((f.form(&channel, &asked.id), f.summary(&channel)), before);
        f.sql("DROP TRIGGER reject_wake;");
        let receipt = f
            .resolve(&f.user, &channel, &asked.id, key, action)
            .unwrap();
        assert_eq!((receipt.accepted, receipt.wake_count), (true, 1));
    }
}

#[test]
fn a_full_wake_queue_refuses_the_answer_instead_of_losing_its_wake() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let asked = f.ask(&channel, "ask");
    let filler = posted(f.as_actor(&f.b, send(&channel, post("filler"))).unwrap());
    f.sql(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<4096)
         INSERT INTO notification_work(channel_id,message_id,participant_id,launch_id,addressed,
                                       pending,binding_revision,enqueue_ordinal,channel_sequence)
         SELECT '{}','{}','filler-'||i,'launch-b',0,1,1,1,1 FROM n",
        channel.as_ref(),
        filler.id.as_ref()
    ));
    let error = f
        .resolve(&f.user, &channel, &asked.id, "one", yes())
        .unwrap_err()
        .to_string();
    assert!(error.contains("capacity"), "{error}");
    assert_eq!(f.form(&channel, &asked.id).state, QuestionState::Open);
    f.sql("UPDATE notification_work SET pending=0");
    let receipt = f
        .resolve(&f.user, &channel, &asked.id, "one", yes())
        .unwrap();
    assert_eq!((receipt.accepted, receipt.wake_count), (true, 1));
}

#[test]
fn an_archived_coordinator_thread_keeps_its_forms_as_they_were() {
    let f = Fixture::new();
    f.live();
    let tenure = role_tests::grant(&f.a, "launch-a", "first");
    role_tests::install(&f, &tenure).unwrap();
    let channel = tenure.channel_id.clone();
    let asked = f.ask(&channel, "ask");
    let dismissed = f.ask(&channel, "dismissed");
    let first = f
        .resolve(&f.user, &channel, &dismissed.id, "before", dismiss())
        .unwrap();
    assert!(f.summary(&channel).open_questions.unwrap().needs_attention);
    f.engine
        .with_delivery_store(&|| false, &|_| true, |store| {
            store.remove_role(WORKSPACE);
            Ok(())
        })
        .unwrap();
    assert_eq!(f.summary(&channel).open_questions, None);
    for (form, key, action) in [
        (&asked, "answer", yes()),
        (&asked, "dismiss", dismiss()),
        (&dismissed, "anyway", yes()),
    ] {
        let error = f
            .resolve(&f.user, &channel, &form.id, key, action)
            .unwrap_err()
            .to_string();
        assert!(error.contains("archived"), "{error}");
    }
    assert_eq!(f.form(&channel, &asked.id).state, QuestionState::Open);
    let retry = f
        .resolve(&f.user, &channel, &dismissed.id, "before", dismiss())
        .unwrap();
    assert_eq!(
        (retry.accepted, retry.wake_count, &retry.state),
        (true, first.wake_count, &first.state)
    );
}

#[test]
fn a_closed_workspace_refuses_new_submissions_but_still_returns_saved_ones() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let open = f.ask(&channel, "open");
    let settled = f.ask(&channel, "settled");
    let saved = f
        .resolve(&f.user, &channel, &settled.id, "before", yes())
        .unwrap();
    let request = |message: &MessageId, key: &str, action| {
        f.engine.request(
            ChannelRequest::ResolveQuestion {
                channel_id: channel.clone(),
                message_id: message.clone(),
                idempotency_key: key.into(),
                action,
            },
            |workspace| {
                let mut authority = f.authority(&f.user, workspace)?;
                authority.workspace_open = false;
                Ok(authority)
            },
            |_| false,
            || false,
        )
    };
    for (key, action) in [("answer", yes()), ("dismiss", dismiss())] {
        let error = request(&open.id, key, action).unwrap_err().to_string();
        assert!(error.contains("workspace is closed"), "{error}");
    }
    assert_eq!(f.form(&channel, &open.id).state, QuestionState::Open);
    let ChannelResponse::QuestionResolved { receipt } =
        request(&settled.id, "before", yes()).unwrap()
    else {
        panic!("question receipt")
    };
    assert_eq!(
        (receipt.accepted, receipt.wake_count, receipt.state),
        (true, saved.wake_count, saved.state)
    );
}

#[test]
fn a_store_from_before_questions_gains_them_without_losing_history() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let old = posted(f.as_actor(&f.a, send(&channel, post("old"))).unwrap());
    f.sql(
        "DROP TABLE question_changes;
         DROP TABLE question_submissions;
         DROP TABLE question_answers;
         DROP TABLE question_forms;
         ALTER TABLE channels DROP COLUMN question_change;
         ALTER TABLE notification_work DROP COLUMN question_outcome;
         PRAGMA user_version=25;",
    );
    let f = f.reopen();
    assert_eq!(f.message(&channel, &old.id).question_form, None);
    assert_eq!(f.summary(&channel).question_change, 0);
    let asked = f.ask(&channel, "ask");
    assert!(
        f.resolve(&f.user, &channel, &asked.id, "one", yes())
            .unwrap()
            .accepted
    );
}

#[test]
fn agents_read_bounded_form_state_beside_the_markdown() {
    let f = Fixture::new();
    let channel = f.wide(quiet());
    let asked = posted(
        f.as_actor(
            &f.a,
            send(
                &channel,
                ChannelPost {
                    questions: serde_json::from_value(
                        json!([{"id": "why", "ask": "Why?", "kind": "text"}]),
                    )
                    .unwrap(),
                    ..ask("ask")
                },
            ),
        )
        .unwrap(),
    );
    let page = |message: &MessageId, offset| {
        f.engine
            .with_store(|store| {
                store.compact_message(
                    read(&channel, message, false),
                    &|workspace| f.authority(&f.a, workspace),
                    offset,
                    64,
                    Some(WORKSPACE),
                )
            })
            .unwrap()
    };
    assert_eq!(
        page(&asked.id, 0)["question_form"],
        json!({"status": "open", "author_departed": false})
    );
    assert!(page(&asked.id, 8).get("question_form").is_none());

    let answer = QuestionAction::Answer {
        answers: serde_json::from_value(json!({"why": {"text": "x".repeat(5000)}})).unwrap(),
    };
    let receipt = f
        .resolve(&f.user, &channel, &asked.id, "one", answer)
        .unwrap();
    let QuestionState::Answered { answer_id, .. } = receipt.state else {
        panic!("answered state")
    };
    assert_eq!(
        page(&asked.id, 0)["question_form"],
        json!({"status": "answered", "author_departed": false, "answer_id": answer_id})
    );
    assert_eq!(
        page(&answer_id, 0)["question_answer"],
        json!({"question": asked.id, "question_sequence": asked.sequence,
            "answers": {"why": {"text": "x".repeat(5000)}}})
    );
    let claim = f.wake_claim("long", 1);
    f.claim(&claim).unwrap();
    let wake = f.wake_lookup(&claim, Some(64)).unwrap();
    assert_eq!(
        wake["post"]["question_answer"],
        json!({"question": asked.id, "question_sequence": asked.sequence,
            "answers_omitted": true})
    );
}
