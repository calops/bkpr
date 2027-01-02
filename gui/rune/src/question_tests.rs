//! How a chat fills in, sends and follows the forms in its posts.

use super::*;
use crate::fixtures::{MIRA, answering, asking, banner_answers, banner_form, question};
use bkpr_foreground_transport::{
    OpenQuestions, QuestionDecision, QuestionKind, QuestionOutcome, QuestionState, QuestionStatus,
    WorkspaceChannels,
};
use bkpr_mobile_core::chat_questions::{Choice, FormPhase};

const FORM: &str = "message-2";

fn page(messages: Vec<bkpr_foreground_transport::MessageEntry>, older: Option<u64>) -> HistoryPage {
    let sequence = messages.last().map_or(0, |message| message.sequence);
    HistoryPage {
        messages,
        next_before: older,
        next_after: None,
        cursor: ChannelCursor {
            channel_id: ChannelId("desk".into()),
            sequence,
        },
    }
}

fn yes_no(sequence: u64) -> bkpr_foreground_transport::MessageEntry {
    let ask = question("go", "Go on?", QuestionKind::YesNo, &[]);
    asking(sequence, MIRA, "Ready.", vec![ask])
}

/// A live chat whose only post asks for a yes or no.
fn asked() -> Reading {
    Reading::live(page(vec![yes_no(2)], None))
}

fn status(state: QuestionState, revision: u64) -> QuestionStatus {
    QuestionStatus {
        state,
        revision,
        author_departed: false,
    }
}

fn dismissed(revision: u64) -> QuestionStatus {
    status(QuestionState::Dismissed { at_ms: 1 }, revision)
}

fn state(reading: &Reading) -> &QuestionState {
    let mut rows = reading.chat.rows();
    let row = rows.find(|row| row.id == FORM).expect("post");
    &row.form.as_ref().expect("form").state
}

fn phase(reading: &Reading) -> Option<FormPhase> {
    reading
        .chat
        .form_draft(FORM)
        .map(|draft| draft.phase.clone())
}

/// The request, decision and key of the only command, which must resolve the form.
fn resolving(commands: &[Command]) -> (crate::model::Occurrence, QuestionDecision, String) {
    match commands {
        [
            Command::ResolveQuestion {
                request,
                post,
                decision,
                key,
                ..
            },
        ] => {
            assert_eq!(post.as_ref(), FORM);
            (*request, decision.clone(), key.clone())
        }
        _ => panic!("expected one decision"),
    }
}

fn checking(commands: &[Command]) -> crate::model::Occurrence {
    let mut reads = commands.iter().filter_map(|command| match command {
        Command::CheckQuestion { request, post, .. } if post.as_ref() == FORM => Some(*request),
        _ => None,
    });
    let request = reads.next().expect("a read of the form");
    assert!(reads.next().is_none());
    request
}

#[test]
fn a_yes_is_sent_by_the_first_press_and_shown_only_with_its_receipt() {
    let mut reading = asked();
    let commands = reading.act(|chat, _| chat.answer_now(FORM, "Yes"));
    let (request, decision, _) = resolving(&commands);
    let QuestionDecision::Answer(answers) = decision else {
        panic!("not an answer")
    };
    assert_eq!(answers["go"].selected, ["Yes"]);
    assert_eq!(state(&reading), &QuestionState::Open);
    assert!(!reading.chat.may_resolve(FORM));
    assert!(
        reading
            .act(|chat, _| chat.answer_now(FORM, "No"))
            .is_empty()
    );
    assert!(reading.act(|chat, _| chat.dismiss_form(FORM)).is_empty());

    let answered = QuestionState::Answered {
        answer_id: MessageId("message-3".into()),
        at_ms: 5,
        answers,
    };
    let outcome = QuestionOutcome::Resolved {
        accepted: true,
        woken: true,
        status: status(answered.clone(), 9),
    };
    assert!(
        reading
            .act(|chat, _| chat.resolved(request, outcome))
            .is_empty()
    );
    assert_eq!(state(&reading), &answered);
    assert_eq!(phase(&reading), None);
    assert_eq!(reading.chat.toast, None);
}

#[test]
fn a_saved_decision_that_woke_nobody_says_so_unless_the_agent_left_or_it_came_too_late() {
    let untold = "Saved. The agent wasn't notified.";
    let cases = [
        (true, false, false, Some(untold)),
        (true, true, false, None),
        (true, false, true, None),
        (false, false, false, None),
    ];
    for (accepted, woken, author_departed, toast) in cases {
        let mut reading = asked();
        let (request, ..) = resolving(&reading.act(|chat, _| chat.dismiss_form(FORM)));
        let status = QuestionStatus {
            author_departed,
            ..dismissed(9)
        };
        let outcome = QuestionOutcome::Resolved {
            accepted,
            woken,
            status,
        };
        reading.act(|chat, _| chat.resolved(request, outcome));
        assert_eq!(reading.chat.toast.as_deref(), toast, "{accepted} {woken}");
    }
}

#[test]
fn a_form_in_an_archive_offers_nothing() {
    let mut reading = asked();
    let open = OpenQuestions {
        count: 1,
        oldest: MessageId(FORM.into()),
        oldest_sequence: 2,
        needs_attention: false,
    };
    let forms = [(ChannelId("desk".into()), open)].into_iter().collect();
    let watch = reading.chat.watching();
    reading.apply(Event::WorkspaceChannels(
        watch,
        Some(WorkspaceChannels {
            open_forms: forms,
            ..Default::default()
        }),
    ));
    let selected = reading.chat.reader.selected.as_mut();
    selected.expect("channel").can_post = false;
    assert!(reading.chat.open_questions().is_none());
    assert!(!reading.chat.may_fill(FORM) && !reading.chat.may_resolve(FORM));
    assert!(
        reading
            .act(|chat, _| chat.answer_now(FORM, "Yes"))
            .is_empty()
    );
    assert!(reading.act(|chat, _| chat.dismiss_form(FORM)).is_empty());
}

/// The watch says whether the open channel takes posts.
fn posting(reading: &mut Reading, can_post: bool) {
    let watch = reading.chat.watching();
    let channels = WorkspaceChannels {
        can_post: [(ChannelId("desk".into()), can_post)].into(),
        ..Default::default()
    };
    reading.apply(Event::WorkspaceChannels(watch, Some(channels)));
}

#[test]
fn a_channel_archived_while_open_takes_no_answers_and_keeps_what_was_filled_in() {
    let mut reading = asked();
    reading.chat.choose_answer(FORM, "go", &Choice::Other);
    reading.chat.write_answer(FORM, "go", "Later today");
    posting(&mut reading, false);
    assert!(!reading.chat.writable() && !reading.chat.may_resolve(FORM));
    assert!(reading.act(|chat, _| chat.answer_form(FORM)).is_empty());
    assert!(reading.act(|chat, _| chat.dismiss_form(FORM)).is_empty());
    let draft = reading.chat.form_draft(FORM).expect("draft");
    assert_eq!(draft.field("go").expect("field").text(), "Later today");
    posting(&mut reading, true);
    assert!(reading.chat.may_resolve(FORM));
}

#[test]
fn a_decision_that_met_an_archive_was_never_in_doubt() {
    for dismisses in [false, true] {
        let mut reading = asked();
        reading.chat.choose_answer(FORM, "go", &Choice::Other);
        reading.chat.write_answer(FORM, "go", "Later today");
        let commands = reading.act(|chat, _| {
            if dismisses {
                chat.dismiss_form(FORM)
            } else {
                chat.answer_form(FORM)
            }
        });
        let (request, ..) = resolving(&commands);
        let refused = QuestionOutcome::CannotPost("read-only".into());
        let next = reading.act(|chat, _| chat.resolved(request, refused));
        assert!(next.is_empty(), "nothing is read or sent again");
        assert!(!reading.chat.writable());
        assert!(
            matches!(phase(&reading), Some(FormPhase::Failed(why)) if why.contains("read-only"))
        );
        let draft = reading.chat.form_draft(FORM).expect("draft");
        assert_eq!(draft.field("go").expect("field").text(), "Later today");
    }
}

#[test]
fn a_refused_decision_keeps_what_was_filled_in() {
    let mut reading = asked();
    reading.chat.choose_answer(FORM, "go", &Choice::Other);
    reading.chat.write_answer(FORM, "go", "Later today");
    let commands = reading.act(|chat, _| chat.answer_form(FORM));
    let (request, ..) = resolving(&commands);
    let refused = QuestionOutcome::Rejected("no room".into());
    assert!(
        reading
            .act(|chat, _| chat.resolved(request, refused))
            .is_empty()
    );
    assert_eq!(phase(&reading), Some(FormPhase::Failed("no room".into())));
    assert_eq!(state(&reading), &QuestionState::Open);
    let draft = reading.chat.form_draft(FORM).expect("draft");
    assert_eq!(draft.field("go").expect("field").text(), "Later today");
    assert!(reading.chat.may_resolve(FORM));
}

#[test]
fn an_unknown_outcome_is_read_before_the_same_decision_goes_out_under_its_key() {
    let mut reading = asked();
    let commands = reading.act(|chat, _| chat.answer_now(FORM, "Yes"));
    let (request, decision, key) = resolving(&commands);
    let lost = QuestionOutcome::Unknown("link dropped".into());
    let commands = reading.act(|chat, _| chat.resolved(request, lost));
    let request = checking(&commands);
    assert!(!reading.chat.may_resolve(FORM));

    // The read fails as well, so nothing may be sent until another one succeeds.
    reading
        .chat
        .checked(request, Err(Fault::other("link dropped")));
    assert_eq!(phase(&reading), Some(FormPhase::Unknown));
    assert!(
        reading
            .act(|chat, _| chat.answer_now(FORM, "Yes"))
            .is_empty()
    );
    assert_eq!(state(&reading), &QuestionState::Open);

    let request = checking(&reading.act(|chat, _| chat.check_form(FORM)));
    let open = status(QuestionState::Open, 2);
    reading.chat.checked(request, Ok(Some(open)));
    assert!(reading.chat.may_resolve(FORM));
    let again = resolving(&reading.act(|chat, _| chat.answer_now(FORM, "Yes")));
    assert_eq!((again.1, again.2), (decision, key));
}

#[test]
fn an_unknown_outcome_while_away_is_read_once_updates_are_back() {
    let mut reading = asked();
    let (request, ..) = resolving(&reading.act(|chat, _| chat.dismiss_form(FORM)));
    reading.end_watch(Fault::other("link dropped"));
    let lost = QuestionOutcome::Unknown("link dropped".into());
    assert!(
        reading
            .act(|chat, _| chat.resolved(request, lost))
            .is_empty()
    );
    assert_eq!(phase(&reading), Some(FormPhase::Unknown));

    let watch = reading.act(Chat::retry);
    watched(&watch, "desk");
    let commands = reading.update(ChannelUpdate::Current);
    checking(&commands);
}

#[test]
fn a_form_settled_elsewhere_updates_in_place_and_never_goes_back() {
    let mut reading = asked();
    let form = |status| ChannelUpdate::Form(MessageId(FORM.into()), status);
    assert!(reading.update(form(dismissed(8))).is_empty());
    assert_eq!(state(&reading), &QuestionState::Dismissed { at_ms: 1 });
    reading.update(form(status(QuestionState::Open, 7)));
    assert_eq!(state(&reading), &QuestionState::Dismissed { at_ms: 1 });
    // An earlier read of the post can't take it back either.
    reading.update(ChannelUpdate::Snapshot(page(vec![yes_no(2)], None)));
    assert_eq!(state(&reading), &QuestionState::Dismissed { at_ms: 1 });
}

#[test]
fn a_dismissed_form_can_still_be_answered_and_a_withdrawn_one_cannot() {
    let mut reading = asked();
    let form = |status| ChannelUpdate::Form(MessageId(FORM.into()), status);
    reading.update(form(dismissed(8)));
    reading.chat.reopen_form(FORM, true);
    resolving(&reading.act(|chat, _| chat.answer_now(FORM, "No")));

    let mut reading = asked();
    let withdrawn = QuestionState::Withdrawn {
        at_ms: 1,
        reason: None,
    };
    reading.update(form(status(withdrawn, 8)));
    assert!(
        reading
            .act(|chat, _| chat.answer_now(FORM, "No"))
            .is_empty()
    );
    assert!(reading.act(|chat, _| chat.dismiss_form(FORM)).is_empty());
}

#[test]
fn an_answer_too_long_is_never_sent_and_stays() {
    let mut reading = asked();
    let long = "a\n".repeat(8_000);
    reading.chat.choose_answer(FORM, "go", &Choice::Other);
    reading.chat.write_answer(FORM, "go", &long);
    assert!(reading.act(|chat, _| chat.answer_form(FORM)).is_empty());
    let draft = reading.chat.form_draft(FORM).expect("draft");
    assert_eq!(draft.field("go").expect("field").text(), long);
}

fn shown_form() -> Scroll {
    let post = FORM.to_owned();
    Scroll::Form { post, sequence: 2 }
}

#[test]
fn an_answer_finds_its_form_in_shown_history() {
    let form = banner_form(2);
    let answer = answering(3, &form, banner_answers());
    let mut reading = Reading::live(page(vec![form, answer], None));
    reading.write("draft");
    assert!(
        reading
            .act(|chat, _| chat.find_question("message-3"))
            .is_empty()
    );
    assert_eq!(reading.chat.scroll, Some(shown_form()));
    assert!(!reading.chat.position.follows);
    assert_eq!(reading.chat.draft().expect("draft").text, "draft");
}

#[test]
fn an_answer_reads_the_history_around_a_form_that_is_not_shown() {
    let form = banner_form(2);
    let answer = answering(30, &form, banner_answers());
    let mut reading = Reading::live(page(vec![answer], Some(30)));
    reading.write("draft");
    let commands = reading.act(|chat, _| chat.find_question("message-30"));
    let request = read(&commands, HistoryBound::After(1));
    let found = page(vec![form], Some(2));
    assert!(reading.apply(Event::History(request, Ok(found))).is_empty());
    assert_eq!(reading.chat.scroll, Some(shown_form()));
    assert!(!reading.chat.is_unreachable("message-30"));
    assert_eq!(reading.chat.draft().expect("draft").text, "draft");
}

#[test]
fn an_answer_whose_form_cannot_be_reached_says_so_itself() {
    let form = banner_form(2);
    let answer = || page(vec![answering(30, &form, banner_answers())], Some(30));
    let gone = || Ok(history(5..=6, Some(5)));
    for result in [gone(), Err(Fault::other("link dropped"))] {
        let mut reading = Reading::live(answer());
        reading.write("draft");
        let commands = reading.act(|chat, _| chat.find_question("message-30"));
        let request = read(&commands, HistoryBound::After(1));
        assert!(reading.apply(Event::History(request, result)).is_empty());
        assert!(reading.chat.is_unreachable("message-30"));
        assert_eq!(reading.chat.status(), None);
        assert_eq!(reading.shown(), [30]);
        assert_eq!(reading.chat.draft().expect("draft").text, "draft");
    }
    // Without updates nothing can be read.
    let mut reading = Reading::live(answer());
    reading.end_watch(Fault::other("link dropped"));
    assert!(
        reading
            .act(|chat, _| chat.find_question("message-30"))
            .is_empty()
    );
    assert!(reading.chat.is_unreachable("message-30"));
}

#[test]
fn the_oldest_waiting_form_is_found_outside_shown_history() {
    let mut reading = Reading::live(history(30..=31, Some(30)));
    // An older host never says how many wait.
    assert!(reading.chat.open_questions().is_none());
    assert!(reading.act(|chat, _| chat.find_open_question()).is_empty());

    let open = OpenQuestions {
        count: 2,
        oldest: MessageId(FORM.into()),
        oldest_sequence: 2,
        needs_attention: true,
    };
    let forms = [(ChannelId("desk".into()), open)].into_iter().collect();
    let watch = reading.chat.watching();
    reading.apply(Event::WorkspaceChannels(
        watch,
        Some(WorkspaceChannels {
            open_forms: forms,
            ..Default::default()
        }),
    ));
    assert_eq!(reading.chat.open_questions().expect("count").count, 2);
    let commands = reading.act(|chat, _| chat.find_open_question());
    let request = read(&commands, HistoryBound::After(1));
    let found = page(vec![yes_no(2)], Some(2));
    reading.apply(Event::History(request, Ok(found)));
    assert_eq!(reading.chat.scroll, Some(shown_form()));

    reading.apply(Event::WorkspaceChannels(watch, Some(Default::default())));
    assert!(reading.chat.open_questions().is_none());
}
