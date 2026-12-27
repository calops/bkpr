//! The Chat composer's focus, soft keyboard and unfinished word when its chat or channel goes.

use super::*;
use crate::fixtures;
use bkpr_foreground_transport::ChannelUpdate;
use bkpr_mobile_core::chat_draft::Target;
use rune::edit::{RegionEdit, SeenText};
use std::ops::Range;

const DRAFT: &str = "kept words";
const OTHER: &str = "another draft";
const WORD: &str = " unfin";
const TEAM: &str = "channel-team";
const DESK: &str = "channel-desk";

/// A phone on #team's chat, with a different draft in #desk.
struct Phone {
    stepper: Stepper,
    clock: f64,
}

impl Phone {
    fn new(reduced: bool) -> Self {
        let mut stepper = scene("chat", PHONE, false, glass(true));
        stepper.runtime_mut().set_system_reduced_motion(reduced);
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            for (channel, draft) in [(DESK, OTHER), (TEAM, DRAFT)] {
                s.chat(|chat, generation| chat.choose(generation, channel));
                s.type_draft(draft);
            }
        });
        let mut phone = Self {
            stepper,
            clock: 10.0,
        };
        phone.frames(10);
        assert_eq!(phone.saved(TEAM).as_deref(), Some(DRAFT));
        assert_eq!(phone.saved(DESK).as_deref(), Some(OTHER));
        phone
    }

    fn frames(&mut self, count: usize) {
        self.stepper.step_frames(count).expect("frames");
    }

    /// A finger's tap at a point, handled at the next frame.
    fn tap_at(&mut self, (x, y): (f32, f32)) {
        self.clock += 5.0;
        let runtime = self.stepper.runtime_mut();
        runtime.touch(1, TouchPhase::Started, x, y, self.clock);
        runtime.touch(1, TouchPhase::Ended, x, y, self.clock + 0.05);
    }

    fn tap(&mut self, key: &str) {
        let at = self.stepper.runtime().find(key);
        self.tap_at(at.unwrap_or_else(|| panic!("no {key}")));
    }

    /// Focuses the field by touch, with the caret at the end.
    fn focus(&mut self) {
        self.tap("draft");
        self.frames(10);
        assert!(self.typing(), "a tap did not focus the field");
        self.stepper.update(|s: &mut AppState, _: &mut Tx| {
            let end = s.composer.text.len();
            s.composer.set_selection(end, end);
            s.draft_selected();
        });
        self.frames(1);
    }

    /// Focuses the field and starts a word the input method hasn't finished.
    fn compose(&mut self) {
        self.focus();
        let word = rune::Ime::Preedit(WORD.into(), None, Vec::new());
        self.stepper.runtime_mut().ime(word);
        self.frames(4);
        assert!(self.stepper.state().composer.is_composing());
    }

    /// Focuses the field and has the input method mark the draft's first word to replace next.
    fn mark(&mut self) {
        self.focus();
        self.stepper.update(|s: &mut AppState, _: &mut Tx| {
            let seen = SeenText {
                revision: Some(s.composer.content_revision()),
                edits: Vec::new(),
            };
            let mark = RegionEdit::Mark { range: 0..4, seen };
            s.composer.ime(&rune::Ime::Region(mark));
        });
        self.frames(1);
        assert_eq!(self.marked(), Some(0..4));
    }

    fn marked(&self) -> Option<Range<usize>> {
        self.stepper.state().composer.composing_region()
    }

    fn close_channel(&mut self) {
        self.stepper.update(|s: &mut AppState, _: &mut Tx| {
            let watch = s.model.chat.as_ref().expect("chat").watching();
            s.handle(Event::Channel(watch, ChannelUpdate::Closed));
        });
        self.frames(10);
    }

    fn leave(&mut self, out: Out) {
        match out {
            Out::Header => self.tap("back"),
            out => leave(&mut self.stepper, out),
        }
    }

    fn arrive(&mut self) {
        self.frames(90);
        assert_eq!(self.stepper.state().model.page, Page::Workspaces);
    }

    fn reopen(&mut self) {
        self.tap("chat-workspace-rune");
        self.frames(90);
        assert_eq!(self.stepper.state().model.page, Page::Chat);
    }

    /// Whether the field has focus, which is when Android is asked for the soft keyboard.
    fn typing(&mut self) -> bool {
        let field = focused(&self.stepper).as_deref() == Some("draft");
        let core = self.stepper.runtime_mut().core_mut();
        assert_eq!(core.focused_editable_input().is_some(), field);
        field
    }

    /// The text the field shows, which must hold no unfinished word.
    fn shown(&self) -> &str {
        let composer = &self.stepper.state().composer;
        assert!(!composer.is_composing(), "the word is still unfinished");
        &composer.text
    }

    /// The draft kept for `channel`.
    fn saved(&self, channel: &str) -> Option<String> {
        let chat = self.stepper.state().model.chat.as_ref().expect("chat");
        let channels = fixtures::channels();
        let entry = channels.iter().find(|entry| entry.id.as_ref() == channel);
        let target = Target::new(&chat.place.session, entry.expect("channel"));
        chat.composer.text(target).map(str::to_owned)
    }
}

/// Focus, leave by `out` and reopen: the draft is back, and only a new tap focuses it.
fn reopens_without_the_keyboard(out: Out, dismissed: bool) {
    for reduced in [false, true] {
        let case = format!("{out:?}, reduced {reduced}, dismissed {dismissed}");
        let mut phone = Phone::new(reduced);
        phone.focus();
        if dismissed {
            for inset in [300.0, 0.0] {
                phone.stepper.runtime_mut().set_keyboard_inset(inset);
                phone.frames(10);
            }
            assert!(phone.typing(), "{case}: putting the keyboard away blurred");
        }
        phone.leave(out);
        phone.arrive();
        phone.reopen();
        assert!(!phone.typing(), "{case}: the keyboard came back");
        assert_eq!(phone.shown(), DRAFT, "{case}");
        assert_eq!(phone.saved(TEAM).as_deref(), Some(DRAFT), "{case}");
        phone.focus();
    }
}

#[test]
fn a_chat_left_by_system_back_reopens_without_the_keyboard() {
    reopens_without_the_keyboard(Out::System, false);
}

#[test]
fn a_chat_left_by_a_gesture_reopens_without_the_keyboard() {
    reopens_without_the_keyboard(Out::Gesture, false);
}

#[test]
fn a_chat_left_after_dismissing_the_keyboard_reopens_without_it() {
    reopens_without_the_keyboard(Out::System, true);
}

#[test]
fn a_chat_left_by_its_header_reopens_without_the_keyboard() {
    reopens_without_the_keyboard(Out::Header, false);
}

#[test]
fn a_tap_handled_after_the_header_left_the_chat_does_not_focus_the_next_visit() {
    for reduced in [false, true] {
        let mut phone = Phone::new(reduced);
        let field = phone.stepper.runtime().find("draft").expect("field");
        phone.tap("back");
        phone.tap_at(field);
        phone.arrive();
        phone.reopen();
        assert!(!phone.typing(), "reduced {reduced}: the keyboard came up");
        assert_eq!(phone.shown(), DRAFT);
        phone.focus();
    }
}

#[test]
fn leaving_a_chat_saves_its_unfinished_word_once() {
    let finished = format!("{DRAFT}{WORD}");
    for reduced in [false, true] {
        for out in [Out::System, Out::Gesture, Out::Header] {
            let case = format!("{out:?}, reduced {reduced}");
            let mut phone = Phone::new(reduced);
            phone.compose();
            phone.leave(out);
            phone.arrive();
            assert_eq!(phone.saved(TEAM), Some(finished.clone()), "{case}");
            phone.reopen();
            assert_eq!(phone.shown(), finished, "{case}");
            assert_eq!(phone.saved(TEAM), Some(finished.clone()), "{case}");
            assert_eq!(phone.saved(DESK).as_deref(), Some(OTHER), "{case}");
            assert!(!phone.typing(), "{case}: the keyboard came back");
        }
    }
}

#[test]
fn leaving_during_an_upload_keeps_the_unfinished_word_and_drops_the_marker() {
    let finished = format!("{DRAFT}{WORD}");
    for reduced in [false, true] {
        let mut phone = Phone::new(reduced);
        // A staged file whose transfer never starts.
        phone.stepper.update(|s: &mut AppState, _: &mut Tx| {
            s.chat(|chat, _| {
                let channel = chat.reader.selected.clone().expect("channel");
                let target = Target::new(&chat.place.session, &channel);
                let end = i32::try_from(DRAFT.len()).expect("short");
                let staged =
                    (chat.composer).begin_upload(target, "notes.txt".into(), end, "text/plain");
                let (_, caret) = staged.expect("staged");
                let text = chat.composer.text(target).expect("draft").to_owned();
                chat.selection.anchor = caret;
                chat.selection.caret = caret;
                chat.restore = Some((text, chat.selection));
                Vec::new()
            });
        });
        phone.frames(10);
        let marked = format!("{DRAFT}[File 1]");
        assert_eq!(phone.shown(), marked);
        assert_eq!(phone.saved(TEAM), Some(marked));
        phone.compose();
        phone.leave(Out::System);
        phone.arrive();
        assert_eq!(phone.saved(TEAM), Some(finished.clone()));
        phone.reopen();
        assert_eq!(phone.shown(), finished);
        assert_eq!(phone.saved(TEAM), Some(finished.clone()));
        let chat = phone.stepper.state().model.chat.as_ref().expect("chat");
        assert_eq!(chat.draft().expect("draft").files().len(), 0);
    }
}

#[test]
fn choosing_another_channel_keeps_an_unfinished_word_in_its_own_draft() {
    let finished = format!("{DRAFT}{WORD}");
    for reduced in [false, true] {
        let mut phone = Phone::new(reduced);
        phone.compose();
        phone.tap(&format!("channel-{DESK}"));
        phone.frames(30);
        assert_eq!(phone.saved(TEAM), Some(finished.clone()));
        assert_eq!(phone.saved(DESK).as_deref(), Some(OTHER));
        assert_eq!(phone.shown(), OTHER);
        phone.tap(&format!("channel-{TEAM}"));
        phone.frames(30);
        assert_eq!(phone.shown(), finished);
        assert_eq!(phone.saved(TEAM), Some(finished.clone()));
        assert_eq!(phone.saved(DESK).as_deref(), Some(OTHER));
    }
}

#[test]
fn a_closed_channel_passes_neither_its_word_nor_focus_to_the_next() {
    for reduced in [false, true] {
        for composing in [false, true] {
            let case = format!("reduced {reduced}, composing {composing}");
            let mut phone = Phone::new(reduced);
            if composing {
                phone.compose();
            } else {
                phone.focus();
            }
            phone.close_channel();
            assert!(!phone.typing(), "{case}: the closed channel kept focus");
            assert_eq!(phone.shown(), "", "{case}");
            phone.tap(&format!("channel-{DESK}"));
            phone.frames(30);
            for visit in ["chosen", "reopened"] {
                assert!(!phone.typing(), "{case}, {visit}: focus crossed over");
                assert_eq!(phone.shown(), OTHER, "{case}, {visit}");
                assert_eq!(phone.saved(DESK).as_deref(), Some(OTHER), "{case}, {visit}");
                assert_eq!(phone.saved(TEAM), None, "{case}, {visit}");
                if visit == "chosen" {
                    phone.leave(Out::System);
                    phone.arrive();
                    phone.reopen();
                }
            }
        }
    }
}

#[test]
fn leaving_a_chat_ends_what_the_input_method_marked() {
    for reduced in [false, true] {
        let mut phone = Phone::new(reduced);
        phone.mark();
        phone.leave(Out::System);
        phone.arrive();
        phone.reopen();
        assert_eq!(phone.marked(), None, "reduced {reduced}: still marked");
        assert_eq!(phone.shown(), DRAFT);
        assert_eq!(phone.saved(TEAM).as_deref(), Some(DRAFT));
    }
}

#[test]
fn choosing_another_channel_ends_what_the_input_method_marked() {
    for reduced in [false, true] {
        let mut phone = Phone::new(reduced);
        phone.mark();
        phone.tap(&format!("channel-{DESK}"));
        phone.frames(30);
        assert_eq!(phone.shown(), OTHER);
        // The replacement was meant for #team's marked word.
        phone.stepper.update(|s: &mut AppState, _: &mut Tx| {
            let stale = RegionEdit::Replace(Box::new(rune::Ime::Commit("stale".into())));
            s.composer.ime(&rune::Ime::Region(stale));
        });
        assert_eq!(phone.shown(), OTHER, "reduced {reduced}: replaced");
        assert_eq!(phone.saved(TEAM).as_deref(), Some(DRAFT));
        assert_eq!(phone.saved(DESK).as_deref(), Some(OTHER));
    }
}

#[test]
fn a_closed_channel_ends_what_the_input_method_marked() {
    for reduced in [false, true] {
        let mut phone = Phone::new(reduced);
        phone.mark();
        phone.close_channel();
        assert_eq!(phone.marked(), None, "reduced {reduced}: still marked");
        assert_eq!((phone.shown(), phone.saved(TEAM)), ("", None));
    }
}

#[test]
fn what_keeps_the_draft_open_keeps_what_the_input_method_marked() {
    for reduced in [false, true] {
        let mut phone = Phone::new(reduced);
        phone.mark();
        for channel in [TEAM, "channel-gone"] {
            phone.stepper.update(move |s: &mut AppState, _: &mut Tx| {
                s.chat(|chat, generation| chat.choose(generation, channel));
            });
            phone.frames(10);
            assert_eq!(phone.marked(), Some(0..4), "{channel}");
        }
        hold_back(&mut phone.stepper, 0.4);
        back(&mut phone.stepper, BackGestureEvent::Cancelled);
        phone.frames(90);
        assert_eq!(phone.marked(), Some(0..4), "returned");
        for inset in [300.0, 0.0] {
            phone.stepper.runtime_mut().set_keyboard_inset(inset);
            phone.frames(10);
        }
        assert_eq!(phone.marked(), Some(0..4), "dismissed");
        assert_eq!(phone.saved(TEAM).as_deref(), Some(DRAFT));
    }
}

#[test]
fn what_keeps_the_draft_open_leaves_its_editor_alone() {
    for reduced in [false, true] {
        let mut phone = Phone::new(reduced);
        phone.compose();
        let unchanged = |phone: &mut Phone, case: &str| {
            assert!(phone.typing(), "{case}");
            let composer = &phone.stepper.state().composer;
            let preedit = composer.preedit().map(|(word, _)| word);
            assert_eq!((composer.text.as_str(), preedit), (DRAFT, Some(WORD)));
            assert_eq!(phone.saved(TEAM).as_deref(), Some(DRAFT), "{case}");
        };
        hold_back(&mut phone.stepper, 0.4);
        back(&mut phone.stepper, BackGestureEvent::Cancelled);
        phone.frames(90);
        assert_eq!(phone.stepper.state().model.page, Page::Chat);
        unchanged(&mut phone, "returned");
        for inset in [300.0, 0.0] {
            phone.stepper.runtime_mut().set_keyboard_inset(inset);
            phone.frames(10);
        }
        unchanged(&mut phone, "dismissed");
        // Choosing the same channel, or one that is no longer listed, keeps the draft.
        for channel in [TEAM, "channel-gone"] {
            phone.stepper.update(move |s: &mut AppState, _: &mut Tx| {
                s.chat(|chat, generation| chat.choose(generation, channel));
            });
            phone.frames(10);
            unchanged(&mut phone, channel);
        }
        phone.stepper.update(|s: &mut AppState, _: &mut Tx| {
            let watch = s.model.chat.as_ref().expect("chat").watching();
            s.handle(Event::Channel(watch, ChannelUpdate::Current));
        });
        phone.frames(10);
        unchanged(&mut phone, "backend update");
    }
}
