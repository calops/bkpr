//! The Chat composer's focus, soft keyboard and unfinished word when its chat or channel goes.

use super::*;
use crate::fixtures;
use crate::views::chat::lists::Side;
use bkpr_foreground_transport::{ChannelUpdate, MAX_POST_BYTES, PostOutcome};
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
        Self::on(PHONE, reduced)
    }

    fn on(size: (f32, f32), reduced: bool) -> Self {
        let mut stepper = scene("chat", size, false, glass(true));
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

    /// Lets the composer and the message above it come to rest.
    fn settle(&mut self) {
        self.frames(60);
    }

    /// A finger's tap at a point, handled at the next frame.
    fn tap_at(&mut self, (x, y): (f32, f32)) {
        self.clock += 5.0;
        let _input = input_time::scope(Some(Instant::now()));
        let runtime = self.stepper.runtime_mut();
        runtime.touch(1, TouchPhase::Started, x, y, self.clock);
        runtime.touch(1, TouchPhase::Ended, x, y, self.clock + 0.05);
    }

    fn tap(&mut self, key: &str) {
        let at = self.stepper.runtime().core().find_shown(key);
        self.tap_at(at.expect("a control in view"));
    }

    /// Switches channels through their list.
    fn choose(&mut self, channel: &str) {
        self.tap("channels");
        self.frames(40);
        self.tap(&format!("menu-{channel}"));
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
        self.mark_range(0..4);
    }

    fn mark_range(&mut self, range: Range<usize>) {
        self.focus();
        let expected = range.clone();
        self.stepper.update(move |s: &mut AppState, _: &mut Tx| {
            let seen = SeenText {
                revision: Some(s.composer.content_revision()),
                edits: Vec::new(),
            };
            let mark = RegionEdit::Mark { range, seen };
            s.composer.ime(&rune::Ime::Region(mark));
        });
        self.frames(1);
        assert_eq!(self.marked(), Some(expected));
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
fn an_upload_failure_ends_the_ime_mark_on_the_old_draft() {
    let mut phone = Phone::new(false);
    let mut upload = None;
    phone.stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.composer.set_selection(0, 0);
        s.draft_selected();
        let chat = s.model.chat.as_mut().expect("chat");
        let (request, _) = chat.begin_pick().expect("a picker");
        let file = FileHandle::from_bytes("notes.txt", b"notes".to_vec());
        s.model.apply(Event::AttachmentPicked {
            request,
            file: Ok(Some(UploadSource::File(file))),
        });
        // Taken here, so the transfer stays under way until this test ends it.
        let mut commands = s.model.take_commands();
        let Some(Command::Upload { at, request, .. }) = commands.pop() else {
            panic!("the picked file was not uploaded");
        };
        assert!(commands.is_empty());
        upload = Some((at, request));
        s.flush();
    });
    phone.frames(10);
    let prefix = "[File 1]";
    assert_eq!(phone.shown(), format!("{prefix}{DRAFT}"));
    phone.mark_range(prefix.len()..prefix.len() + 2);

    let (at, request) = upload.expect("an upload");
    phone.stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.handle(Event::Uploaded {
            at,
            request,
            result: Err(Fault::other("transfer failed")),
        });
    });
    phone.frames(2);
    assert!(phone.typing());
    assert_eq!(phone.shown(), DRAFT);
    assert_eq!(phone.marked(), None);

    // The IME sent this correction before learning that its marked range no longer exists.
    let replacement = RegionEdit::Replace(Box::new(rune::Ime::Commit("hi".into())));
    phone
        .stepper
        .runtime_mut()
        .ime(rune::Ime::Region(replacement));
    phone.frames(2);
    assert_eq!(phone.shown(), DRAFT);
    assert_eq!(phone.saved(TEAM).as_deref(), Some(DRAFT));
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
        phone.choose(DESK);
        phone.frames(30);
        assert_eq!(phone.saved(TEAM), Some(finished.clone()));
        assert_eq!(phone.saved(DESK).as_deref(), Some(OTHER));
        assert_eq!(phone.shown(), OTHER);
        phone.choose(TEAM);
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
            phone.choose(DESK);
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
        phone.choose(DESK);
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

/// A way to send the draft of the focused field.
#[derive(Clone, Copy, Debug)]
enum SendBy {
    /// Return on a hardware keyboard.
    Return,
    /// The action key of the soft keyboard.
    Action,
    /// A finger on the Send button.
    Touch,
    /// Return on the Send button, reached with Tab.
    Button,
}

const SENDS: [SendBy; 4] = [
    SendBy::Return,
    SendBy::Action,
    SendBy::Touch,
    SendBy::Button,
];

impl Phone {
    /// Records commands, so that a post waits for the receipt that [`Self::accept`] gives.
    fn recording() -> Self {
        let mut phone = Self::new(false);
        record(&mut phone.stepper);
        phone
    }

    fn send(&mut self, by: SendBy) {
        match by {
            SendBy::Return => press_key(&mut self.stepper, rune::Key::Enter),
            SendBy::Action => self.act(),
            SendBy::Touch => self.tap("post"),
            SendBy::Button => {
                tab_to(&mut self.stepper, "post");
                press_key(&mut self.stepper, rune::Key::Enter);
            }
        }
        self.settle();
    }

    /// Presses the soft keyboard's action key, which Android's host has end an open word first.
    fn act(&mut self) {
        let key = KeyboardEdit::Key(plain_key(rune::Key::Enter));
        self.keyboard(
            [KeyboardEdit::FinishComposingText, key],
            Some(Instant::now()),
        );
    }

    /// Queues what the soft keyboard sent the focused field at `arrived`, ahead of the next frame.
    fn keyboard(
        &mut self,
        edits: impl IntoIterator<Item = KeyboardEdit>,
        arrived: Option<Instant>,
    ) {
        let _input = input_time::scope(arrived);
        let core = self.stepper.runtime_mut().core_mut();
        let target = core.keyboard_target().expect("a field with a keyboard");
        for edit in edits {
            core.queue_keyboard_edit(target.clone(), edit);
        }
    }

    fn posts(&self) -> usize {
        let commands = recorded(&self.stepper).iter();
        commands.filter(|line| line.starts_with("post to ")).count()
    }

    fn sending(&self) -> bool {
        let chat = self.stepper.state().model.chat.as_ref();
        chat.is_some_and(|chat| chat.posting().is_some())
    }

    fn accept(&mut self) {
        self.stepper.update(|s: &mut AppState, _: &mut Tx| {
            let chat = s.model.chat.as_ref().expect("chat");
            let accepted = Event::Posted {
                remote: chat.place.remote.clone(),
                request: chat.posting().expect("a post under way"),
                outcome: PostOutcome::Accepted(Box::new(fixtures::messages().remove(0))),
            };
            s.handle(accepted);
        });
        self.frames(30);
        assert!(!self.sending());
    }
}

#[test]
fn a_sent_draft_leaves_the_keys_to_the_transcript() {
    let mut wrong = Vec::new();
    for by in SENDS {
        for accepted in [false, true] {
            for key in [rune::Key::Text(" ".into()), rune::Key::Enter] {
                let mut phone = Phone::recording();
                phone.focus();
                phone.send(by);
                assert!(phone.sending(), "{by:?}: nothing is being sent");
                if accepted {
                    phone.accept();
                }
                let focus = focused(&phone.stepper);
                press_key(&mut phone.stepper, key.clone());
                phone.frames(90);
                let page = phone.stepper.state().model.page;
                let seen = format!(
                    "{by:?}, accepted {accepted}: focus {focus:?}, then {key:?} shows {page:?}, {} posted",
                    phone.posts()
                );
                if focus.as_deref() != Some("transcript")
                    || page != Page::Chat
                    || phone.posts() != 1
                {
                    wrong.push(seen);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn what_sends_nothing_keeps_the_field_and_its_focus() {
    for by in SENDS {
        // The offline demo refuses every post at once.
        let mut phone = Phone::new(false);
        phone.focus();
        phone.send(by);
        let focus = focused(&phone.stepper);
        let pressed =
            matches!(by, SendBy::Touch | SendBy::Button) && focus.as_deref() == Some("post");
        assert!(
            pressed || focus.as_deref() == Some("draft"),
            "{by:?}: {focus:?}"
        );
        assert_eq!(phone.shown(), DRAFT, "{by:?}");
    }
    for by in [SendBy::Return, SendBy::Action] {
        let mut phone = Phone::recording();
        phone
            .stepper
            .update(|s: &mut AppState, _: &mut Tx| s.type_draft(""));
        phone.focus();
        phone.send(by);
        assert!(phone.typing(), "{by:?}: an empty draft lost the focus");
        assert_eq!(phone.posts(), 0, "{by:?}");

        // One post at a time: this draft waits while another channel's is being sent.
        let mut phone = Phone::recording();
        phone.focus();
        phone.send(by);
        phone.choose(DESK);
        phone.frames(30);
        phone.focus();
        phone.send(by);
        assert!(phone.typing(), "{by:?}: a waiting draft lost the focus");
        assert_eq!((phone.shown(), phone.posts()), (OTHER, 1), "{by:?}");
    }
}

/// The text frozen with the post under way, which is what its command carries.
fn sent(phone: &Phone) -> Option<String> {
    phone.sending().then(|| phone.saved(TEAM)).flatten()
}

#[test]
fn sending_takes_the_unfinished_word_along() {
    for by in [SendBy::Action, SendBy::Touch, SendBy::Button] {
        for draft in ["", DRAFT] {
            let mut phone = Phone::recording();
            phone
                .stepper
                .update(move |s: &mut AppState, _: &mut Tx| s.type_draft(draft));
            phone.compose();
            phone.send(by);
            let case = format!("{by:?} after {draft:?}");
            assert_eq!(sent(&phone), Some(format!("{draft}{WORD}")), "{case}");
            assert_eq!(phone.posts(), 1, "{case}");
            assert_eq!(focused(&phone.stepper).as_deref(), Some("transcript"));
        }
    }
}

#[test]
fn return_belongs_to_the_input_method_while_a_word_is_open() {
    let mut phone = Phone::recording();
    phone.compose();
    phone.send(SendBy::Return);
    let composer = &phone.stepper.state().composer;
    let word = composer.preedit().map(|(word, _)| word);
    assert_eq!((composer.text.as_str(), word), (DRAFT, Some(WORD)));
    assert!(phone.typing());
    assert_eq!(phone.posts(), 0);
}

impl Phone {
    /// A full draft in #team, with a word open in it that it is going to refuse.
    fn overfull() -> (Self, String) {
        let mut phone = Self::recording();
        let full = "a".repeat(MAX_POST_BYTES);
        let draft = full.clone();
        phone
            .stepper
            .update(move |s: &mut AppState, _: &mut Tx| s.type_draft(&draft));
        phone.compose();
        (phone, full)
    }

    /// Requires that the word was refused and that nothing was sent.
    fn refused(&self, left: &str, case: &str) {
        assert!(!self.sending() && self.posts() == 0, "{case}: sent");
        assert!(!self.hides_refusal(), "{case}: never shown");
        let reason = format!("Draft exceeds {MAX_POST_BYTES} UTF-8 bytes.");
        assert_eq!(self.note(), Some(reason), "{case}");
        assert!(self.shown() == left, "{case}: another draft");
        assert_ne!(focused(&self.stepper).as_deref(), Some("transcript"));
    }

    /// The message on the screen above the composer.
    fn note(&self) -> Option<String> {
        let shown = elements(&self.stepper);
        let note = |e: &&ElementInfo| e.key.as_deref() == Some("post-note") && !e.exiting;
        shown.iter().find(note).and_then(|e| e.text.clone())
    }

    fn hides_refusal(&self) -> bool {
        let chat = self.stepper.state().model.chat.as_ref();
        chat.expect("chat").unseen_refusal().is_some()
    }

    /// Requires that a new request sends exactly `text`.
    fn sends_when_asked_again(&mut self, text: &str, case: &str) {
        self.tap("post");
        self.settle();
        assert!(sent(self).as_deref() == Some(text), "{case}: asked again");
        assert_eq!(self.posts(), 1, "{case}");
    }
}

/// A word that the draft refuses isn't sent, and neither is the draft without it until someone who
/// has seen that asks for it.
#[test]
fn a_refused_last_word_stops_the_send_it_was_typed_for() {
    for by in [SendBy::Action, SendBy::Touch] {
        let (mut phone, full) = Phone::overfull();
        phone.send(by);
        let case = format!("{by:?}");
        phone.refused(&full, &case);
        phone.sends_when_asked_again(&full, &case);
    }
}

#[test]
fn every_send_queued_behind_a_refused_word_is_held() {
    let (mut phone, full) = Phone::overfull();
    phone.act();
    phone.act();
    phone.settle();
    phone.refused(&full, "two actions");
    phone.sends_when_asked_again(&full, "two actions");

    // An edit that fits in between does not show anyone what is left.
    let (mut phone, full) = Phone::overfull();
    let key = |key| KeyboardEdit::Key(plain_key(key));
    let edits = [
        KeyboardEdit::FinishComposingText,
        key(rune::Key::Backspace),
        key(rune::Key::Enter),
    ];
    phone.keyboard(edits, Some(Instant::now()));
    phone.settle();
    phone.refused(&full[1..], "an edit that fits");
    phone.sends_when_asked_again(&full[1..], "an edit that fits");
}

#[test]
fn tab_then_return_sends_only_a_draft_that_was_shown() {
    let (mut phone, full) = Phone::overfull();
    for key in [rune::Key::Tab, rune::Key::Tab, rune::Key::Enter] {
        key_from(&mut phone.stepper, key, Some(Instant::now()));
    }
    phone.settle();
    phone.refused(&full, "queued");
    assert_eq!(focused(&phone.stepper).as_deref(), Some("post"));

    let (mut phone, full) = Phone::overfull();
    tab_to(&mut phone.stepper, "post");
    phone.settle();
    phone.refused(&full, "shown");
    press_key(&mut phone.stepper, rune::Key::Enter);
    phone.settle();
    assert!(sent(&phone) == Some(full), "a new Return");
    assert_eq!(phone.posts(), 1);
}

/// Accessibility actions carry no time.
#[test]
fn a_send_of_unknown_time_waits_only_until_the_draft_was_shown() {
    let (mut phone, full) = Phone::overfull();
    let action = || {
        let key = KeyboardEdit::Key(plain_key(rune::Key::Enter));
        [KeyboardEdit::FinishComposingText, key]
    };
    phone.keyboard(action(), None);
    phone.settle();
    phone.refused(&full, "before");
    phone.keyboard(action(), None);
    phone.settle();
    assert!(sent(&phone) == Some(full), "after");
    assert_eq!(phone.posts(), 1);
}

#[test]
fn a_covered_draft_was_not_shown() {
    let (mut phone, _) = Phone::overfull();
    phone.keyboard([KeyboardEdit::FinishComposingText], Some(Instant::now()));
    phone
        .stepper
        .update(|s: &mut AppState, _: &mut Tx| s.show_list(Some(Side::Channels)));
    phone.settle();
    assert!(phone.hides_refusal(), "under the channel menu");
    phone
        .stepper
        .update(|s: &mut AppState, _: &mut Tx| s.show_list(None));
    phone.settle();
    assert!(!phone.hides_refusal(), "uncovered");
}

/// Nothing that happens before the refusal is on the screen takes its place there.
#[test]
fn another_notice_waits_until_a_refusal_was_shown() {
    const OTHER_NOTICE: &str = "Attachment picker failed: closed";
    let mut phone = Phone::recording();
    let full = "a".repeat(MAX_POST_BYTES);
    let (fits, over) = (full.clone(), format!("{full}b"));
    phone
        .stepper
        .update(move |s: &mut AppState, _: &mut Tx| s.type_draft(&fits));
    phone.focus();
    phone.stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.type_draft(&over);
        s.chat(|chat, _| {
            chat.notify(OTHER_NOTICE);
            Vec::new()
        });
    });
    phone.act();
    phone.settle();
    phone.refused(&full, "another notice");

    phone.focus();
    press_key(&mut phone.stepper, rune::Key::Backspace);
    phone.settle();
    assert_eq!(phone.note().as_deref(), Some(OTHER_NOTICE));
    press_key(&mut phone.stepper, rune::Key::Backspace);
    phone.settle();
    assert_eq!(phone.note(), None);
    let left = phone.shown().to_owned();
    phone.sends_when_asked_again(&left, "another notice");
}

/// Only a refusal that no frame has shown is still news on the next visit.
#[test]
fn leaving_the_chat_drops_every_message_but_an_unseen_refusal() {
    for seen in [true, false] {
        let mut phone = Phone::recording();
        phone.stepper.update(move |s: &mut AppState, _: &mut Tx| {
            s.type_draft(&"a".repeat(MAX_POST_BYTES + 1));
            s.chat(|chat, _| {
                chat.notify("Attachment picker failed: closed");
                if seen {
                    chat.showed_refusal();
                }
                chat.leave();
                Vec::new()
            });
            let chat = s.model.chat.as_ref().expect("chat");
            let left = chat.post_status();
            let refusal = format!("Draft exceeds {MAX_POST_BYTES} UTF-8 bytes.");
            assert_eq!(left, (!seen).then_some(refusal), "seen: {seen}");
        });
    }
}

/// The surfaces of the chat header that the footer reaches, which must be gone while the rest stay.
fn covered_header(shown: &[ElementInfo]) -> Vec<&'static str> {
    let footer = keyed(shown, "chat-footer").rect[1];
    let mut covered = Vec::new();
    for key in ["back", "breadcrumb", "channel-pill"] {
        let surface = keyed(shown, key);
        let under = footer < surface.rect[1] + surface.rect[3];
        let gone = (surface.opacity < 0.01, surface.inert);
        assert_eq!(gone, (under, under), "{key} with the footer at {footer}");
        if under {
            covered.push(key);
        }
    }
    covered
}

#[test]
fn the_header_goes_only_where_the_footer_covers_it() {
    const SIDEWAYS: (f32, f32) = (844.0, 390.0);
    for (room, covered) in [
        (SIDEWAYS.1, &[][..]),
        (100.0, &["back", "breadcrumb", "channel-pill"][..]),
    ] {
        let mut phone = Phone::on(SIDEWAYS, false);
        phone.focus();
        phone
            .stepper
            .runtime_mut()
            .set_keyboard_inset(SIDEWAYS.1 - room);
        phone.settle();
        assert_eq!(covered_header(&elements(&phone.stepper)), covered, "{room}");
        let tree = phone.stepper.runtime().accessibility_json().to_string();
        assert_eq!(tree.contains("Back to workspaces"), covered.is_empty());
        if !covered.is_empty() {
            let [x, y, width, height] = keyed(&elements(&phone.stepper), "back").rect;
            phone.tap_at((x + width / 2.0, y + height / 2.0));
            phone.settle();
            assert_eq!(phone.stepper.state().model.page, Page::Chat);
        }
        // Android's own Back always leaves.
        phone.leave(Out::System);
        phone.arrive();
    }
}

#[test]
fn a_refusal_in_a_short_window_leaves_the_draft_and_its_actions_in_reach() {
    const SIDEWAYS: (f32, f32) = (844.0, 390.0);
    /// What the soft keyboard leaves of the height.
    const ROOM: f32 = 160.0;
    const FILES: usize = 5;
    let mut phone = Phone::on(SIDEWAYS, false);
    record(&mut phone.stepper);
    phone.stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.type_draft(&"many words of a long draft ".repeat(30));
        s.chat(|chat, _| {
            let channel = chat.reader.selected.clone().expect("channel");
            let target = Target::new(&chat.place.session, &channel);
            for file in 0..FILES {
                let name = format!("notes-{file}.txt");
                let stored = fixtures::uploaded_file(&chat.place.session.session_id, &name);
                let text = chat.composer.text(target).expect("draft");
                let end = i32::try_from(text.len()).expect("short");
                let (id, caret) = (chat.composer)
                    .begin_upload(target, name, end, "text/plain")
                    .expect("staged");
                (chat.composer).finish_upload(target, id, Ok(stored));
                (chat.selection.anchor, chat.selection.caret) = (caret, caret);
            }
            let text = chat.composer.text(target).expect("draft").to_owned();
            chat.restore = Some((text, chat.selection));
            Vec::new()
        });
    });
    phone.frames(30);
    phone.focus();
    phone
        .stepper
        .runtime_mut()
        .set_keyboard_inset(SIDEWAYS.1 - ROOM);
    phone.frames(60);
    let draft = phone.shown().to_owned();
    // Backspace inside the last file's marker.
    let edits = [rune::Key::Left, rune::Key::Backspace];
    let edits = edits.map(|key| KeyboardEdit::Key(plain_key(key)));
    phone.keyboard(edits, Some(Instant::now()));
    phone.act();
    phone.frames(60);
    assert_eq!(phone.posts(), 0, "sent before the refusal was shown");
    assert_eq!(phone.shown(), draft);
    let note = phone.note().expect("the refusal");
    assert!(note.contains("attachment marker"), "{note}");
    assert!(!phone.hides_refusal(), "never shown");

    let shown = elements(&phone.stepper);
    let span = |key: &str| {
        let [_, top, _, height] = keyed(&shown, key).visible;
        assert!(
            top >= -0.5 && top + height <= ROOM + 0.5,
            "{key}: {top} + {height}"
        );
        (top, top + height)
    };
    let line = crate::fonts::sans_line;
    let (note, chips, text) = (span("post-note"), span("draft-chips"), span("draft"));
    assert!(note.1 - note.0 >= line(13.0) - 0.5, "refusal {note:?}");
    assert!(chips.1 - chips.0 >= 26.0, "chips {chips:?}");
    assert!(text.1 - text.0 >= line(15.0) - 0.5, "draft {text:?}");
    assert!(note.1 <= chips.0 + 0.5 && chips.1 <= text.0 + 0.5);
    for action in ["attach", "post"] {
        let (top, bottom) = span(action);
        assert!(bottom - top >= 43.5, "{action}: {top} to {bottom}");
    }

    // What the footer covers of the header goes. A tap beside the chips neither changes channel nor
    // leaves the chat, also where Back was.
    assert!(covered_header(&shown).contains(&"channel-pill"));
    let selected = |phone: &Phone| {
        let chat = phone.stepper.state().model.chat.as_ref().expect("chat");
        chat.reader
            .selected
            .as_ref()
            .map(|channel| channel.id.clone())
    };
    let channel = selected(&phone);
    let [left, _, across, _] = keyed(&shown, "draft-chips").rect;
    let back = keyed(&shown, "back").rect;
    let corner = (back[0] + back[2] / 2.0, chips.0 + 2.0);
    let beside = [0.1, 0.4, 0.7].map(|part| (left + across * part, (chips.0 + chips.1) / 2.0));
    for point in beside.into_iter().chain([corner]) {
        phone.tap_at(point);
        phone.frames(10);
        assert_eq!(selected(&phone), channel, "a tap at {point:?}");
        assert_eq!(phone.stepper.state().model.page, Page::Chat, "{point:?}");
    }

    // The chips past the first scroll into reach.
    let files = |phone: &Phone| {
        let chat = phone.stepper.state().model.chat.as_ref().expect("chat");
        let files = chat.draft().expect("draft").files();
        files.map(|file| file.key.clone()).collect::<Vec<_>>()
    };
    let last = files(&phone).pop().expect("files");
    let [x, y, width, height] = keyed(&shown, "draft-chips").rect;
    let runtime = phone.stepper.runtime_mut();
    runtime.wheel(x + width / 2.0, y + height / 2.0, -400.0);
    phone.frames(60);
    let remove = format!("remove-{last}");
    let reached = keyed(&elements(&phone.stepper), &remove).visible;
    assert!(reached[3] >= 25.5, "{reached:?}");
    phone.tap(&remove);
    phone.frames(60);
    assert_eq!(files(&phone).len(), FILES - 1);
    assert!(!files(&phone).contains(&last));

    // Without the keyboard, Back is clear of the composer again.
    phone.stepper.runtime_mut().set_keyboard_inset(0.0);
    phone.frames(60);
    let shown = elements(&phone.stepper);
    let [_, top, _, height] = keyed(&shown, "back").rect;
    assert!(top + height <= keyed(&shown, "chat-footer").rect[1]);
    covered_header(&shown);
    phone
        .stepper
        .runtime_mut()
        .set_keyboard_inset(SIDEWAYS.1 - ROOM);
    phone.frames(60);

    let left = phone.shown().to_owned();
    phone.sends_when_asked_again(&left, "short window");
}

#[test]
fn bare_glass_keeps_taps_from_what_it_covers() {
    const TOGGLE: &str = "attachments-2";
    for blurred in [true, false] {
        let mut stepper = scene("chat", PHONE, true, glass(blurred));
        tap(&mut stepper, TOGGLE);
        let mut phone = Phone {
            stepper,
            clock: 10.0,
        };
        phone.settle();
        let opened = |phone: &Phone| {
            let chat = phone.stepper.state().model.chat.as_ref().expect("chat");
            chat.expanded.contains(&2)
        };
        assert!(opened(&phone));
        phone.focus();

        // Raise the keyboard until the rim above the draft lies on the attachments' button.
        let mut inset = 0.0;
        let mut rim = (0.0, 0.0);
        let mut over = false;
        for _ in 0..6 {
            let shown = elements(&phone.stepper);
            let [x, y, width, height] = keyed(&shown, TOGGLE).rect;
            rim = (x + width / 2.0, keyed(&shown, "composer").rect[1] + 3.0);
            let apart = rim.1 - (y + height / 2.0);
            over = apart.abs() < height / 2.0 - 2.0;
            if over {
                break;
            }
            inset += apart;
            phone.stepper.runtime_mut().set_keyboard_inset(inset);
            phone.settle();
        }
        assert!(
            over,
            "blurred {blurred}: the composer never covered the button"
        );
        phone.tap_at(rim);
        phone.frames(10);
        assert!(opened(&phone), "blurred {blurred}: the tap went through");
        assert!(
            phone.typing(),
            "blurred {blurred}: the tap closed the keyboard"
        );
        let tree = phone.stepper.runtime().accessibility_json().to_string();
        assert!(
            !tree.contains("glass-shadow"),
            "a screen reader finds bare glass"
        );

        // Uncovered, the same button works.
        phone.stepper.runtime_mut().set_keyboard_inset(0.0);
        phone.settle();
        phone.tap(TOGGLE);
        phone.settle();
        assert!(!opened(&phone));
    }
}

#[test]
fn a_drag_from_bare_glass_scrolls_the_posts_behind_it() {
    let mut stepper = scene("chat-attachments", PHONE, true, glass(true));
    let start = offset(&stepper, "transcript");
    let [x, y, width, _] = keyed(&elements(&stepper), "composer").rect;
    let (x, y) = (x + width / 2.0, y + 3.0);
    let runtime = stepper.runtime_mut();
    runtime.touch(1, TouchPhase::Started, x, y, 1.0);
    for step in 1..=10 {
        let to = y + 4.0 * step as f32;
        runtime.touch(1, TouchPhase::Moved, x, to, 1.0 + 0.016 * f64::from(step));
    }
    runtime.touch(1, TouchPhase::Ended, x, y + 40.0, 1.2);
    stepper.step_frames(90).expect("settle");
    let after = offset(&stepper, "transcript");
    assert!(after < start - 10.0, "from {start} to {after}");
}
