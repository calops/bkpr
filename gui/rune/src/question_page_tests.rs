//! What a touch, the keyboard and arriving updates do to the forms in a chat.

use super::*;
use crate::chat::form_key;
use crate::fixtures::{MIRA, asking, banner_form, question};
use crate::views::chat::form::field_key;
use bkpr_foreground_transport::{
    OpenQuestions, QuestionKind, QuestionState, QuestionStatus, WorkspaceChannels,
};

const YES: &str = "option-message-5-ask-Yes";

fn questions(name: &str) -> Stepper {
    let mut stepper = scene(name, PHONE, true, glass(false));
    record(&mut stepper);
    stepper
}

fn update(stepper: &mut Stepper, update: ChannelUpdate) {
    stepper.update(move |s: &mut AppState, tx: &mut Tx| {
        let watch = s.model.chat.as_ref().expect("chat").watching();
        s.receive(Event::Channel(watch, update), tx);
    });
    stepper.step_frames(30).expect("updated");
}

fn settle(stepper: &mut Stepper, post: &str, state: QuestionState) {
    let status = QuestionStatus {
        state,
        revision: 1_000,
        author_departed: false,
    };
    update(stepper, ChannelUpdate::Form(MessageId(post.into()), status));
}

/// The only posts of a chat, with a keyboard-sized room for them.
fn posts(size: (f32, f32), scale: f32, messages: Vec<MessageEntry>) -> Stepper {
    let mut stepper = scene("chat-questions", size, true, glass(false));
    record(&mut stepper);
    stepper.runtime_mut().set_system_text_scale(scale);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.chat.as_mut().expect("chat").reader.history = Default::default();
    });
    let sequence = messages.last().expect("post").sequence;
    update(
        &mut stepper,
        ChannelUpdate::Snapshot(HistoryPage {
            messages,
            next_before: None,
            next_after: None,
            cursor: ChannelCursor {
                channel_id: ChannelId("channel-desk".into()),
                sequence,
            },
        }),
    );
    update(&mut stepper, ChannelUpdate::Current);
    stepper
}

fn words(sequence: u64) -> MessageEntry {
    let ask = question("note", "What should it say?", QuestionKind::Text, &[]);
    asking(sequence, MIRA, "", vec![ask])
}

fn has(stepper: &Stepper, key: &str) -> bool {
    (elements(stepper).iter()).any(|it| it.key.as_deref() == Some(key) && !it.exiting)
}

fn says(stepper: &Stepper, words: &str) -> bool {
    (elements(stepper).iter())
        .any(|it| !it.exiting && it.text.as_deref().is_some_and(|text| text.contains(words)))
}

/// Whether a field has the focus, which keeps the soft keyboard open.
fn keyboard(stepper: &mut Stepper) -> bool {
    let core = stepper.runtime_mut().core_mut();
    core.focused_editable_input().is_some()
}

/// What is typed in the answer `question` of `post`, as the chat would send it.
fn typed(stepper: &Stepper, post: &str, question: &str) -> String {
    let chat = stepper.state().model.chat.as_ref().expect("chat");
    (chat.form_draft(post))
        .and_then(|draft| draft.field(question))
        .map_or_else(String::new, |field| field.text().to_owned())
}

#[test]
fn one_tap_answers_a_yes_or_no() {
    let mut stepper = questions("chat-questions-settled");
    tap(&mut stepper, YES);
    stepper.step_frames(10).expect("sent");
    assert_eq!(recorded(&stepper), ["answer form message-5"]);
    // The answer is on its way, so nothing more can be sent.
    tap(&mut stepper, YES);
    tap(&mut stepper, "dismiss-message-5");
    stepper.step_frames(10).expect("ignored");
    assert_eq!(recorded(&stepper).len(), 1);
    assert!(says(&stepper, "Sending"));
}

#[test]
fn dismiss_sends_once_and_a_dismissed_form_can_be_reopened() {
    let mut stepper = questions("chat-questions-settled");
    tap(&mut stepper, "dismiss-message-5");
    stepper.step_frames(10).expect("sent");
    assert_eq!(recorded(&stepper), ["dismiss form message-5"]);
    assert!(!keyboard(&mut stepper));
    settle(
        &mut stepper,
        "message-5",
        QuestionState::Dismissed { at_ms: 0 },
    );
    assert!(!has(&stepper, YES));
    tap(&mut stepper, "reopen-message-5");
    stepper.step_frames(30).expect("reopened");
    assert!(!keyboard(&mut stepper));
    assert!(has(&stepper, YES));
    tap(&mut stepper, "cancel-message-5");
    stepper.step_frames(30).expect("put away");
    assert!(!has(&stepper, YES) && has(&stepper, "reopen-message-5"));
}

#[test]
fn repeated_taps_and_presses_on_one_spot_decide_once() {
    for (key, decision) in [
        ("dismiss-message-5", "dismiss form message-5"),
        (YES, "answer form message-5"),
    ] {
        let mut stepper = questions("chat-questions-settled");
        let (x, y) = stepper.runtime_mut().find(key).expect("control");
        let state = QuestionState::Dismissed { at_ms: 0 };
        // The receipt arrives between two taps.
        for _ in 0..3 {
            stepper.runtime_mut().pointer_down(x, y);
            stepper.runtime_mut().pointer_up(x, y);
            stepper.step_frames(2).expect("tapped");
            settle(&mut stepper, "message-5", state.clone());
        }
        assert_eq!(recorded(&stepper), [decision], "{key}");
        assert!(!has(&stepper, YES), "{key} opened the form again");
    }
}

#[test]
fn a_press_that_began_before_the_form_settled_does_nothing() {
    for key in [YES, "dismiss-message-5"] {
        let mut stepper = questions("chat-questions-settled");
        let (x, y) = stepper.runtime_mut().find(key).expect("control");
        stepper.runtime_mut().pointer_down(x, y);
        stepper.step_frames(3).expect("pressed");
        let state = QuestionState::Dismissed { at_ms: 0 };
        settle(&mut stepper, "message-5", state);
        stepper.runtime_mut().pointer_up(x, y);
        stepper.step_frames(10).expect("released");
        assert!(recorded(&stepper).is_empty(), "{key}");
        assert!(!has(&stepper, YES), "{key} opened the form again");
    }
}

#[test]
fn nothing_floats_over_the_form_while_an_answer_is_typed() {
    let mut stepper = scene("chat-question-filled", PHONE, true, glass(false));
    assert!(has(&stepper, "waiting-questions"));
    tap(&mut stepper, "other-message-1-place");
    stepper.step_frames(60).expect("writing");
    assert!(keyboard(&mut stepper));
    assert!(!has(&stepper, "waiting-questions"));
    assert!(!crate::views::chat::offers_jump(stepper.state()));
    stepper.update(|_: &mut AppState, tx: &mut Tx| tx.focus("transcript", false));
    stepper.step_frames(60).expect("done");
    assert!(has(&stepper, "waiting-questions"));
}

#[test]
fn a_chosen_yes_or_no_among_several_questions_has_a_mark() {
    let asks = ["ship", "tell"].map(|id| question(id, id, QuestionKind::YesNo, &[]));
    let form = asking(1, MIRA, "", asks.into());
    let mut stepper = posts(PHONE, 1.0, vec![form]);
    let marks = |stepper: &Stepper| {
        let shown = elements(stepper);
        (shown
            .iter()
            .filter(|it| it.key.as_deref() == Some("chosen")))
        .count()
    };
    assert_eq!(marks(&stepper), 0);
    tap(&mut stepper, "option-message-1-ship-Yes");
    stepper.step_frames(20).expect("chosen");
    assert_eq!(marks(&stepper), 1);
}

#[test]
fn a_jump_to_a_form_shows_who_asked() {
    let ask = |id| question(id, id, QuestionKind::Text, &[]);
    let note = |sequence| asking(sequence, MIRA, &"A line.\n\n".repeat(6), vec![ask("note")]);
    for scale in [1.0, 1.6] {
        let mut messages: Vec<_> = (1..=6).map(note).collect();
        messages.push(banner_form(7));
        messages.extend((8..=14).map(note));
        let mut stepper = posts(PHONE, scale, messages);
        let open = OpenQuestions {
            count: 1,
            oldest: MessageId("message-7".into()),
            oldest_sequence: 7,
            needs_attention: false,
        };
        stepper.update(move |s: &mut AppState, tx: &mut Tx| {
            let watch = s.model.chat.as_ref().expect("chat").watching();
            let forms = [(ChannelId("channel-desk".into()), open)].into_iter();
            s.receive(
                Event::WorkspaceChannels(
                    watch,
                    Some(WorkspaceChannels {
                        open_forms: forms.collect(),
                        ..Default::default()
                    }),
                ),
                tx,
            );
        });
        stepper.step_frames(10).expect("counted");
        tap(&mut stepper, "waiting-questions");
        stepper.step_frames(120).expect("jumped");
        let shown = elements(&stepper);
        let [top, bottom] = stepper.state().chat_band.get();
        let post = keyed(&shown, &crate::chat::post_key(7)).rect;
        let first = "option-message-7-place-Above the composer";
        let [_, y, _, h] = keyed(&shown, first).rect;
        assert!(post[1] >= top, "{scale}: {post:?} above {top}");
        assert!(y + h <= bottom, "{scale}: {y} + {h} below {bottom}");
    }
}

#[test]
fn something_else_takes_the_keyboard_and_its_text_goes_with_the_answer() {
    let mut stepper = questions("chat-questions-settled");
    tap(&mut stepper, "other-message-5");
    stepper.step_frames(30).expect("field");
    let field = field_key("message-5", "ask");
    assert!(keyed(&elements(&stepper), &field).focused);
    tap(&mut stepper, "send-message-5");
    stepper.step_frames(5).expect("incomplete");
    assert!(recorded(&stepper).is_empty());

    stepper.runtime_mut().ime(rune::Ime::Commit("After".into()));
    stepper.step_frames(3).expect("typed");
    let unfinished = rune::Ime::Preedit(" lunch".into(), None, Vec::new());
    stepper.runtime_mut().ime(unfinished);
    stepper.step_frames(3).expect("composing");
    tap(&mut stepper, "send-message-5");
    stepper.step_frames(10).expect("sent");
    assert_eq!(recorded(&stepper), ["answer form message-5"]);
    assert_eq!(typed(&stepper, "message-5", "ask"), "After lunch");
    assert!(!stepper.state().composer.focused);
}

#[test]
fn a_form_settled_elsewhere_does_not_hand_the_keyboard_to_the_composer() {
    let mut stepper = posts(PHONE, 1.0, vec![words(1)]);
    tap(&mut stepper, &field_key("message-1", "note"));
    stepper.step_frames(5).expect("focused");
    stepper.runtime_mut().ime(rune::Ime::Commit("Half".into()));
    stepper.step_frames(3).expect("typed");
    settle(
        &mut stepper,
        "message-1",
        QuestionState::Withdrawn {
            at_ms: 0,
            reason: Some("Found out".into()),
        },
    );
    assert!(says(&stepper, "Found out"));
    stepper.runtime_mut().ime(rune::Ime::Commit(" more".into()));
    stepper.step_frames(3).expect("ignored");
    assert!(!stepper.state().composer.focused);
    assert_eq!(stepper.state().composer.text, "");
}

#[test]
fn a_word_the_input_method_has_not_finished_can_be_sent() {
    let mut stepper = posts(PHONE, 1.0, vec![words(1)]);
    tap(&mut stepper, &field_key("message-1", "note"));
    stepper.step_frames(5).expect("focused");
    let unfinished = rune::Ime::Preedit("Ship".into(), None, Vec::new());
    stepper.runtime_mut().ime(unfinished);
    stepper.step_frames(3).expect("composing");
    tap(&mut stepper, "send-message-1");
    stepper.step_frames(10).expect("sent");
    assert_eq!(recorded(&stepper), ["answer form message-1"]);
    assert_eq!(typed(&stepper, "message-1", "note"), "Ship");
}

#[test]
fn sending_an_answer_puts_the_keyboard_away() {
    for settled in [false, true] {
        let mut stepper = posts(PHONE, 1.0, (1..=3).map(words).collect());
        tap(&mut stepper, &field_key("message-2", "note"));
        stepper.step_frames(5).expect("focused");
        let unfinished = rune::Ime::Preedit("Ship".into(), None, Vec::new());
        stepper.runtime_mut().ime(unfinished);
        stepper.step_frames(3).expect("composing");
        assert!(keyboard(&mut stepper));
        tap(&mut stepper, "send-message-2");
        stepper.step_frames(1).expect("pressed");
        if settled {
            let state = QuestionState::Withdrawn {
                at_ms: 0,
                reason: None,
            };
            settle(&mut stepper, "message-2", state);
        }
        stepper.step_frames(10).expect("sent");
        assert_eq!(recorded(&stepper), ["answer form message-2"]);
        assert!(!keyboard(&mut stepper), "settled {settled}");
        assert_eq!(stepper.state().answers.focused(), None);
    }
}

#[test]
fn return_adds_a_line_to_an_answer() {
    let mut stepper = posts(PHONE, 1.0, vec![words(1)]);
    tap(&mut stepper, &field_key("message-1", "note"));
    stepper.step_frames(5).expect("focused");
    stepper.runtime_mut().ime(rune::Ime::Commit("One".into()));
    stepper.step_frames(2).expect("typed");
    press_key(&mut stepper, rune::Key::Enter);
    stepper.runtime_mut().ime(rune::Ime::Commit("two".into()));
    stepper.step_frames(2).expect("typed");
    assert_eq!(typed(&stepper, "message-1", "note"), "One\ntwo");
    assert!(recorded(&stepper).is_empty());
}

#[test]
fn the_field_being_written_in_stays_above_the_keyboard() {
    for (size, scale) in [(PHONE, 1.0), ((320.0, 640.0), 1.6)] {
        let mut stepper = posts(size, scale, (1..=4).map(words).collect());
        let field = field_key("message-4", "note");
        tap(&mut stepper, &field);
        stepper.step_frames(5).expect("focused");
        stepper.runtime_mut().set_keyboard_inset(280.0);
        stepper.step_frames(60).expect("keyboard");
        stepper.runtime_mut().ime(rune::Ime::Commit("Words".into()));
        stepper.step_frames(30).expect("typed");
        let shown = elements(&stepper);
        let [_, y, _, line] = keyed(&shown, &field).caret.expect("caret");
        let composer = keyed(&shown, "composer-text").rect[1];
        assert!(y + line <= composer, "{size:?}: {y} under {composer}");
        assert!(y >= 0.0, "{size:?}: {y} above the screen");
    }
}

#[test]
fn what_was_filled_in_survives_another_channel() {
    let mut stepper = posts(PHONE, 1.0, vec![words(1)]);
    tap(&mut stepper, &field_key("message-1", "note"));
    stepper.step_frames(5).expect("focused");
    let unfinished = rune::Ime::Preedit("Kept".into(), None, Vec::new());
    stepper.runtime_mut().ime(unfinished);
    stepper.step_frames(3).expect("composing");
    for channel in ["channel-team", "channel-desk"] {
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            s.chat(|chat, generation| chat.choose(generation, channel));
        });
        stepper.step_frames(20).expect("switched");
        assert!(!stepper.state().composer.focused);
    }
    let page = HistoryPage {
        messages: vec![words(1)],
        next_before: None,
        next_after: None,
        cursor: ChannelCursor {
            channel_id: ChannelId("channel-desk".into()),
            sequence: 1,
        },
    };
    update(&mut stepper, ChannelUpdate::Snapshot(page));
    assert_eq!(typed(&stepper, "message-1", "note"), "Kept");
    let edit = stepper.state().answers.get("message-1", "note");
    assert_eq!(edit.expect("editor").text, "Kept");
}

#[test]
fn a_post_that_arrives_does_not_move_the_form_being_filled_in() {
    let mut stepper = posts(PHONE, 1.0, (1..=4).map(words).collect());
    tap(&mut stepper, &field_key("message-4", "note"));
    stepper.step_frames(5).expect("focused");
    stepper.runtime_mut().ime(rune::Ime::Commit("Words".into()));
    stepper.step_frames(30).expect("typed");
    let card = form_key("message-4");
    let before = keyed(&elements(&stepper), &card).rect[1];
    let page = HistoryPage {
        messages: vec![words(5)],
        next_before: None,
        next_after: None,
        cursor: ChannelCursor {
            channel_id: ChannelId("channel-desk".into()),
            sequence: 5,
        },
    };
    update(&mut stepper, ChannelUpdate::Appended(page));
    assert!(
        stepper
            .state()
            .model
            .chat
            .as_ref()
            .expect("chat")
            .rows()
            .count()
            == 5
    );
    assert_eq!(keyed(&elements(&stepper), &card).rect[1], before);
}

#[test]
fn the_waiting_button_counts_forms_and_clears_the_jump_circle_and_the_composer() {
    for (width, scale) in [(390.0, 1.0), (320.0, 2.0)] {
        let mut stepper = scene("chat-question-filled", (width, 700.0), true, glass(false));
        stepper.runtime_mut().set_system_text_scale(scale);
        stepper.step_frames(60).expect("settled");
        let shown = elements(&stepper);
        let [x, y, w, h] = keyed(&shown, "waiting-questions").rect;
        assert!(x >= 0.0 && x + w <= width, "{width}: {x} + {w}");
        assert!(y + h <= keyed(&shown, "composer-text").rect[1]);
        let circle = jump_key(&stepper).expect("away from the end");
        assert!(
            x + w <= keyed(&shown, &circle).rect[0],
            "{width}: over the circle"
        );
    }
}

#[test]
fn every_choice_is_a_full_row_of_touch_size_within_its_card() {
    for (width, scale) in [(390.0, 1.0), (320.0, 2.0)] {
        for name in ["chat-question-filled", "chat-questions"] {
            let mut stepper = scene(name, (width, 1600.0), true, glass(false));
            stepper.runtime_mut().set_system_text_scale(scale);
            stepper.step_frames(60).expect("settled");
            let shown = elements(&stepper);
            let mut seen = 0;
            let card = (shown.iter()).find(|it| {
                it.key
                    .as_deref()
                    .is_some_and(|key| key.starts_with("form-message-"))
            });
            let [left, _, room, _] = card.expect("form").rect;
            for element in &shown {
                let Some(key) = element.key.as_deref() else {
                    continue;
                };
                let control = ["option-", "other-", "send-", "dismiss-", "reopen-"];
                if !control.iter().any(|prefix| key.starts_with(prefix)) {
                    continue;
                }
                let [x, _, w, h] = element.rect;
                assert!(h >= 43.9, "{key} is {h} high");
                assert!(
                    x >= left && x + w <= left + room,
                    "{key}: {x} + {w} in {left} + {room}"
                );
                seen += 1;
            }
            assert!(seen > 6, "{name}: {seen} controls");
        }
    }
}

#[test]
fn an_answer_line_shows_its_details_when_the_question_is_gone() {
    let stepper = questions("chat-question-lost");
    assert!(says(&stepper, "Couldn't open the question"));
    assert!(says(&stepper, "Above the composer"));
    let stepper = questions("chat-questions-settled");
    assert!(!says(&stepper, "Couldn't open the question"));
}

/// Tap a spot of the window with a finger.
fn touch(stepper: &mut Stepper, (x, y): (f32, f32)) {
    use rune::TouchPhase::{Ended, Started};
    let runtime = stepper.runtime_mut();
    runtime.touch(1, Started, x, y, 1.0);
    runtime.touch(1, Ended, x, y, 1.05);
    stepper.step_frames(2).expect("tapped");
}

fn yes_no(sequence: u64) -> MessageEntry {
    let mut ask = question("ask", "Merge it now?", QuestionKind::YesNo, &[]);
    ask.other = true;
    asking(sequence, MIRA, "", vec![ask])
}

/// Whether two rects share any point.
fn meet([ax, ay, aw, ah]: [f32; 4], [bx, by, bw, bh]: [f32; 4]) -> bool {
    ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah
}

const SIZES: [((f32, f32), f32); 4] = [
    ((390.0, 844.0), 1.0),
    ((320.0, 640.0), 1.0),
    ((390.0, 844.0), 2.0),
    ((320.0, 640.0), 2.0),
];

#[test]
fn a_repeated_tap_on_answer_anyway_never_answers() {
    let mut seen = 0;
    for (size, scale) in SIZES {
        // Everywhere between the top of a short chat and the end of a long one.
        for (before, after) in [(0, 0), (1, 0), (2, 0), (3, 0), (8, 0), (4, 1), (8, 2)] {
            let at = before + 1;
            let messages = (1..=before).map(words).chain([yes_no(at)]);
            let messages = messages.chain((at + 1..=at + after).map(words));
            let mut stepper = posts(size, scale, messages.collect());
            let post = format!("message-{at}");
            settle(&mut stepper, &post, QuestionState::Dismissed { at_ms: 0 });
            let reopen = format!("reopen-{post}");
            stepper.update(|s: &mut AppState, tx: &mut Tx| {
                s.model.chat.as_mut().expect("chat").position.follows = true;
                tx.scroll_to_bottom_instant("transcript");
            });
            stepper.step_frames(5).expect("at the end");
            let name = format!("{size:?} {scale} {before} {after}");
            let rect = keyed(&elements(&stepper), &reopen).rect;
            let [top, bottom] = stepper.state().chat_band.get();
            if rect[1] < top || rect[1] + rect[3] > bottom {
                continue;
            }
            let (x, y) = stepper.runtime_mut().find(&reopen).expect("reopen");
            for _ in 0..4 {
                touch(&mut stepper, (x, y));
            }
            stepper.step_frames(30).expect("open");
            assert!(recorded(&stepper).is_empty(), "{name}");
            // Later, a Yes on the same spot is meant.
            let yes = format!("option-{post}-ask-Yes");
            let spot = [x - 1.0, y - 1.0, 2.0, 2.0];
            for label in ["Yes", "No"] {
                let choice = format!("option-{post}-ask-{label}");
                let choice = keyed(&elements(&stepper), &choice).rect;
                assert!(
                    !meet(choice, spot),
                    "{name}: {label} at {choice:?} under {spot:?}"
                );
            }
            seen += 1;
            if let Some(press) = &mut stepper.state_mut().form_press {
                press.began -= std::time::Duration::from_secs(1);
            }
            tap(&mut stepper, &yes);
            stepper.step_frames(3).expect("answered");
            assert_eq!(
                recorded(&stepper),
                [format!("answer form {post}")],
                "{name}"
            );
        }
    }
    assert!(seen > 20, "only {seen} cases had the button in reach");
}

#[test]
fn a_double_tap_on_answer_anyway_sends_nothing_wherever_the_form_opens() {
    for height in (480..=800).step_by(40) {
        for kind in [QuestionKind::YesNo, QuestionKind::One] {
            let ask = question("ask", "Merge it now?", kind, &["Here"]);
            let form = asking(2, MIRA, "", vec![ask]);
            let mut stepper = posts((390.0, height as f32), 1.0, vec![words(1), form]);
            if kind == QuestionKind::One {
                // The choice is kept, so the form can be sent as soon as it opens again.
                tap(&mut stepper, "option-message-2-ask-Here");
                stepper.step_frames(5).expect("chosen");
            }
            settle(
                &mut stepper,
                "message-2",
                QuestionState::Dismissed { at_ms: 0 },
            );
            let spot = stepper.runtime_mut().find("reopen-message-2");
            for _ in 0..4 {
                touch(&mut stepper, spot.expect("reopen"));
            }
            assert!(recorded(&stepper).is_empty(), "{height} {kind:?}");
            assert!(has(&stepper, "cancel-message-2"), "{height} {kind:?}");
        }
    }
}

/// Whatever floats above the composer and takes touches.
fn floating(stepper: &Stepper) -> Vec<String> {
    (elements(stepper)
        .iter()
        .filter(|it| !it.exiting && it.opacity > 0.0))
    .filter_map(|it| it.key.clone())
    .filter(|key| key == "waiting-questions" || key.starts_with("jump-latest"))
    .collect()
}

#[test]
fn nothing_floats_over_the_actions_of_a_form() {
    for (size, scale) in SIZES {
        let mut stepper = posts(size, scale, (1..=6).map(words).collect());
        let open = OpenQuestions {
            count: 6,
            oldest: MessageId("message-1".into()),
            oldest_sequence: 1,
            needs_attention: false,
        };
        stepper.update(move |s: &mut AppState, tx: &mut Tx| {
            let watch = s.model.chat.as_ref().expect("chat").watching();
            let channels = WorkspaceChannels {
                open_forms: [(ChannelId("channel-desk".into()), open)].into(),
                ..Default::default()
            };
            s.receive(Event::WorkspaceChannels(watch, Some(channels)), tx);
        });
        stepper.step_frames(30).expect("counted");
        assert_eq!(
            floating(&stepper),
            ["waiting-questions"],
            "{size:?} {scale}"
        );
        let mut hidden = 0;
        for step in 0..60 {
            stepper.runtime_mut().wheel(150.0, 250.0, 11.0);
            stepper.step_frames(20).expect("scrolled");
            let shown = elements(&stepper);
            let floats = floating(&stepper);
            hidden += usize::from(floats.is_empty());
            for float in &floats {
                for control in &shown {
                    let key = control.key.as_deref().unwrap_or_default();
                    if key.starts_with("dismiss-") || key.starts_with("send-") {
                        let [a, b] = [keyed(&shown, float).rect, control.rect];
                        assert!(!meet(a, b), "{size:?} {scale} {step}: {float} over {key}");
                    }
                }
            }
        }
        assert!(
            (1..50).contains(&hidden),
            "{size:?} {scale}: hidden {hidden} times"
        );
    }
}

#[test]
fn a_notice_in_the_last_form_leaves_its_actions_where_they_were() {
    for (size, scale) in SIZES {
        let ask = question("ask", "Where?", QuestionKind::One, &["Here", "There"]);
        let form = asking(5, MIRA, "", vec![ask]);
        let mut stepper = posts(size, scale, (1..=4).map(words).chain([form]).collect());
        tap(&mut stepper, "option-message-5-ask-There");
        stepper.step_frames(30).expect("chosen");
        let before = keyed(&elements(&stepper), "send-message-5").rect;
        let status = QuestionStatus {
            state: QuestionState::Open,
            revision: 1_000,
            author_departed: true,
        };
        let event = ChannelUpdate::Form(MessageId("message-5".into()), status);
        update(&mut stepper, event);
        assert!(says(&stepper, "has left"));
        let after = keyed(&elements(&stepper), "send-message-5").rect;
        assert!(
            (before[1] - after[1]).abs() < 1.0,
            "{size:?} {scale}: {before:?} {after:?}"
        );
        tap(&mut stepper, "send-message-5");
        stepper.step_frames(3).expect("sent");
        assert_eq!(recorded(&stepper), ["answer form message-5"]);
    }
}

#[test]
fn an_archive_keeps_the_answer_in_sight_without_any_action() {
    let mut stepper = posts(PHONE, 1.0, vec![words(1), yes_no(2)]);
    tap(&mut stepper, &field_key("message-1", "note"));
    stepper.step_frames(5).expect("focused");
    stepper.runtime_mut().ime(rune::Ime::Commit("After".into()));
    stepper.step_frames(3).expect("typed");
    let unfinished = rune::Ime::Preedit(" lunch".into(), None, Vec::new());
    stepper.runtime_mut().ime(unfinished);
    stepper.step_frames(3).expect("composing");
    stepper.update(|s: &mut AppState, tx: &mut Tx| {
        let watch = s.model.chat.as_ref().expect("chat").watching();
        let channels = WorkspaceChannels {
            can_post: [(ChannelId("channel-desk".into()), false)].into(),
            ..Default::default()
        };
        s.receive(Event::WorkspaceChannels(watch, Some(channels)), tx);
    });
    stepper.step_frames(60).expect("archived");
    assert!(says(&stepper, "After lunch"));
    assert!(says(&stepper, "read-only"));
    assert!(!keyboard(&mut stepper));
    let shown = elements(&stepper);
    let actions = ["send-", "dismiss-", "option-", "other-", "reopen-"];
    for key in shown
        .iter()
        .filter(|it| !it.exiting)
        .filter_map(|it| it.key.as_deref())
    {
        assert!(
            !actions.iter().any(|action| key.starts_with(action)),
            "{key}"
        );
    }
}

#[test]
fn the_words_of_every_action_stay_within_the_card() {
    for state in [QuestionState::Open, QuestionState::Dismissed { at_ms: 0 }] {
        let mut stepper = posts((320.0, 1200.0), 2.0, vec![yes_no(1)]);
        settle(&mut stepper, "message-1", state);
        let shown = elements(&stepper);
        let [left, _, room, _] = keyed(&shown, &form_key("message-1")).rect;
        let words = ["Write something else…", "Dismiss", "Answer anyway"];
        let named = |it: &&ElementInfo| it.text.as_deref().is_some_and(|it| words.contains(&it));
        let mut seen = 0;
        for it in shown.iter().filter(named) {
            let [x, _, w, _] = it.rect;
            assert!(
                x >= left && x + w <= left + room,
                "{:?}: {x} + {w}",
                it.text
            );
            seen += 1;
        }
        assert!(seen > 0);
    }
}
