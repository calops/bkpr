//! The line typed for a terminal pane: whose it is, and what becomes of it once submitted.

use super::*;
use crate::model::InputState;
use crate::views::pane::HELD_PANES;
use bkpr_foreground_transport::{PaneInput, PaneInputOutcome, PaneInputSubmitError};

const SHELL: &str = "pane-shell";
const AGENT: &str = "pane-agent";

/// A phone on a pane that takes input, recording its commands.
fn pane() -> Stepper {
    let mut stepper = scene("pane", PHONE, true, glass(true));
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| visit(s, SHELL));
    settle(&mut stepper);
    stepper
}

fn settle(stepper: &mut Stepper) {
    stepper.step_frames(60).expect("settle");
}

/// Leave the shown pane, open `id` and have it grant input.
fn visit(s: &mut AppState, id: &str) {
    s.act(|model| {
        model.back();
        model.open_pane(id);
    });
    grant(s);
}

/// The shown attachment runs and grants input.
fn grant(s: &mut AppState) {
    let watch = watch(s);
    s.handle(Event::Running(watch, true));
    s.handle(Event::Input(watch, PaneInputOutcome::Enabled, None));
}

fn watch(s: &AppState) -> u64 {
    s.model.pane.as_ref().expect("pane").generation
}

fn typed(s: &AppState) -> &str {
    let editor = s.lines.editor().expect("editor");
    assert!(!editor.is_composing(), "the word is still unfinished");
    &editor.text
}

/// Type `text` and submit it with the button; returns the attachment and the submission.
fn submit(stepper: &mut Stepper, text: &'static str) -> (u64, Occurrence) {
    stepper.update(move |s: &mut AppState, _: &mut Tx| s.type_line(text));
    stepper.step_frames(2).expect("typed");
    tap(stepper, "send-line");
    stepper.step_frames(2).expect("sent");
    let s = stepper.state();
    let sent = s.model.pane.as_ref().expect("pane").submitting;
    (watch(s), sent.expect("a submission"))
}

/// The text drawn inside `button`.
fn caption<'a>(shown: &'a [ElementInfo], button: &ElementInfo) -> &'a ElementInfo {
    let inside = format!("{}/", button.path);
    (shown.iter())
        .find(|element| element.text.is_some() && element.path.starts_with(&inside))
        .expect("caption")
}

#[test]
fn resume_watching_is_centred() {
    let mut stepper = pane();
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.pane.as_mut().expect("pane").paused = true;
    });
    settle(&mut stepper);
    let shown = elements(&stepper);
    let button = keyed(&shown, "resume-pane");
    let ([x, _, width, _], [_, _, caption, _]) = (button.rect, caption(&shown, button).rect);
    assert!(
        width > caption && caption > 60.0,
        "{width} around {caption}"
    );
    let middle = x + width / 2.0;
    assert!((middle - PHONE.0 / 2.0).abs() < 1.0, "centred on {middle}");
}

/// The label of the line kept beside the editor, whose two actions fit the page.
fn kept(stepper: &Stepper) -> Option<String> {
    let elements = elements(stepper);
    let shown = |key: &str| {
        (elements.iter()).find(|element| !element.exiting && element.key.as_deref() == Some(key))
    };
    let (line, discard) = (shown("restore-line")?, shown("discard-line")?);
    let ([x, _, width, _], [next, _, last, _]) = (line.rect, discard.rect);
    assert!(
        x >= 0.0 && width > 40.0 && x + width <= next && next + last <= PHONE.0,
        "{:?}, {:?}",
        line.rect,
        discard.rect
    );
    line.label.clone()
}

fn submits(stepper: &Stepper) -> usize {
    let log = recorded(stepper).iter();
    log.filter(|command| *command == "submit line").count()
}

#[test]
fn an_unsent_line_stays_with_its_pane() {
    let mut stepper = pane();
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.type_line("rm -r build");
        visit(s, AGENT);
        assert_eq!(typed(s), "");
        s.type_line("yes");
        visit(s, SHELL);
        assert_eq!(typed(s), "rm -r build");
        visit(s, AGENT);
        assert_eq!(typed(s), "yes");
    });
    assert_eq!(submits(&stepper), 0);
}

#[test]
fn a_line_outlives_its_attachment_but_not_its_session_runtime() {
    let mut stepper = pane();
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.type_line("make");
        s.act(|model| model.set_foreground(false));
        s.act(|model| {
            model.set_foreground(true);
            model.resume_pane();
        });
        grant(s);
        assert_eq!(typed(s), "make", "another attachment");

        s.model.pane.as_mut().expect("pane").session.name = "renamed".into();
        s.flush();
        assert_eq!(typed(s), "make", "a renamed session");

        let pane = s.model.pane.as_mut().expect("pane");
        pane.session.session_instance_id = "instance-2".into();
        s.flush();
        assert_eq!(typed(s), "", "another runtime with the same pane ID");
    });
}

/// Neither the focus nor a word the input method has not finished crosses to another pane, even
/// if both are on screen in turn within one frame.
#[test]
fn an_unfinished_word_stays_with_its_pane() {
    let mut stepper = pane();
    tap(&mut stepper, "line");
    settle(&mut stepper);
    assert_eq!(focused(&stepper).as_deref(), Some("line"));
    let word = rune::Ime::Preedit("unfin".into(), None, Vec::new());
    stepper.runtime_mut().ime(word);
    stepper.step_frames(4).expect("composing");
    stepper.update(|s: &mut AppState, _: &mut Tx| visit(s, AGENT));
    settle(&mut stepper);
    assert_eq!(typed(stepper.state()), "");
    assert_ne!(focused(&stepper).as_deref(), Some("line"));
    stepper.update(|s: &mut AppState, _: &mut Tx| visit(s, SHELL));
    settle(&mut stepper);
    assert_eq!(typed(stepper.state()), "unfin");
    assert_ne!(focused(&stepper).as_deref(), Some("line"));
}

#[test]
fn a_line_that_was_not_admitted_stays_in_the_editor() {
    let mut stepper = pane();
    submit(&mut stepper, "first");
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.type_line("second");
    });
    stepper.step_frames(2).expect("typed");
    // Return, since the button rests while a submission is pending.
    tap(&mut stepper, "line");
    settle(&mut stepper);
    press_key(&mut stepper, rune::Key::Enter);
    assert_eq!(typed(stepper.state()), "second");
    assert_eq!(submits(&stepper), 1);
}

#[test]
fn only_its_own_accepted_receipt_drops_a_line() {
    let mut stepper = pane();
    let (watch, line) = submit(&mut stepper, "make");
    assert_eq!(typed(stepper.state()), "");
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        // The receipt of a key typed before it.
        s.handle(Event::Input(watch, PaneInputOutcome::Accepted, None));
        let pane = s.model.pane.as_ref().expect("pane");
        assert_eq!(pane.submitting, Some(line), "a key ended the submission");
    });
    stepper.step_frames(30).expect("pending");
    assert_eq!(kept(&stepper), None, "a pending line is not in doubt");
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.handle(Event::Input(watch, PaneInputOutcome::Accepted, Some(line)));
        assert_eq!(s.model.pane.as_ref().expect("pane").submitting, None);
        visit(s, AGENT);
        visit(s, SHELL);
    });
    settle(&mut stepper);
    assert_eq!(kept(&stepper), None);
    assert_eq!(typed(stepper.state()), "");
}

#[test]
fn a_refused_line_returns_without_replacing_a_newer_one() {
    for newer in ["", "ls"] {
        let mut stepper = pane();
        let (watch, line) = submit(&mut stepper, "make");
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            s.type_line(newer);
            let refused = PaneInputSubmitError::Full;
            s.handle(Event::InputRefused(watch, refused, Some(line)));
        });
        settle(&mut stepper);
        if newer.is_empty() {
            assert_eq!(typed(stepper.state()), "make");
            assert_eq!(kept(&stepper), None);
        } else {
            assert_eq!(typed(stepper.state()), "ls");
            assert_eq!(kept(&stepper).as_deref(), Some("Not sent: make"));
            // Taking it back sets the newer line aside instead.
            tap(&mut stepper, "restore-line");
            settle(&mut stepper);
            assert_eq!(typed(stepper.state()), "make");
            assert_eq!(kept(&stepper).as_deref(), Some("Set aside: ls"));
        }
        assert_eq!(submits(&stepper), 1, "it was sent again");
    }
}

#[test]
fn an_unconfirmed_line_is_kept_and_named_but_never_put_back() {
    let outcomes = [
        (PaneInputOutcome::Unknown, "Delivery unknown: make"),
        (PaneInputOutcome::EnterUnknown, "Enter unconfirmed: make"),
        (
            PaneInputOutcome::TextOnly { grant_lost: false },
            "Enter not sent: make",
        ),
    ];
    for (outcome, label) in outcomes {
        let mut stepper = pane();
        let (watch, line) = submit(&mut stepper, "make");
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            s.handle(Event::Input(watch, outcome, Some(line)));
        });
        settle(&mut stepper);
        assert_eq!(typed(stepper.state()), "", "{label}");
        assert_eq!(kept(&stepper).as_deref(), Some(label));
        assert_eq!(submits(&stepper), 1, "{label}: it was sent again");
    }
}

/// Unresolved text is never given up for another line, and never stops keys or typing.
#[test]
fn another_line_waits_for_the_unresolved_one() {
    for (outcome, label) in [
        (PaneInputOutcome::Rejected, "Not sent: make"),
        (
            PaneInputOutcome::TextOnly { grant_lost: false },
            "Enter not sent: make",
        ),
    ] {
        for restored in [false, true] {
            let mut stepper = pane();
            let (watch, line) = submit(&mut stepper, "make");
            stepper.update(move |s: &mut AppState, _: &mut Tx| {
                s.type_line("ls");
                s.handle(Event::Input(watch, outcome, Some(line)));
                // A rejection takes the grant along; the pane gives it again.
                s.model.pane.as_mut().expect("pane").input = InputState::Enabled;
            });
            settle(&mut stepper);
            tap(&mut stepper, "line");
            settle(&mut stepper);
            press_key(&mut stepper, rune::Key::Enter);
            press_key(&mut stepper, rune::Key::Text("a".into()));
            assert!(typed(stepper.state()).contains('a'), "typing stopped");
            tap(&mut stepper, "send-line");
            settle(&mut stepper);
            assert_eq!(submits(&stepper), 1, "{label}: it was sent over");
            assert_eq!(kept(&stepper).as_deref(), Some(label));
            stepper.update(|s: &mut AppState, _: &mut Tx| {
                s.type_line("ls");
                s.act(|model| {
                    assert!(
                        model.pane_input(PaneInput::Text("k".into())),
                        "keys stopped"
                    );
                });
            });
            stepper.step_frames(2).expect("typed");

            let action = if restored {
                "restore-line"
            } else {
                "discard-line"
            };
            tap(&mut stepper, action);
            settle(&mut stepper);
            let (now, then) = if restored { ("make", "ls") } else { ("ls", "") };
            assert_eq!(typed(stepper.state()), now, "{label}");
            tap(&mut stepper, "send-line");
            settle(&mut stepper);
            assert_eq!(submits(&stepper), 2, "{label}");
            assert_eq!(typed(stepper.state()), then, "{label}: the line set aside");
        }
    }
}

/// At the limit nothing is dropped unasked: a new pane waits for its editor, not for its keys.
#[test]
fn a_full_store_keeps_every_line_until_the_user_discards_one() {
    let mut stepper = pane();
    let (watch, line) = submit(&mut stepper, "make-secret");
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.handle(Event::Input(watch, PaneInputOutcome::Unknown, Some(line)));
        s.type_line("ls-secret");
        let show = |s: &mut AppState, other: usize| {
            s.model.pane.as_mut().expect("pane").pane_id = format!("pane-{other}");
            s.flush();
        };
        // Panes left without text take no room.
        for other in 0..2 * HELD_PANES {
            show(s, other);
            assert_eq!(typed(s), "");
        }
        for other in 1..HELD_PANES {
            show(s, other);
            s.type_line("draft-secret");
        }
        show(s, HELD_PANES);
        assert!(s.lines.editor().is_none(), "a line was dropped for it");
        s.model.pane.as_mut().expect("pane").input = InputState::Enabled;
        s.act(|model| {
            assert!(
                model.pane_input(PaneInput::Text("k".into())),
                "keys stopped"
            );
        });
        show(s, 1);
        assert_eq!(typed(s), "draft-secret");
        show(s, HELD_PANES);
    });
    settle(&mut stepper);
    let shown = elements(&stepper);
    let button = keyed(&shown, "discard-oldest");
    assert_eq!(button.label.as_deref(), Some("Discard oldest pane draft"));
    let ([x, _, width, _], [_, _, caption, _]) = (button.rect, caption(&shown, button).rect);
    assert!(
        width > caption && caption > 100.0,
        "{width} around {caption}"
    );
    assert!(
        (x + width - (PHONE.0 - 12.0)).abs() < 1.0,
        "ends at {}",
        x + width
    );
    let leaks = |text: &Option<String>| text.as_ref().is_some_and(|text| text.contains("secret"));
    let leaked = shown
        .iter()
        .any(|element| leaks(&element.label) || leaks(&element.text));
    assert!(!leaked, "another pane's text is shown");
    tap(&mut stepper, "discard-oldest");
    settle(&mut stepper);
    assert_eq!(typed(stepper.state()), "");
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.pane.as_mut().expect("pane").pane_id = "pane-2".into();
        s.flush();
        assert_eq!(typed(s), "draft-secret", "more than one was dropped");
    });
}

#[test]
fn a_receipt_after_leaving_settles_the_line_of_its_own_pane() {
    for accepted in [false, true] {
        let mut stepper = pane();
        let (watch, line) = submit(&mut stepper, "make");
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            visit(s, AGENT);
            visit(s, SHELL);
        });
        settle(&mut stepper);
        assert_eq!(kept(&stepper).as_deref(), Some("Delivery unknown: make"));
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            visit(s, AGENT);
            s.type_line("yes");
            s.handle(if accepted {
                Event::Input(watch, PaneInputOutcome::Accepted, Some(line))
            } else {
                Event::InputRefused(watch, PaneInputSubmitError::Closed, Some(line))
            });
            assert_eq!(typed(s), "yes", "it reached another pane");
            visit(s, SHELL);
        });
        settle(&mut stepper);
        assert_eq!(kept(&stepper), None);
        let expected = if accepted { "" } else { "make" };
        assert_eq!(typed(stepper.state()), expected);
        assert_eq!(submits(&stepper), 1);
    }
}

#[test]
fn a_long_kept_line_fits_the_page() {
    let mut stepper = pane();
    let long = "cargo test --workspace --all-targets -- --nocapture --test-threads 1 pane";
    let (watch, line) = submit(&mut stepper, long);
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.handle(Event::Input(watch, PaneInputOutcome::Unknown, Some(line)));
    });
    settle(&mut stepper);
    assert_eq!(kept(&stepper), Some(format!("Delivery unknown: {long}")));
}

#[test]
fn a_held_return_submits_once() {
    let mut stepper = pane();
    stepper.update(|s: &mut AppState, _: &mut Tx| s.type_line("make"));
    tap(&mut stepper, "line");
    settle(&mut stepper);
    press_key(&mut stepper, rune::Key::Enter);
    let (watch, line) = {
        let s = stepper.state();
        let sent = s.model.pane.as_ref().expect("pane").submitting;
        (watch(s), sent.expect("a submission"))
    };
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.handle(Event::Input(watch, PaneInputOutcome::Accepted, Some(line)));
    });
    for _ in 0..3 {
        let _input = input_time::scope(Some(Instant::now()));
        stepper
            .runtime_mut()
            .repeat_key(plain_key(rune::Key::Enter));
        stepper.step_frames(2).expect("held");
    }
    assert_eq!(submits(&stepper), 1);
}
