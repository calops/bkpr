//! What a touch does in a chat, a consent request and the quota details.

use super::*;
use crate::chat::{Status, card_key};
use crate::consent::ClipboardAnswer;
use crate::views::chat::lists::Side;
use bkpr_foreground_transport::{AuthorIdentity, PostIntent};
use bkpr_mobile_core::chat_widgets;
use bkpr_protocol::channels::AttachmentId;
use bkpr_widget_client::{Input, Programs, Support, WIDGET_MIME, encode_colors};
use std::ops::RangeInclusive;

/// The desk chat showing exactly one post: the fixture report with `text`, whose first caption
/// `[Image 1]`, if any, names its screenshot.
fn post(text: &str) -> Stepper {
    captioned(text, crate::fixtures::SCREENSHOT)
}

/// Like [`post`], with a caption that names `attachment`.
fn captioned(text: &str, attachment: &str) -> Stepper {
    let mut stepper = scene("chat", PHONE, true, glass(false));
    record(&mut stepper);
    let mut message = crate::fixtures::messages().remove(1);
    message.attachment_spans.truncate(1);
    match text.find("[Image 1]") {
        Some(at) => {
            message.attachment_spans[0].start = at as u32;
            message.attachment_spans[0].end = (at + "[Image 1]".len()) as u32;
            message.attachment_spans[0].attachment_id = AttachmentId(attachment.into());
        }
        None => message.attachment_spans.clear(),
    }
    message.text = text.into();
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        let chat = s.model.chat.as_mut().expect("chat");
        chat.reader.history = Default::default();
        // The scene's own post already loaded the same picture.
        chat.reader.images.clear();
        let watch = chat.watching();
        let cursor = ChannelCursor {
            channel_id: chat.reader.selected.as_ref().expect("channel").id.clone(),
            sequence: message.sequence,
        };
        s.handle(Event::Channel(
            watch,
            ChannelUpdate::Snapshot(HistoryPage {
                messages: vec![message],
                next_before: None,
                next_after: None,
                cursor,
            }),
        ));
        s.handle(Event::Channel(watch, ChannelUpdate::Current));
    });
    stepper.step_frames(30).expect("settle");
    stepper
}

/// The box of the link written `words`, without the text around it.
fn link(stepper: &Stepper, words: &str) -> [f32; 4] {
    let shown = elements(stepper);
    let has = |element: &&ElementInfo| {
        !element.exiting && element.role == "link" && element.text.as_deref() == Some(words)
    };
    let found = shown.iter().find(has);
    found.unwrap_or_else(|| panic!("no link {words}")).rect
}

fn center([x, y, width, height]: [f32; 4]) -> (f32, f32) {
    (x + width / 2.0, y + height / 2.0)
}

fn press_at(stepper: &mut Stepper, at: (f32, f32)) {
    let _input = input_time::scope(Some(Instant::now()));
    let runtime = stepper.runtime_mut();
    runtime.pointer_down(at.0, at.1);
    runtime.pointer_up(at.0, at.1);
}

fn drag(stepper: &mut Stepper, from: (f32, f32), to: (f32, f32)) {
    let _input = input_time::scope(Some(Instant::now()));
    let runtime = stepper.runtime_mut();
    runtime.pointer_down(from.0, from.1);
    if from != to {
        runtime.pointer_move(to.0, to.1);
    }
    runtime.pointer_up(to.0, to.1);
    stepper.step_frames(2).expect("released");
}

/// The addresses opened by a click on the link written `words`.
fn opened(stepper: &mut Stepper, words: &str) -> Vec<String> {
    let at = center(link(stepper, words));
    drag(stepper, at, at);
    stepper.runtime_mut().take_url_requests()
}

#[test]
fn a_click_opens_web_links_wherever_they_are_written() {
    for (text, words, address) in [
        (
            "[site](https://example.test/prose)",
            "site",
            "https://example.test/prose",
        ),
        (
            "<https://example.test/auto>",
            "https://example.test/auto",
            "https://example.test/auto",
        ),
        (
            "| Name |\n| --- |\n| [table](https://example.test/table) |",
            "table",
            "https://example.test/table",
        ),
    ] {
        assert_eq!(opened(&mut post(text), words), [address], "{text}");
    }

    let mut stepper = post("[mail](mailto:someone@example.test)");
    assert!(opened(&mut stepper, "mail").is_empty());
    let toast = stepper.state().model.toast().map(|(_, message)| message);
    assert_eq!(toast, Some("Only http and https links open from chat."));
}

#[test]
fn selecting_over_a_link_or_pressing_behind_the_menu_opens_nothing() {
    let mut stepper = post("p [a rather long link](https://example.test/drag)");
    let words = "a rather long link";
    let [x, ..] = link(&stepper, words);
    let on_link = center(link(&stepper, words));
    // The same point opens the link when it is only clicked.
    assert_eq!(opened(&mut stepper, words), ["https://example.test/drag"]);

    drag(&mut stepper, (x - 4.0, on_link.1), on_link);
    assert!(stepper.runtime_mut().take_url_requests().is_empty());

    stepper.update(|s: &mut AppState, _: &mut Tx| s.show_list(Some(Side::Channels)));
    stepper.step_frames(60).expect("menu");
    drag(&mut stepper, on_link, on_link);
    assert!(stepper.runtime_mut().take_url_requests().is_empty());
}

#[test]
fn a_caption_shows_its_image_in_the_collapsed_card() {
    let mut stepper = post("[Image 1]");
    let card = card_key("message-2", crate::fixtures::SCREENSHOT);
    // A closed list stays mounted, but takes no input.
    let open = |stepper: &Stepper| !keyed(&elements(stepper), &card).disabled;
    assert!(!open(&stepper), "attachments start collapsed");
    let preview = format!("open image {}", crate::fixtures::SCREENSHOT);
    let previews = |stepper: &Stepper| {
        let log = recorded(stepper).iter();
        log.filter(|command| **command == preview).count()
    };
    assert_eq!(previews(&stepper), 0, "loaded while collapsed");
    assert!(opened(&mut stepper, "Image 1").is_empty());
    stepper.step_frames(60).expect("revealed");
    assert!(open(&stepper));
    assert_eq!(previews(&stepper), 1);
}

#[test]
fn a_caption_of_another_file_saves_it() {
    let mut stepper = captioned("[Image 1]", "attachment-log");
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.downloads = Some(crate::model::Downloads::default())
    });
    stepper.step_frames(2).expect("settle");
    assert!(opened(&mut stepper, "Image 1").is_empty());
    let save = "save attachment-log";
    assert!(recorded(&stepper).iter().any(|command| command == save));
}

/// Whether `part` is written anywhere on the page.
fn written(stepper: &Stepper, part: &str) -> bool {
    let shown = elements(stepper);
    let mut texts = shown.iter().filter_map(|element| element.text.as_deref());
    texts.any(|text| text.contains(part))
}

#[test]
fn a_save_that_cannot_happen_says_why_on_its_card() {
    // Without downloads of its own, the platform is asked for a file and may have no picker.
    let mut stepper = captioned("[Image 1]", "attachment-log");
    assert!(opened(&mut stepper, "Image 1").is_empty());
    stepper.runtime_mut().refuse_file_dialog("no file picker");
    stepper.step_frames(60).expect("refused");
    assert!(written(&stepper, "Could not save file: no file picker"));
    let saves = |command: &String| command.starts_with("save ");
    assert!(!recorded(&stepper).iter().any(saves), "downloaded anyway");

    let mut stepper = post("[Image 1]");
    let error = "Saving files is not available on this device.";
    let save = Rc::new(Cell::new(None));
    let started = save.clone();
    stepper.update(move |s: &mut AppState, _: &mut Tx| started.set(Some(start_save(s).0)));
    stepper.step_frames(2).expect("saving");
    let request = save.take().expect("a save");
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.handle(Event::Saved(request, Err(Fault::other(error))));
    });
    stepper.step_frames(60).expect("failed");
    assert!(written(&stepper, &format!("Could not save file: {error}")));
    assert!(!written(&stepper, "Downloading…"));
}

#[test]
fn shift_return_adds_a_line_that_the_composer_grows_by() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    record(&mut stepper);
    tap(&mut stepper, "draft");
    let height = |stepper: &Stepper| keyed(&elements(stepper), "composer").rect[3];
    let one = height(&stepper);
    for word in ["first", "second", "third"] {
        press_key(&mut stepper, rune::Key::Text(word.into()));
        if word != "third" {
            let _input = input_time::scope(Some(Instant::now()));
            stepper.runtime_mut().key(rune::KeyEvent {
                key: rune::Key::Enter,
                mods: rune::Mods {
                    shift: true,
                    ..Default::default()
                },
            });
        }
    }
    stepper.step_frames(30).expect("settle");
    assert_eq!(stepper.state().composer.text, "first\nsecond\nthird");
    assert!(height(&stepper) > one + 15.0);
}

#[test]
fn a_draft_file_floats_above_the_composer_until_it_is_removed() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    record(&mut stepper);
    let height = |stepper: &Stepper| keyed(&elements(stepper), "composer").rect[3];
    let empty = height(&stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.chat(|chat, _| {
            let (request, _cancel) = chat.begin_pick().expect("a picker");
            let file = FileHandle::from_bytes("notes.txt", b"notes".to_vec());
            chat.picked(request, Ok(Some(UploadSource::File(file))))
        });
    });
    stepper.step_frames(30).expect("staged");
    let file = |stepper: &Stepper| {
        let draft = stepper.state().model.chat.as_ref().expect("chat").draft();
        draft.and_then(|draft| draft.files().next().map(|file| file.key.clone()))
    };
    let key = file(&stepper).expect("a draft file");
    let shown = elements(&stepper);
    let chip = keyed(&shown, &format!("chip-{key}")).rect;
    assert!(chip[1] + chip[3] <= keyed(&shown, "composer").rect[1]);
    assert_eq!(height(&stepper), empty);

    // Its name is not a button, and nothing under it takes the press.
    let before = presented(stepper.state());
    drag(
        &mut stepper,
        (chip[0] + 12.0, chip[1] + 13.0),
        (chip[0] + 12.0, chip[1] + 13.0),
    );
    assert_eq!(presented(stepper.state()), before);
    assert_eq!(file(&stepper).as_ref(), Some(&key));

    tap(&mut stepper, &format!("remove-{key}"));
    stepper.step_frames(30).expect("removed");
    assert_eq!(file(&stepper), None);
}

#[test]
fn a_held_escape_answers_only_the_request_it_was_pressed_on() {
    let mut stepper = scene("pane", PHONE, true, glass(true));
    record(&mut stepper);
    let answers = |stepper: &Stepper| -> Vec<String> {
        let log = recorded(stepper).iter();
        log.filter(|command| command.starts_with("answer "))
            .cloned()
            .collect()
    };
    let shows = |stepper: &Stepper, id: &str| {
        let shown = stepper.state().model.prompt_id();
        matches!(shown, Some(PromptId::Clipboard { request, .. }) if request == id)
    };
    stepper.update(|s: &mut AppState, _: &mut Tx| clipboard(s, "a"));
    stepper.step_frames(60).expect("first");
    assert!(shows(&stepper, "a"));
    press_key(&mut stepper, rune::Key::Escape);
    let first = "answer clipboard request a false";
    assert_eq!(answers(&stepper), [first]);

    // An answered request stays shown until the pane reports how it ended.
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        let generation = s.model.pane.as_ref().expect("pane").generation;
        let finished = ClipboardAnswer::Finished(None);
        s.handle(Event::ClipboardAnswered(generation, finished));
        clipboard(s, "b");
    });
    stepper.step_frames(60).expect("second");
    assert!(shows(&stepper, "b"));
    {
        let _input = input_time::scope(Some(Instant::now()));
        stepper
            .runtime_mut()
            .repeat_key(plain_key(rune::Key::Escape));
    }
    stepper.step_frames(2).expect("held");
    assert!(shows(&stepper, "b"));
    assert_eq!(answers(&stepper), [first], "the held key answered");
    press_key(&mut stepper, rune::Key::Escape);
    let second = "answer clipboard request b false";
    assert_eq!(answers(&stepper), [first, second]);
}

#[test]
fn a_tap_beside_the_quota_details_closes_them_and_they_open_on_the_summary() {
    let mut stepper = scene("usage-details", PHONE, false, glass(false));
    let usage = |stepper: &Stepper| {
        let usage = &stepper.state().model.visit().expect("visit").usage;
        (usage.open, usage.sources)
    };
    stepper.update(|s: &mut AppState, _: &mut Tx| s.act(|model| model.toggle_usage_sources()));
    stepper.step_frames(30).expect("sources");
    assert_eq!(usage(&stepper), (Some(0), true));
    let beside = (5.0, PHONE.1 - 7.0);
    drag(&mut stepper, beside, beside);
    stepper.step_frames(60).expect("closed");
    assert_eq!(usage(&stepper).0, None);
    assert_eq!(stepper.state().model.page, crate::model::Page::Workspaces);
    tap(&mut stepper, "usage-tile-0");
    stepper.step_frames(60).expect("open");
    assert_eq!(usage(&stepper), (Some(0), false));
}

/// Quotas no longer watched are not shown as if they were current.
#[test]
fn cached_quota_bars_lose_their_colors() {
    let mut stepper = scene("workspaces", PHONE, true, glass(false));
    let palette = theme::Palette::with(true, glass(false));
    let bars = |stepper: &Stepper| {
        let shown = elements(stepper);
        let tile = format!("{}/", keyed(&shown, "usage-tile-0").path);
        let inside = (shown.iter()).filter(|element| element.path.starts_with(&tile));
        let bars = inside.filter(|element| element.rect[3] <= 6.0 && element.fill.a > 0.0);
        bars.map(|element| element.fill).collect::<Vec<_>>()
    };
    assert!(bars(&stepper).contains(&palette.green));
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.act(|model| model.set_foreground(false));
    });
    stepper.step_frames(30).expect("cached");
    let cached = bars(&stepper);
    assert!(cached.contains(&palette.muted));
    assert!(!cached.contains(&palette.green) && !cached.contains(&palette.amber));
}

/// Posts of the desk chat of a few lines each, with older ones before `older`.
fn numbered(sequences: RangeInclusive<u64>, older: Option<u64>) -> HistoryPage {
    let cursor = ChannelCursor {
        channel_id: ChannelId("channel-desk".into()),
        sequence: *sequences.end(),
    };
    let messages = sequences.map(|sequence| {
        let mut message = crate::fixtures::messages().remove(0);
        message.sequence = sequence;
        message.text = format!("Post {sequence}\n\nIts second paragraph.");
        message.presentation.id = Some(MessageId(format!("message-{sequence}")));
        message
    });
    HistoryPage {
        messages: messages.collect(),
        next_before: older,
        next_after: None,
        cursor,
    }
}

fn deliver(stepper: &mut Stepper, update: ChannelUpdate) {
    stepper.update(move |s: &mut AppState, tx: &mut Tx| {
        let watch = s.model.chat.as_ref().expect("chat").watching();
        s.receive(Event::Channel(watch, update), tx);
    });
}

fn receive(stepper: &mut Stepper, update: ChannelUpdate) {
    deliver(stepper, update);
    stepper.step_frames(30).expect("received");
}

/// The desk chat at the latest of the posts 20 to 40, with older ones to read.
fn chat_with_older_posts() -> Stepper {
    let mut stepper = scene("chat", PHONE, true, glass(false));
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.chat.as_mut().expect("chat").reader.history = Default::default();
    });
    let page = numbered(20..=40, Some(20));
    receive(&mut stepper, ChannelUpdate::Snapshot(page));
    receive(&mut stepper, ChannelUpdate::Current);
    stepper
}

fn delivery(sequence: u64, kind: ParticipantKind) -> HistoryPage {
    let mut page = numbered(sequence..=sequence, None);
    if kind == ParticipantKind::Agent {
        page.messages[0].author = "Fixture agent".into();
    }
    page.messages[0].presentation.author_identity = Some(AuthorIdentity {
        id: ParticipantId(format!("{kind:?}")),
        kind,
        harness: None,
        model: None,
    });
    page
}

fn received(stepper: &Stepper, sequence: u64) -> ElementInfo {
    let key = crate::chat::post_key(sequence);
    keyed(&elements(stepper), &key).clone()
}

#[test]
fn arrival_glides_to_the_moving_bottom_and_releases_when_the_reader_scrolls() {
    let mut stepper = chat_with_older_posts();
    let before = offset(&stepper, "transcript");
    deliver(
        &mut stepper,
        ChannelUpdate::Appended(delivery(41, ParticipantKind::Agent)),
    );
    stepper.step_frames(2).expect("first delivery");
    let after = offset(&stepper, "transcript");
    let first = received(&stepper, 41);
    assert!(first.opacity < 0.9, "{first:?}");
    assert!(after >= before && after < f64::from(stepper.state().chat_end) - 1.0);

    stepper.step_frames(4).expect("first glide");
    let mid = offset(&stepper, "transcript");
    assert!(mid > after);
    let alpha = received(&stepper, 41).opacity;
    deliver(
        &mut stepper,
        ChannelUpdate::Appended(delivery(42, ParticipantKind::Agent)),
    );
    stepper.step_frames(2).expect("next delivery");
    assert!(received(&stepper, 41).opacity >= alpha);
    assert!(offset(&stepper, "transcript") > mid);
    assert!(offset(&stepper, "transcript") < f64::from(stepper.state().chat_end) - 1.0);

    wheel(&mut stepper, 350.0);
    stepper.step_frames(45).expect("reader scrolls back");
    let reading = offset(&stepper, "transcript");
    assert!(reading < before);
    receive(
        &mut stepper,
        ChannelUpdate::Appended(delivery(43, ParticipantKind::Agent)),
    );
    assert!((offset(&stepper, "transcript") - reading).abs() < 1.0);
    assert_eq!(received(&stepper, 43).opacity, 1.0);
    stepper.step_frames(1).expect("idle");
    assert!(!stepper.runtime().animating());
    assert!(stepper.runtime().next_wake().is_none());
}

#[test]
fn a_large_arrival_glides_from_the_presented_offset_without_a_cut() {
    let mut stepper = chat_with_older_posts();
    let before = offset(&stepper, "transcript");
    deliver(
        &mut stepper,
        ChannelUpdate::Appended(numbered(41..=72, None)),
    );
    stepper.step_by(0.0).expect("burst lands in the transcript");
    let end = f64::from(stepper.state().chat_end);
    assert!(end - before > 2.0 * f64::from(PHONE.1));
    let first = offset(&stepper, "transcript");
    assert!(
        (first - before).abs() <= 1.0,
        "{before} -> {first} of {end}"
    );
    stepper.step_frames(1).expect("glide begins");
    assert!(offset(&stepper, "transcript") > first);
    stepper.step_frames(60).expect("glide lands");
    assert!((offset(&stepper, "transcript") - end).abs() <= 1.0);
    assert!(!stepper.runtime().animating());
}

#[test]
fn an_arrival_after_catch_up_lands_with_reduced_motion() {
    let mut stepper = chat_with_older_posts();
    deliver(&mut stepper, ChannelUpdate::Retrying);
    deliver(
        &mut stepper,
        ChannelUpdate::Appended(delivery(41, ParticipantKind::Agent)),
    );
    deliver(&mut stepper, ChannelUpdate::Current);
    stepper.step_frames(1).expect("caught up");
    assert_eq!(received(&stepper, 41).opacity, 1.0);
    assert!((offset(&stepper, "transcript") - f64::from(stepper.state().chat_end)).abs() < 1.0);
    stepper.runtime_mut().set_system_reduced_motion(true);
    stepper.step_frames(2).expect("reduce motion enabled");
    deliver(
        &mut stepper,
        ChannelUpdate::Appended(delivery(42, ParticipantKind::Agent)),
    );
    stepper.step_frames(1).expect("arrival");
    assert_eq!(received(&stepper, 42).opacity, 1.0);
    assert!((offset(&stepper, "transcript") - f64::from(stepper.state().chat_end)).abs() < 1.0);
}

#[test]
fn an_arrival_keeps_the_editor_and_its_unfinished_word_at_large_text() {
    let mut stepper = chat_with_older_posts();
    let at = stepper.runtime().find("draft").expect("draft editor");
    press_at(&mut stepper, at);
    stepper.step_frames(2).expect("focus");
    let runtime = stepper.runtime_mut();
    runtime.set_system_text_scale(1.6);
    runtime.set_keyboard_inset(290.0);
    runtime.ime(rune::Ime::Preedit("unfinished".into(), None, Vec::new()));
    stepper.step_frames(30).expect("editor settles");
    let before = keyed(&elements(&stepper), "draft").rect;
    assert!(stepper.state().composer.is_composing());

    receive(
        &mut stepper,
        ChannelUpdate::Appended(delivery(41, ParticipantKind::Agent)),
    );
    let shown = elements(&stepper);
    let editor = keyed(&shown, "draft");
    assert!(editor.focused && stepper.state().composer.is_composing());
    assert!(
        editor
            .rect
            .into_iter()
            .zip(before)
            .all(|(after, before)| (before - after).abs() < 0.5)
    );
    assert!((offset(&stepper, "transcript") - f64::from(stepper.state().chat_end)).abs() < 1.0);
}

#[test]
fn switching_channels_does_not_transfer_an_in_flight_arrival_to_cached_history() {
    let mut stepper = chat_with_older_posts();
    let choose = |stepper: &mut Stepper, channel| {
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            s.chat(|chat, generation| chat.choose(generation, channel));
        });
        stepper.step_frames(1).expect("channel switch");
    };
    choose(&mut stepper, "channel-team");
    let mut page = numbered(41..=41, None);
    page.messages[0].text = "Cached team post".into();
    page.messages[0].presentation.id = Some(MessageId("team-message-41".into()));
    receive(&mut stepper, ChannelUpdate::Snapshot(page));
    receive(&mut stepper, ChannelUpdate::Current);
    choose(&mut stepper, "channel-desk");
    receive(&mut stepper, ChannelUpdate::Current);
    deliver(
        &mut stepper,
        ChannelUpdate::Appended(delivery(41, ParticipantKind::Agent)),
    );
    stepper.step_frames(1).expect("desk arrival");
    assert!(received(&stepper, 41).opacity < 0.9);

    choose(&mut stepper, "channel-team");
    let cached = received(&stepper, 41);
    assert_eq!(cached.opacity, 1.0);
    assert!(elements(&stepper).iter().any(|e| {
        e.path.starts_with(&cached.path) && e.text.as_deref() == Some("Cached team post")
    }));
}

fn post_for_receipt(stepper: &mut Stepper, sequence: u64) -> Event {
    use bkpr_foreground_transport::PostOutcome;

    let message = delivery(sequence, ParticipantKind::User).messages.remove(0);
    let text = message.text.clone();
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.chat(|chat, _| {
            assert!(chat.edit(text, Default::default()));
            chat.send()
        });
    });
    stepper.step_frames(1).expect("post dispatched");
    let chat = stepper.state().model.chat.as_ref().expect("chat");
    Event::Posted {
        remote: chat.place.remote.clone(),
        request: chat.posting().expect("post attempt"),
        outcome: PostOutcome::Accepted(Box::new(message)),
    }
}

#[test]
fn a_local_receipt_and_watch_post_have_one_entrance_in_either_order() {
    for receipt_first in [true, false] {
        let mut stepper = chat_with_older_posts();
        let mut event = Some(post_for_receipt(&mut stepper, 41));
        let mut receipt = |stepper: &mut Stepper| {
            let event = event.take().expect("one receipt");
            stepper.update(move |s: &mut AppState, tx: &mut Tx| s.receive(event, tx));
        };
        let watch = |stepper: &mut Stepper| {
            deliver(
                stepper,
                ChannelUpdate::Appended(delivery(41, ParticipantKind::User)),
            );
        };
        if receipt_first {
            receipt(&mut stepper);
        } else {
            watch(&mut stepper);
        }
        stepper.step_frames(3).expect("first result");
        let alpha = received(&stepper, 41).opacity;
        assert!(alpha < 0.95, "{receipt_first}: {alpha}");
        if receipt_first {
            watch(&mut stepper);
        } else {
            receipt(&mut stepper);
        }
        stepper.step_frames(2).expect("second result");
        assert!(received(&stepper, 41).opacity >= alpha);
        stepper.step_frames(70).expect("settled");
        let shown = posts(&stepper);
        assert_eq!(
            shown
                .iter()
                .filter(|(key, _, _)| key == "message-41")
                .count(),
            1
        );
        assert_eq!(received(&stepper, 41).opacity, 1.0);
        assert!(stepper.state().composer.text.is_empty());
        assert!((offset(&stepper, "transcript") - f64::from(stepper.state().chat_end)).abs() < 1.0);
    }
}

/// Anyone may be called "Bkpr"; only the tag tells its own events apart.
#[test]
fn only_an_event_of_bkpr_is_marked_as_one() {
    let mut stepper = scene("chat", PHONE, true, glass(false));
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.chat.as_mut().expect("chat").reader.history = Default::default();
    });
    let mut page = numbered(20..=21, None);
    for message in &mut page.messages {
        message.author = "Bkpr".into();
        message.presentation.author_identity = Some(bkpr_foreground_transport::AuthorIdentity {
            id: ParticipantId(format!("author-{}", message.sequence)),
            kind: if message.sequence == 20 {
                ParticipantKind::System
            } else {
                ParticipantKind::Agent
            },
            harness: None,
            model: None,
        });
    }
    receive(&mut stepper, ChannelUpdate::Snapshot(page));
    let shown = elements(&stepper);
    let count = |post: &str, words: &str| {
        let inside = format!("{}/", keyed(&shown, post).path);
        let texts = shown.iter().filter(|element| {
            element.path.starts_with(&inside) && element.text.as_deref() == Some(words)
        });
        texts.count()
    };
    for (post, marks) in [("message-20", 1), ("message-21", 0)] {
        assert_eq!(count(post, "Bkpr"), 1, "author of {post}");
        assert_eq!(count(post, "Bkpr event"), marks, "{post}");
    }
}

#[test]
fn editorial_chat_groups_only_the_same_author_and_shows_verified_badges() {
    let mut stepper = scene("chat-editorial", PHONE, false, glass(false));
    let shown = elements(&stepper);
    let per_post = |sequence: u64| {
        let path = format!("{}/", keyed(&shown, &format!("message-{sequence}")).path);
        shown
            .iter()
            .filter(move |element| !element.exiting && element.path.starts_with(&path))
    };
    let with_key = |sequence, key| {
        per_post(sequence)
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap()
    };
    let (mark, body) = (with_key(2, "author-mark"), with_key(2, "block-0"));
    assert_eq!(mark.label.as_deref(), Some("Claude"));
    assert_eq!(
        with_key(2, "author-model").text.as_deref(),
        Some("Sonnet 4.6")
    );
    assert_eq!(with_key(4, "author-model").text.as_deref(), Some("gpt-5.4"));
    assert!(per_post(1).all(|e| e.key.as_deref() != Some("author-model")));
    assert!((mark.rect[0] - body.rect[0]).abs() < 0.5);
    assert!((with_key(3, "block-0").rect[0] - body.rect[0]).abs() < 0.5);
    assert!(per_post(3).all(|e| e.key.as_deref() != Some("author")));
    assert_eq!(with_key(4, "author-mark").label.as_deref(), Some("Codex"));
    assert_eq!(with_key(5, "author-mark").label.as_deref(), Some("Omp"));
    assert!(per_post(5).any(|e| e.text.as_deref() == Some("Coordinator")));
    assert!(with_key(1, "user-backing").fill.a > 0.0);
    assert!(per_post(2).all(|e| e.key.as_deref() != Some("user-backing")));

    // An older host can attest the participant but not its harness. The nickname neither grants
    // a role nor makes this post a continuation of the adjacent agent with the same label.
    let mut messages = crate::fixtures::editorial_messages();
    let previous_id = messages[1]
        .presentation
        .author_identity
        .as_ref()
        .unwrap()
        .id
        .clone();
    messages[2].presentation.author_identity = Some(bkpr_foreground_transport::AuthorIdentity {
        id: ParticipantId("different-mira".into()),
        kind: ParticipantKind::Agent,
        harness: None,
        model: None,
    });
    messages[4].author = "Mira (renamed)".into();
    messages[4]
        .presentation
        .author_identity
        .as_mut()
        .unwrap()
        .id = previous_id;
    messages[4].presentation.coordinator = false;
    messages[4].presentation.id = Some(MessageId("renamed-message".into()));
    messages[2].presentation.id = Some(MessageId("different-message".into()));
    stepper.update(|s: &mut AppState, _tx: &mut Tx| {
        s.model.chat.as_mut().expect("chat").reader.history = Default::default();
    });
    receive(
        &mut stepper,
        ChannelUpdate::Snapshot(HistoryPage {
            messages,
            next_before: None,
            next_after: None,
            cursor: ChannelCursor {
                channel_id: ChannelId("channel-desk".into()),
                sequence: 6,
            },
        }),
    );
    let shown = elements(&stepper);
    let under = |sequence: u64| {
        let path = format!("{}/", keyed(&shown, &format!("message-{sequence}")).path);
        shown
            .iter()
            .filter(move |element| !element.exiting && element.path.starts_with(&path))
    };
    assert!(under(3).any(|e| e.text.as_deref() == Some("Mira")));
    assert!(!under(3).any(|e| e.key.as_deref() == Some("author-mark")));
    assert!(!under(5).any(|e| e.text.as_deref() == Some("Coordinator")));
    let name_ink = |sequence| {
        under(sequence)
            .find(|e| e.key.as_deref() == Some("author"))
            .unwrap()
            .text_color
    };
    assert_eq!(name_ink(2), name_ink(5));
}

#[test]
fn a_model_change_gives_a_contiguous_post_its_own_author_header() {
    let mut stepper = scene("chat", PHONE, false, glass(false));
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.chat.as_mut().expect("chat").reader.history = Default::default();
    });
    let mut messages = crate::fixtures::editorial_messages();
    let newer_model = messages[3]
        .presentation
        .author_identity
        .as_ref()
        .unwrap()
        .model
        .clone();
    messages[2]
        .presentation
        .author_identity
        .as_mut()
        .unwrap()
        .model = newer_model;
    receive(
        &mut stepper,
        ChannelUpdate::Snapshot(HistoryPage {
            messages,
            next_before: None,
            next_after: None,
            cursor: ChannelCursor {
                channel_id: ChannelId("channel-desk".into()),
                sequence: 6,
            },
        }),
    );
    let shown = elements(&stepper);
    for (post, model) in [("message-2", "Sonnet 4.6"), ("message-3", "gpt-5.4")] {
        let path = format!("{}/", keyed(&shown, post).path);
        assert!(shown.iter().any(|e| {
            !e.exiting && e.path.starts_with(&path) && e.text.as_deref() == Some(model)
        }));
    }
}

#[test]
fn a_post_shows_what_surrounds_its_comments() {
    let mut message = crate::fixtures::editorial_messages().remove(1);
    message.text = [
        "Visible **before** <!-- hidden inline --> and [after](https://example.test).",
        "<!-- hidden block\n\n[hidden link](https://hidden.test) -->",
        "- first <!-- hidden item -->\n- second",
        "| Case | Result |\n| --- | --- |\n| <!-- hidden cell --> Retry | **Kept** |",
        "`<!-- shown code -->`",
        "```html\n<!-- shown fence -->\n```",
        "Visible end.",
    ]
    .join("\n\n");
    let mut stepper = chat_at_text_scale(390.0, 1.0, message);
    capture_frame(&mut stepper, "BKPR_RUNE_COMMENT_PROOF", "chat-comments");

    let shown = elements(&stepper);
    let painted: Vec<_> = (shown.iter())
        .filter(|element| !element.exiting && element.visible[2] > 0.0)
        .filter_map(|element| element.text.as_deref())
        .collect();
    for part in [
        "Visible before",
        "after",
        "first",
        "second",
        "Retry",
        "Kept",
        "<!-- shown code -->",
        "<!-- shown fence -->",
        "Visible end.",
    ] {
        assert!(
            painted.iter().any(|text| text.contains(part)),
            "{part}: {painted:?}"
        );
    }
    assert!(
        painted.iter().all(|text| !text.contains("hidden")),
        "{painted:?}"
    );
}

fn chat_at_text_scale(width: f32, scale: f32, message: MessageEntry) -> Stepper {
    let mut stepper = scene("chat", (width, 900.0), true, glass(false));
    record(&mut stepper);
    stepper.runtime_mut().set_system_text_scale(scale);
    stepper.update(|s, _| {
        s.model.chat.as_mut().unwrap().reader.history = Default::default();
    });
    let sequence = message.sequence;
    receive(
        &mut stepper,
        ChannelUpdate::Snapshot(HistoryPage {
            messages: vec![message],
            next_before: None,
            next_after: None,
            cursor: ChannelCursor {
                channel_id: ChannelId("channel-desk".into()),
                sequence,
            },
        }),
    );
    stepper
}

#[test]
fn a_long_chat_model_preserves_the_author_at_narrow_and_large_text_sizes() {
    let model = crate::fixtures::long_model_id();
    for scale in [1.0, 2.0] {
        let mut message = crate::fixtures::editorial_messages().remove(1);
        message.presentation.author_identity.as_mut().unwrap().model = Some(model.clone());
        let mut stepper = chat_at_text_scale(300.0, scale, message);

        let shown = elements(&stepper);
        let author = keyed(&shown, "author");
        let caption = keyed(&shown, "author-model");
        assert_eq!(author.text.as_deref(), Some("Mira"));
        assert!(author.visible[2] > 0.0 && !author.text_cut, "scale {scale}");
        assert_eq!(caption.text.as_deref(), Some(model.id.as_str()));
        assert!(
            caption.visible[2] > 0.0 && caption.text_cut,
            "scale {scale}"
        );
        assert!(caption.rect[0] > author.rect[0] + author.rect[2]);
        assert!(caption.rect[0] + caption.rect[2] <= 300.0);
        capture_frame(
            &mut stepper,
            "BKPR_RUNE_MODEL_PROOF",
            &format!("chat-{scale}x"),
        );
    }
}

#[test]
fn a_coordinator_header_wraps_badge_and_clock_when_the_model_needs_room() {
    const LONG_NAME: &str = "Sam (Release Coordination for the Mobile App)";
    let model = crate::fixtures::long_model_id();
    for (width, scale, name, wraps, proof) in [
        (286.0, 0.85, LONG_NAME, true, "chat-crossover-long"),
        (286.0, 0.85, "Sam", false, "chat-crossover-short"),
        (390.0, 1.0, "Sam", false, "chat-ordinary"),
        (440.0, 1.0, LONG_NAME, false, "chat-wide-long"),
    ] {
        let mut message = crate::fixtures::editorial_messages().remove(4);
        message.author = name.into();
        message.presentation.author_identity.as_mut().unwrap().model = Some(model.clone());
        let mut stepper = chat_at_text_scale(width, scale, message);

        let shown = elements(&stepper);
        let author = keyed(&shown, "author");
        let caption = keyed(&shown, "author-model");
        let badge = keyed(&shown, "coordinator");
        let clock = keyed(&shown, "time");
        assert_eq!(author.text.as_deref(), Some(name));
        assert!(author.visible[2] > 0.0);
        assert_eq!(caption.text.as_deref(), Some(model.id.as_str()));
        assert!(
            caption.text_cut && caption.visible[2] >= 40.0 * scale,
            "{proof}: {:?}",
            caption.visible
        );
        assert!(caption.rect[0] > author.rect[0] + author.rect[2], "{proof}");
        for accessory in [badge, clock] {
            assert!(accessory.visible[2] > 0.0 && accessory.rect[0] + accessory.rect[2] <= width);
            assert_eq!(
                accessory.rect[1] >= caption.rect[1] + caption.rect[3],
                wraps,
                "{proof}: {:?}",
                accessory.key
            );
        }
        capture_frame(&mut stepper, "BKPR_RUNE_MODEL_PROOF", proof);
    }
}

#[test]
fn editorial_chat_keeps_the_badge_and_clock_inside_a_narrow_large_text_post() {
    let mut stepper = scene("chat-editorial", (300.0, 900.0), true, glass(false));
    stepper.runtime_mut().set_system_text_scale(2.0);
    stepper.step_frames(30).expect("large text settles");
    let shown = elements(&stepper);
    let post = keyed(&shown, "message-5");
    let path = format!("{}/", post.path);
    let inside = |key| {
        shown
            .iter()
            .find(|e| !e.exiting && e.path.starts_with(&path) && e.key.as_deref() == Some(key))
            .unwrap()
    };
    let [x, _, w, _] = post.rect;
    for key in ["author", "author-model", "coordinator", "time"] {
        let [left, _, width, _] = inside(key).rect;
        assert!(
            width > 0.0 && left >= x && left + width <= x + w + 0.5,
            "{key}: {left} + {width} outside [{x}, {}]",
            x + w
        );
    }
    let time_style = inside("time").text_style.as_ref().unwrap();
    assert!(time_style.size >= 20.0);
}

#[test]
fn recipient_lines_render_with_exact_names_and_wrap_at_large_text() {
    let mut stepper = scene("chat-recipients", (300.0, 900.0), true, glass(false));
    stepper.runtime_mut().set_system_text_scale(2.0);
    stepper.step_frames(30).expect("large text settles");
    let shown = elements(&stepper);
    let recipients = |sequence: u64| {
        let path = format!("{}/", keyed(&shown, &format!("message-{sequence}")).path);
        shown.iter().find(|e| {
            !e.exiting && e.path.starts_with(&path) && e.key.as_deref() == Some("recipients")
        })
    };
    let addressed = recipients(1).expect("addressed event");
    assert_eq!(
        addressed.text.as_deref(),
        Some("Addressed: Mira (Build and Release), retired-5fd968f3")
    );
    let style = addressed.text_style.as_ref().unwrap();
    assert!(style.size >= 24.0 && addressed.rect[3] > style.size * 2.0);
    assert!((addressed.visible[3] - addressed.rect[3]).abs() < 1.0);
    assert_eq!(
        recipients(2).and_then(|e| e.text.as_deref()),
        Some("Addressed: @coordinator (Sam)")
    );
    assert!(recipients(3).is_none());
}

#[test]
fn the_post_being_read_stays_put_as_others_arrive() {
    let mut stepper = chat_with_older_posts();
    wheel(&mut stepper, 600.0);
    stepper.step_frames(60).expect("scrolled back");
    // The first post whose top is below the header.
    let (key, before, _) = (posts(&stepper).into_iter())
        .find(|(_, rect, _)| rect[1] > 110.0)
        .expect("a post on screen");
    let page = numbered(41..=41, None);
    receive(&mut stepper, ChannelUpdate::Appended(page));
    let after = keyed(&elements(&stepper), &key).rect;
    assert!(
        (after[1] - before[1]).abs() < 1.0,
        "{before:?} -> {after:?}"
    );

    older_posts_arrive(&mut stepper, 10.0);
}

/// Read the posts before `message-20` with the transcript `from_top` points down, and require that
/// post to stay where it is as they arrive.
fn older_posts_arrive(stepper: &mut Stepper, from_top: f64) {
    let travel = offset(stepper, "transcript") - from_top;
    wheel(stepper, travel as f32);
    stepper.step_frames(60).expect("near the top");
    assert!((offset(stepper, "transcript") - from_top).abs() < 1.0);
    let request = (stepper.state().model.chat.as_ref())
        .expect("chat")
        .history_reading();
    assert_ne!(request, 0, "asked for no older posts");
    let date = stepper
        .state()
        .model
        .chat
        .as_ref()
        .unwrap()
        .rows()
        .next()
        .unwrap()
        .timestamp
        .as_ref()
        .unwrap()
        .format("%b %-d")
        .to_string();
    assert!(
        elements(stepper).iter().any(|e| {
            !e.exiting && e.text.as_deref() == Some(date.as_str()) && e.visible[3] > 0.0
        }),
        "the oldest loaded day is undated while earlier posts are still available"
    );
    let top = |stepper: &Stepper| keyed(&elements(stepper), "message-20").rect[1];
    let before = top(stepper);
    stepper.update(move |s: &mut AppState, tx: &mut Tx| {
        s.receive(Event::History(request, Ok(numbered(10..=19, None))), tx);
    });
    stepper.step_frames(60).expect("older posts");
    let after = top(stepper);
    assert!((after - before).abs() < 1.0, "moved {before} -> {after}");
    let last = keyed(&elements(stepper), "message-19").rect;
    assert!(last[1] + last[3] <= after);
}

#[test]
fn older_posts_read_at_the_very_top_come_in_above_the_one_shown() {
    older_posts_arrive(&mut chat_with_older_posts(), 0.0);
}

/// The transcript starts under the status bar, but the post being read is below the header.
#[test]
fn older_posts_keep_the_one_shown_in_place_under_the_system_bars() {
    for from_top in [0.0, 10.0, 60.0] {
        let mut stepper = chat_with_older_posts();
        (stepper.runtime_mut()).set_safe_area([40.0, 0.0, 24.0, 0.0]);
        stepper.step_frames(30).expect("bars");
        older_posts_arrive(&mut stepper, from_top);
    }
}

#[test]
fn older_pages_preserve_the_visible_body_across_editorial_boundaries() {
    fn archive_page(
        sequences: RangeInclusive<u64>,
        older: Option<u64>,
        kind: ParticipantKind,
        intent: PostIntent,
    ) -> HistoryPage {
        let mut page = numbered(sequences, older);
        for message in &mut page.messages {
            message.author = "Archive author".to_owned();
            message.text = format!("Archive {}", message.sequence);
            message.attachments.clear();
            message.attachment_spans.clear();
            message.presentation.author_identity = Some(AuthorIdentity {
                id: ParticipantId("archive-author".into()),
                kind,
                harness: None,
                model: None,
            });
            message.presentation.intent = intent;
            message.presentation.posted_at_ms = Some(1_766_160_000_000 + message.sequence * 1_000);
        }
        page
    }

    fn body_y(stepper: &Stepper) -> f32 {
        elements(stepper)
            .into_iter()
            .find(|element| {
                !element.exiting
                    && element.text.as_deref() == Some("Archive 20")
                    && element.visible[3] > 0.0
            })
            .expect("visible retained message body")
            .rect[1]
    }

    for (kind, intent, from_top) in [
        (ParticipantKind::Agent, PostIntent::Report, 0.0),
        (ParticipantKind::Agent, PostIntent::Report, 10.0),
        (ParticipantKind::User, PostIntent::Note, 0.0),
        (ParticipantKind::Agent, PostIntent::Note, 0.0),
        (ParticipantKind::Agent, PostIntent::Note, 10.0),
    ] {
        let mut stepper = scene("chat", PHONE, false, glass(false));
        stepper.runtime_mut().set_safe_area([40.0, 0.0, 24.0, 0.0]);
        record(&mut stepper);
        stepper.update(|s: &mut AppState, _| {
            s.model.chat.as_mut().expect("chat").reader.history = Default::default();
        });
        receive(
            &mut stepper,
            ChannelUpdate::Snapshot(archive_page(20..=40, Some(20), kind, intent)),
        );
        receive(&mut stepper, ChannelUpdate::Current);
        let travel = offset(&stepper, "transcript") - from_top;
        wheel(&mut stepper, travel as f32);
        stepper.step_frames(60).expect("near the top");
        assert!((offset(&stepper, "transcript") - from_top).abs() < 1.0);
        let read = stepper
            .state()
            .model
            .chat
            .as_ref()
            .unwrap()
            .history_reading();
        assert_ne!(read, 0, "asked for no older posts");
        let before = body_y(&stepper);
        stepper.update(move |s: &mut AppState, tx: &mut Tx| {
            s.receive(
                Event::History(read, Ok(archive_page(10..=19, None, kind, intent))),
                tx,
            );
        });
        stepper.step_frames(60).expect("older posts");
        let after = body_y(&stepper);
        assert!(
            (before - after).abs() < 1.0,
            "{kind:?} {intent:?} at {from_top}: {before} -> {after}"
        );
        let shown = elements(&stepper);
        let post = keyed(&shown, "message-20");
        let path = format!("{}/", post.path);
        let has_author = shown
            .iter()
            .any(|e| !e.exiting && e.path.starts_with(&path) && e.key.as_deref() == Some("author"));
        assert_eq!(
            has_author,
            kind != ParticipantKind::Agent || intent != PostIntent::Note
        );
    }
}

/// Scroll the chat to its very top; returns the read of older posts this starts.
fn reading_older(stepper: &mut Stepper) -> u64 {
    let travel = offset(stepper, "transcript");
    wheel(stepper, travel as f32);
    stepper.step_frames(60).expect("at the top");
    let request = (stepper.state().model.chat.as_ref())
        .expect("chat")
        .history_reading();
    assert_ne!(request, 0, "asked for no older posts");
    request
}

#[test]
fn a_stale_page_at_the_very_top_changes_nothing() {
    let mut stepper = chat_with_older_posts();
    let request = reading_older(&mut stepper);
    let before = posts(&stepper);
    stepper.update(move |s: &mut AppState, tx: &mut Tx| {
        s.receive(Event::History(request - 1, Ok(numbered(10..=19, None))), tx);
    });
    stepper.step_frames(60).expect("stale page");
    assert_eq!(posts(&stepper), before);
}

#[test]
fn older_posts_never_undo_a_jump_to_the_latest() {
    // The page comes before the jump is drawn, or once the latest post is followed.
    for frames in [0, 60] {
        let mut stepper = chat_with_older_posts();
        let request = reading_older(&mut stepper);
        let jump = |s: &mut AppState| s.chat(|chat, _| chat.load_latest());
        if frames > 0 {
            stepper.update(move |s: &mut AppState, _: &mut Tx| jump(s));
            stepper.step_frames(frames).expect("jumped");
        }
        stepper.update(move |s: &mut AppState, tx: &mut Tx| {
            if frames == 0 {
                jump(s);
            }
            s.receive(Event::History(request, Ok(numbered(10..=19, None))), tx);
        });
        stepper.step_frames(60).expect("older posts");
        let chat = stepper.state().model.chat.as_ref().expect("chat");
        assert_eq!(chat.rows().next().map(|row| row.sequence), Some(10));
        let left = scroll_max(&stepper, "transcript") - offset(&stepper, "transcript");
        assert!(left.abs() < 1.0, "{left} from the latest after {frames}");
    }
}

#[test]
fn a_channel_opened_again_shows_its_own_posts_until_they_are_current() {
    let mut stepper = chat_with_older_posts();
    wheel(&mut stepper, 600.0);
    stepper.step_frames(60).expect("scrolled back");
    let place = posts(&stepper);
    let choose = |stepper: &mut Stepper, channel: &'static str| {
        stepper.update(move |s: &mut AppState, _: &mut Tx| {
            s.chat(|chat, generation| chat.choose(generation, channel));
        });
        stepper.step_frames(60).expect("channel");
    };
    let status = |stepper: &Stepper| stepper.state().model.chat.as_ref().expect("chat").status();
    let resyncing = Some(Status::Loading("Resyncing cached messages…"));
    // The same posts at the same place, first kept and then as the watch confirms them.
    let returned = |stepper: &mut Stepper, way: &str| {
        for current in [false, true] {
            if current {
                let page = numbered(20..=40, Some(20));
                receive(stepper, ChannelUpdate::Snapshot(page));
                receive(stepper, ChannelUpdate::Current);
            }
            let expected = if current { None } else { resyncing.clone() };
            assert_eq!(status(stepper), expected, "{way}");
            let shown = posts(stepper);
            assert_eq!(shown.len(), place.len(), "{way}");
            for (now, then) in shown.iter().zip(&place) {
                assert_eq!(now.0, then.0, "{way}");
                let moved = now.1[1] - then.1[1];
                assert!(moved.abs() < 1.0, "{way}: {} moved {moved}", now.0);
            }
        }
    };

    choose(&mut stepper, "channel-team");
    assert!(posts(&stepper).is_empty());
    assert_eq!(status(&stepper), Some(Status::Loading("Loading messages…")));
    let nothing = HistoryPage {
        messages: Vec::new(),
        ..numbered(1..=1, None)
    };
    receive(&mut stepper, ChannelUpdate::Snapshot(nothing));
    receive(&mut stepper, ChannelUpdate::Current);
    assert!(posts(&stepper).is_empty());
    assert_eq!(status(&stepper), None);

    choose(&mut stepper, "channel-desk");
    returned(&mut stepper, "channel");

    choose(&mut stepper, "channel-team");
    assert!(posts(&stepper).is_empty());
    assert_eq!(status(&stepper), resyncing);

    choose(&mut stepper, "channel-desk");
    returned(&mut stepper, "channel again");

    stepper.update(|s: &mut AppState, _: &mut Tx| assert!(s.back()));
    stepper.step_frames(90).expect("workspaces");
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.act(|model| model.open_chat("workspace-rune"));
    });
    stepper.step_frames(90).expect("chat");
    returned(&mut stepper, "page");

    // As the app does when it leaves the screen and its remote is back.
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.chat(|chat, _| {
            chat.pause();
            Vec::new()
        });
        s.chat(|chat, generation| chat.resume(generation));
    });
    stepper.step_frames(30).expect("resumed");
    returned(&mut stepper, "app");
}

#[test]
fn a_read_only_channel_takes_no_text_and_no_taps() {
    let mut stepper = scene("chat", PHONE, true, glass(true));
    record(&mut stepper);
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        let chat = s.model.chat.as_mut().expect("chat");
        chat.reader.selected.as_mut().expect("channel").can_post = false;
    });
    stepper.step_frames(30).expect("read-only");
    let written = stepper.state().composer.text.clone();
    let sent = recorded(&stepper).len();
    for control in ["draft", "attach", "post"] {
        tap(&mut stepper, control);
        stepper.step_frames(2).expect("tapped");
        press_key(&mut stepper, rune::Key::Text("a".into()));
        assert_ne!(focused(&stepper).as_deref(), Some("draft"), "{control}");
        assert_eq!(stepper.state().composer.text, written, "{control}");
        assert_eq!(recorded(&stepper).len(), sent, "{control}");
    }
}

const WIDGET: &str = "widget-message-2-0";
const INVITATION: &str = "Tap Run to open this widget.";

fn ready() -> Support {
    Support::Ready(Arc::new(Programs::new("/host".into(), None, None)))
}

fn widget_key() -> chat_widgets::Key {
    chat_widgets::Key {
        post: "message-2".into(),
        slot: 0,
    }
}

/// The desk chat showing exactly one post with a widget, where `support` is what was found.
fn widget(support: Support) -> Stepper {
    let mut stepper = post("nothing");
    show_widget(&mut stepper, support, "Pick a plan", 0);
    stepper
}

/// A second widget in the same post.
fn second_key() -> chat_widgets::Key {
    chat_widgets::Key {
        slot: 1,
        ..widget_key()
    }
}

/// Show a widget described as `label` in the latest post, after `before` other ones.
fn show_widget(stepper: &mut Stepper, support: Support, label: &str, before: u64) {
    show_post(
        stepper,
        support,
        format!("![{label}](attachment:card)"),
        before,
    );
}

/// Show `text`, which places the attached widget, in the latest post after `before` other ones.
fn show_post(stepper: &mut Stepper, support: Support, text: String, before: u64) {
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        s.model.widget_support = support;
        let mut message = crate::fixtures::messages().remove(1);
        message.sequence = 100;
        message.text = text;
        message.attachment_spans.clear();
        message.attachments = vec![crate::fixtures::attachment(
            "card",
            "card.psychoscript",
            WIDGET_MIME,
            9,
        )];
        let chat = s.model.chat.as_ref().expect("chat");
        let cursor = ChannelCursor {
            channel_id: chat.reader.selected.as_ref().expect("channel").id.clone(),
            sequence: message.sequence,
        };
        let mut messages = numbered(10..=9 + before, None).messages;
        messages.push(message);
        let page = HistoryPage {
            messages,
            next_before: None,
            next_after: None,
            cursor,
        };
        let watch = chat.watching();
        s.model.chat.as_mut().expect("chat").reader.history = Default::default();
        s.handle(Event::Channel(watch, ChannelUpdate::Snapshot(page)));
        s.handle(Event::Channel(watch, ChannelUpdate::Current));
        s.backend = Backend::Recorded(Vec::new());
    });
    stepper.step_frames(30).expect("settle");
}

fn says(stepper: &Stepper, words: &str) -> bool {
    let shown = elements(stepper);
    shown
        .iter()
        .any(|element| !element.exiting && element.text.as_deref() == Some(words))
}

#[test]
fn a_device_that_cannot_run_widgets_shows_their_description_and_file_but_reads_nothing() {
    for (support, note) in [
        (Support::Unknown, "Widget"),
        (Support::Off, "Widget off (set BKPR_WIDGETS=1)"),
        (Support::Missing, "Widget: can't run on this device"),
    ] {
        let mut stepper = widget(support);
        assert!(says(&stepper, "Pick a plan"), "{note}");
        assert!(says(&stepper, note), "{note}");
        let run = format!("run-{WIDGET}");
        assert!(stepper.runtime_mut().find(&run).is_none(), "{note}");
        // Its file is still among the post's attachments.
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            s.chat(|chat, _| chat.toggle_attachments(100));
        });
        stepper.step_frames(30).expect("open");
        keyed(&elements(&stepper), "save-message-2-card");
        assert!(recorded(&stepper).is_empty(), "{note}");
    }
}

#[test]
fn only_a_press_of_run_reads_the_script() {
    let programs = Programs::new("/host".into(), None, None);
    let mut stepper = widget(Support::Ready(Arc::new(programs)));
    assert!(says(&stepper, INVITATION));
    assert!(recorded(&stepper).is_empty());
    let run = target(&mut stepper, Some(&format!("run-{WIDGET}")));
    drag(&mut stepper, run, run);
    stepper.step_frames(30).expect("started");
    assert_eq!(recorded(&stepper), ["read script card"]);
    assert!(says(&stepper, "Starting…"));

    let stop = button(&stepper, "stop");
    let stop = target(&mut stepper, Some(&stop));
    drag(&mut stepper, stop, stop);
    stepper.step_frames(30).expect("stopped");
    let state = stepper.state();
    let chat = state.model.chat.as_ref().expect("chat");
    let key = chat_widgets::Key {
        post: "message-2".into(),
        slot: 0,
    };
    assert_eq!(chat.widgets.run(&key), None);
}

#[test]
fn back_leaves_a_full_screen_widget_before_the_chat() {
    let programs = Support::Ready(Arc::new(Programs::new("/host".into(), None, None)));
    let mut stepper = widget(programs.clone());
    (stepper.runtime_mut()).set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        let key = chat_widgets::Key {
            post: "message-2".into(),
            slot: 0,
        };
        // Only the state of a running widget: nothing here starts a process.
        s.model.with_chat(|chat, _| {
            chat.run_widget(key.clone(), &programs);
            let run = chat.widgets.run(&key).expect("started");
            chat.widgets.loaded(run, Ok("x".into()));
            chat.widgets.take_loaded();
            chat.widgets.maximize(run);
            Vec::new()
        });
    });
    stepper.step_frames(30).expect("full screen");
    keyed(&elements(&stepper), "widget-screen");
    let device = Papered::attach(&mut stepper);
    assert_eq!(
        device.papers(),
        [BarPaper::default(); 2],
        "paper over the widget"
    );
    assert_eq!(stepper.state().back_layer(), Some(BackLayer::Widget));
    hold_back(&mut stepper, 0.45);
    assert!(
        device
            .papers()
            .into_iter()
            .all(|paper| (1..255).contains(&paper_alpha(paper)))
    );
    back(&mut stepper, BackGestureEvent::Cancelled);
    stepper.step_frames(30).expect("widget restored");
    assert_eq!(device.papers(), [BarPaper::default(); 2]);
    stepper.update(|s: &mut AppState, _: &mut Tx| assert!(s.back()));
    stepper.step_frames(60).expect("back");
    let state = stepper.state();
    assert_eq!(state.model.page, Page::Chat);
    assert_eq!(state.back_layer(), Some(BackLayer::Page));
    assert!(
        device
            .papers()
            .into_iter()
            .all(|paper| paper_alpha(paper) == 255)
    );
}

/// The element `key` inside the widget.
fn part(stepper: &Stepper, key: &str) -> ElementInfo {
    let mut shown = elements(stepper).into_iter();
    shown
        .find(|element| {
            !element.exiting && element.key.as_deref() == Some(key) && element.path.contains(WIDGET)
        })
        .unwrap_or_else(|| panic!("no {key} in the widget"))
}

/// The key of the button `run`, `stop` or `maximize` of the widget, whose last two are their run's.
fn button(stepper: &Stepper, name: &str) -> String {
    let own = format!("{name}-{WIDGET}");
    let shown = elements(stepper).into_iter();
    let mut keys = shown
        .filter(|element| !element.exiting)
        .filter_map(|element| element.key);
    keys.find(|key| {
        (key.strip_prefix(&own)).is_some_and(|run| run.is_empty() || run.starts_with('-'))
    })
    .unwrap_or_else(|| panic!("no {name}"))
}

/// The widget's card, and its button `run`, `stop` or `maximize`.
fn card_of(stepper: &Stepper, name: &str) -> ([f32; 4], [f32; 4]) {
    let shown = elements(stepper);
    let button = keyed(&shown, &button(stepper, name));
    let card = (shown.iter())
        .filter(|element| button.path.starts_with(&format!("{}/", element.path)))
        .find(|element| {
            (element.key.as_deref()).is_some_and(|key| key.starts_with("widget-message-2-0"))
        })
        .expect("a card");
    (card.rect, button.rect)
}

fn within(outer: [f32; 4], inner: [f32; 4]) -> bool {
    inner[0] >= outer[0] - 0.5
        && inner[1] >= outer[1] - 0.5
        && inner[0] + inner[2] <= outer[0] + outer[2] + 0.5
        && inner[1] + inner[3] <= outer[1] + outer[3] + 0.5
}

#[test]
fn a_widget_card_keeps_its_words_and_button_inside_at_any_width() {
    let long = "Weekly inverter availability by block, with outages and curtailment, \
                Supercalifragilisticexpialidocious and much more besides";
    for (width, type_scale, dark, below) in [
        (390.0, 1.0, true, false),
        (320.0, 1.0, false, false),
        (230.0, 1.0, true, true),
        (390.0, 2.0, false, true),
        (250.0, 2.0, true, true),
    ] {
        let mut stepper = scene("chat", (width, 844.0), dark, glass(false));
        stepper.runtime_mut().set_system_text_scale(type_scale);
        for label in ["Plan", long] {
            show_widget(&mut stepper, ready(), label, 0);
            let (card, run) = card_of(&stepper, "run");
            assert!(
                card[3] >= 64.0 && run[3] >= 6.0 + 38.0 * type_scale - 0.5,
                "{width}: {card:?} {run:?}"
            );
            for key in ["mark", "words", "label", "note", "actions"] {
                let rect = part(&stepper, key).rect;
                assert!(within(card, rect), "{width}: {key} {rect:?} in {card:?}");
            }
            assert!(within(card, run), "{width}: {run:?} in {card:?}");
            let line = part(&stepper, "note").rect[3];
            assert!(line >= 13.0 * type_scale, "{width}: {line}");
            let words = part(&stepper, "words").rect;
            assert_eq!(run[1] >= words[1] + words[3], below, "{width}: {label}");
            if !below {
                assert!(run[0] >= words[0] + words[2], "{width}: {label}");
            }
            assert!(
                says(&stepper, label) && says(&stepper, INVITATION),
                "{width}"
            );
        }
    }
}

#[test]
fn only_the_run_button_of_a_card_starts_the_widget() {
    let mut stepper = widget(ready());
    let places = ["mark", "label", "note"].map(|key| center(part(&stepper, key).rect));
    for at in places {
        drag(&mut stepper, at, at);
    }
    let (card, run) = card_of(&stepper, "run");
    let edge = (run[0] + run[2] / 2.0, card[1] + 3.0);
    drag(&mut stepper, edge, edge);
    stepper.step_frames(30).expect("pressed");
    assert!(recorded(&stepper).is_empty());
}

#[test]
fn a_card_says_why_its_widget_ended_or_cannot_start() {
    let mut stepper = widget(ready());
    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.with_chat(|chat, _| {
            chat.run_widget(widget_key(), &ready());
            let run = chat.widgets.run(&widget_key()).expect("started");
            chat.widgets.failed(run, "it ran out of time");
            Vec::new()
        });
    });
    stepper.step_frames(30).expect("failed");
    assert!(says(&stepper, "Widget stopped: it ran out of time"));
    card_of(&stepper, "run");

    stepper.update(|s: &mut AppState, _: &mut Tx| {
        s.model.with_chat(|chat, _| {
            let posted = chat.rows().next().expect("post").attachments[0]
                .posted
                .clone();
            for slot in 1..=chat_widgets::MAX_RUNNING as i32 {
                let other = chat_widgets::Key {
                    slot,
                    ..widget_key()
                };
                chat.widgets.start(other, &posted, &ready()).expect("room");
            }
            Vec::new()
        });
    });
    stepper.step_frames(30).expect("full");
    let run = format!("run-{WIDGET}");
    assert!(stepper.runtime_mut().find(&run).is_none());
    part(&stepper, "mark");
}

/// Press Run of `key`, whose script then runs without a process.
fn run_widget(stepper: &mut Stepper, key: chat_widgets::Key) {
    let run = format!("run-{}", crate::widgets::element_key(&key));
    let run = target(stepper, Some(&run));
    drag(stepper, run, run);
    stepper.step_frames(30).expect("started");
    loads(stepper, key);
}

/// The script of the widget at `key` was read, and runs without a process.
fn loads(stepper: &mut Stepper, key: chat_widgets::Key) {
    loaded(stepper, key);
    stepper.step_frames(5).expect("running");
}

/// Like [`loads`], but no frame shows it yet.
fn loaded(stepper: &mut Stepper, key: chat_widgets::Key) {
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        let started = &mut s.model.chat.as_mut().expect("chat").widgets;
        let run = started.run(&key).expect("started");
        started.loaded(run, Ok("x".into()));
        started.take_loaded();
        s.widgets.run_unanswered(run, key);
        s.present_widgets();
    });
}

/// Press Run on the latest of several posts, do `meanwhile`, let the widget draw `pixels`, and
/// return the stepper with where the transcript was just before that.
fn drawn_after(meanwhile: impl FnOnce(&mut Stepper), pixels: (u32, u32)) -> (Stepper, f64) {
    let mut stepper = post("nothing");
    show_widget(&mut stepper, ready(), "Pick a plan", 12);
    run_widget(&mut stepper, widget_key());
    meanwhile(&mut stepper);
    stepper.step_frames(60).expect("meanwhile");
    let before = offset(&stepper, "transcript");
    draws(&mut stepper, widget_key(), pixels);
    stepper.step_frames(60).expect("drawn");
    (stepper, before)
}

/// The running widget at `key` draws `pixels`, which no frame shows yet.
fn draws(stepper: &mut Stepper, key: chat_widgets::Key, pixels: (u32, u32)) {
    stepper.update(move |s: &mut AppState, tx: &mut Tx| {
        let run = (s.model.chat.as_ref().expect("chat").widgets).run(&key);
        s.widgets.draw(run.expect("running"), pixels);
        s.widgets_ready(tx);
    });
}

/// Where the header ends and the composer begins.
fn room(stepper: &Stepper) -> (f32, f32) {
    let shown = elements(stepper);
    let rail = keyed(&shown, "channels").rect;
    let footer = PHONE.1 - 12.0 - stepper.state().chat_footer;
    (rail[1] + rail[3], footer)
}

/// Top and bottom of the running widget's card.
fn extent(stepper: &Stepper) -> (f32, f32) {
    let (widget, _) = card_of(stepper, "stop");
    (widget[1], widget[1] + widget[3])
}

/// Where the transcript and the running widget's card are, and what still moves them.
fn trace(stepper: &Stepper) -> String {
    let chat = stepper.state().model.chat.as_ref().expect("chat");
    let fit = chat.arriving.as_ref().map(|arriving| arriving.fit);
    let (at, card) = (offset(stepper, "transcript"), extent(stepper));
    format!("{at} {card:?} {fit:?}")
}

/// Later posts arrive, so the running widget has room to be anywhere.
fn posts_below(stepper: &mut Stepper) {
    receive(stepper, ChannelUpdate::Appended(numbered(101..=112, None)));
}

#[test]
fn a_widget_that_was_just_run_comes_into_view_once_with_its_whole_card() {
    let (mut stepper, before) = drawn_after(|_| {}, (354, 300));
    let (top, bottom) = room(&stepper);
    let (first, last) = extent(&stepper);
    assert!(last <= bottom + 1.0, "{last} behind {bottom}");
    assert!(first >= top, "{first} behind {top}");
    let at = offset(&stepper, "transcript");
    assert!(at > before, "{before} -> {at}");
    // It is still at the end, so no jump circle covers the widget.
    let end = stepper.state().chat_end;
    assert!((at - f64::from(end)).abs() < 1.0, "{at} is not at {end}");
    assert_eq!(shown(&stepper), None);

    // Neither a later size nor a new post moves it again.
    draws(&mut stepper, widget_key(), (354, 420));
    stepper.step_frames(60).expect("grown");
    assert!((offset(&stepper, "transcript") - at).abs() < 1.0);
    assert_eq!(shown(&stepper), Some(1.0));
    receive(
        &mut stepper,
        ChannelUpdate::Appended(numbered(101..=101, None)),
    );
    assert!((offset(&stepper, "transcript") - at).abs() < 1.0);
}

#[test]
fn a_widget_that_was_just_run_opens_clear_of_the_system_bars() {
    for later in [false, true] {
        let mut stepper = post("nothing");
        (stepper.runtime_mut()).set_safe_area([STATUS_BAR, 0.0, NAVIGATION_BAR, 0.0]);
        show_widget(&mut stepper, ready(), "Pick a plan", 12);
        run_widget(&mut stepper, widget_key());
        if later {
            posts_below(&mut stepper);
        }
        stepper.step_frames(60).expect("running");
        draws(&mut stepper, widget_key(), (354, 300));
        stepper.step_frames(60).expect("open");
        let (top, composer) = room(&stepper);
        let (first, last) = extent(&stepper);
        assert!(first >= top, "{later}: {first} behind {top}");
        let bottom = composer - NAVIGATION_BAR;
        assert!(last <= bottom + 1.0, "{later}: {last} behind {bottom}");
    }
}

#[test]
fn posts_after_run_leave_the_reader_at_the_widget() {
    let mut stepper = post("nothing");
    // At this size the card loses a line once it runs.
    stepper.runtime_mut().set_system_text_scale(1.3);
    show_widget(&mut stepper, ready(), "Pick a plan", 12);
    let idle = height(&stepper);
    run_widget(&mut stepper, widget_key());
    let card = extent(&stepper);
    assert!(card.1 - card.0 < idle - 1.0, "{idle} {card:?}");
    posts_below(&mut stepper);
    stepper.step_frames(60).expect("posts");
    let after = extent(&stepper);
    assert!((after.0 - card.0).abs() < 1.0, "{card:?} {after:?}");
}

#[test]
fn growth_while_a_widget_comes_into_view_does_not_move_its_end() {
    let (still, _) = drawn_after(posts_below, (354, 300));
    let end = offset(&still, "transcript");
    // How many frames after its first drawing it grows: before, during and after the scroll.
    for frames in [1, 2, 3, 5, 10, 40] {
        let (mut stepper, before) = {
            let mut stepper = post("nothing");
            show_widget(&mut stepper, ready(), "Pick a plan", 12);
            run_widget(&mut stepper, widget_key());
            posts_below(&mut stepper);
            stepper.step_frames(60).expect("posts");
            let before = offset(&stepper, "transcript");
            (stepper, before)
        };
        draws(&mut stepper, widget_key(), (354, 300));
        stepper.step_frames(frames).expect("first drawing");
        let mut trail = vec![trace(&stepper)];
        draws(&mut stepper, widget_key(), (354, 420));
        let mut last = offset(&stepper, "transcript");
        for _ in 0..60 {
            stepper.step_frames(1).expect("grown");
            let now = offset(&stepper, "transcript");
            trail.push(trace(&stepper));
            assert!(
                now >= last - 0.5,
                "{frames}: back from {last} to {now}\n{trail:#?}"
            );
            last = now;
        }
        // Grown before the first layout, it is that size that has to fit.
        if frames > 3 {
            assert!((last - end).abs() < 1.0, "{frames}: {before} -> {last}");
        }
    }
}

#[test]
fn a_widget_moves_only_by_what_is_missing() {
    let pixels = (354, 300);
    // One that nobody waits for shows how tall it is.
    let (idle, _) = drawn_after(
        |stepper| stepper.update(|s: &mut AppState, _: &mut Tx| s.touched()),
        pixels,
    );
    let (first, last) = extent(&idle);
    let height = last - first;
    let (top, composer) = room(&idle);
    // There are later posts, so the jump circle stays.
    let bottom = composer - 52.0;
    for (name, at, moves) in [
        ("just above the circle", bottom - height - 3.0, 0.0),
        ("just below the header", top + 3.0, 0.0),
        ("partly behind the circle", bottom - height + 30.0, 30.0),
        ("just above the composer", composer - height - 3.0, 49.0),
        ("partly behind the composer", composer - height + 30.0, 82.0),
        ("partly behind the header", top - 40.0, -40.0),
    ] {
        let (stepper, before) = drawn_after(
            |stepper| {
                posts_below(stepper);
                let by = f64::from(extent(stepper).0 - at);
                let to = (offset(stepper, "transcript") + by) as f32;
                stepper.update(move |_: &mut AppState, tx: &mut Tx| {
                    tx.scroll_to_instant("transcript", 0.0, to);
                });
                stepper.step_frames(5).expect("placed");
                assert!((extent(stepper).0 - at).abs() < 1.0, "{name}");
            },
            pixels,
        );
        let moved = offset(&stepper, "transcript") - before;
        assert!((moved - moves).abs() < 1.5, "{name}: {moved}");
        let (first, last) = extent(&stepper);
        assert!(first >= top - 1.0 && last <= bottom + 1.0, "{name}");
    }
}

#[test]
fn a_widget_too_tall_for_the_screen_shows_its_top() {
    let (stepper, _) = drawn_after(|_| {}, (354, 900));
    let (top, _) = room(&stepper);
    let (first, _) = extent(&stepper);
    assert!((first - top).abs() < 1.0, "{first} is not at {top}");
}

#[test]
fn only_the_widget_that_was_run_last_moves_the_reader() {
    let mut stepper = post("nothing");
    let text = "![First](attachment:card)\n\n![Second](attachment:card)";
    show_post(&mut stepper, ready(), text.into(), 12);
    run_widget(&mut stepper, widget_key());
    run_widget(&mut stepper, second_key());
    let before = offset(&stepper, "transcript");
    draws(&mut stepper, widget_key(), (354, 200));
    stepper.step_frames(60).expect("the first");
    assert!((offset(&stepper, "transcript") - before).abs() < 1.0);
    draws(&mut stepper, second_key(), (354, 200));
    stepper.step_frames(60).expect("the second");
    assert!(offset(&stepper, "transcript") > before);
    let shown = elements(&stepper);
    let card = keyed(&shown, "widget-message-2-1").rect;
    let (_, bottom) = room(&stepper);
    assert!(card[1] + card[3] <= bottom + 1.0, "{card:?}");
}

#[test]
fn leaving_the_app_forgets_a_widget_that_was_to_come_into_view() {
    let mut stepper = post("nothing");
    show_widget(&mut stepper, ready(), "Pick a plan", 12);
    run_widget(&mut stepper, widget_key());
    let arriving = |stepper: &Stepper| {
        let chat = stepper.state().model.chat.as_ref().expect("chat");
        (chat.arriving.as_ref()).map(|arriving| arriving.key.clone())
    };
    assert_eq!(arriving(&stepper), Some(widget_key()));
    stepper.update(|s: &mut AppState, _: &mut Tx| s.act(|model| model.set_foreground(false)));
    assert_eq!(arriving(&stepper), None);
}

#[test]
fn a_starting_widget_does_not_move_a_reader_who_did_something_else() {
    type Meanwhile = fn(&mut Stepper);
    let cases: [(&str, Meanwhile); 5] = [
        ("scrolled", |stepper| wheel(stepper, 5.0)),
        ("pressed", |stepper| {
            let at = (PHONE.0 / 2.0, 300.0);
            drag(stepper, at, at);
        }),
        ("key", |stepper| {
            press_key(stepper, rune::Key::Text("a".into()))
        }),
        ("wrote", |stepper| {
            stepper.update(|s: &mut AppState, _: &mut Tx| s.type_draft("hello"));
        }),
        ("menu", |stepper| {
            stepper.update(|s: &mut AppState, _: &mut Tx| s.show_list(Some(Side::Channels)));
            stepper.step_frames(30).expect("open");
            stepper.update(|s: &mut AppState, _: &mut Tx| s.show_list(None));
        }),
    ];
    for (name, meanwhile) in cases {
        let (stepper, before) = drawn_after(meanwhile, (354, 300));
        assert_eq!(stepper.state().model.page, Page::Chat, "{name}");
        let after = offset(&stepper, "transcript");
        assert!((after - before).abs() < 1.0, "{name}: {before} -> {after}");
        part(&stepper, "picture");
    }
}

/// A widget that draws `(354, 300)` after a few posts, just before its card opens.
fn about_to_open() -> Stepper {
    let mut stepper = post("nothing");
    show_widget(&mut stepper, ready(), "Pick a plan", 12);
    run_widget(&mut stepper, widget_key());
    stepper.step_frames(60).expect("started");
    draws(&mut stepper, widget_key(), (354, 300));
    stepper
}

fn height(stepper: &Stepper) -> f32 {
    keyed(&elements(stepper), WIDGET).rect[3]
}

/// Height of the card in each of the next `count` frames.
fn heights(stepper: &mut Stepper, count: usize) -> Vec<f32> {
    let next = |_| {
        stepper.step_frames(1).expect("frame");
        height(stepper)
    };
    (0..count).map(next).collect()
}

/// Tap at `at`, and return the height of the card in each of the next `count` frames, from the
/// one that handles the tap on.
fn tapped(stepper: &mut Stepper, at: (f32, f32), count: usize) -> Vec<f32> {
    press_at(stepper, at);
    heights(stepper, count)
}

/// Height of the card before Run.
fn idle_height() -> f32 {
    let mut stepper = post("nothing");
    show_widget(&mut stepper, ready(), "Pick a plan", 12);
    height(&stepper)
}

#[test]
fn run_and_stop_change_a_card_smoothly_and_its_buttons_in_place() {
    // The first may have texts of one height, and the last has the buttons below them.
    for (width, type_scale) in [(390.0, 1.0), (390.0, 1.3), (390.0, 2.0)] {
        let mut stepper = scene("chat", (width, 844.0), true, glass(false));
        stepper.runtime_mut().set_system_text_scale(type_scale);
        show_widget(&mut stepper, ready(), "Pick a plan", 0);
        let idle = height(&stepper);
        let right = |rect: [f32; 4]| rect[0] + rect[2];
        let run = card_of(&stepper, "run").1;
        // Neither the card nor its title jumps or turns around on its way.
        let turn = |stepper: &mut Stepper, name: &str| {
            let title = |stepper: &Stepper| part(stepper, "label").rect[1];
            let mut all = vec![(height(stepper), title(stepper))];
            let button = button(stepper, name);
            let at = target(stepper, Some(&button));
            press_at(stepper, at);
            for _ in 0..30 {
                stepper.step_frames(1).expect("frame");
                all.push((height(stepper), title(stepper)));
            }
            let (tall, titles): (Vec<_>, Vec<_>) = all.into_iter().unzip();
            let one_way = |all: &[f32]| {
                all.is_sorted_by(|a, b| *b >= a - 0.1) || all.is_sorted_by(|a, b| *b <= a + 0.1)
            };
            assert!(one_way(&tall) && one_way(&titles), "{tall:?} {titles:?}");
            let (from, to) = (tall[0], tall[30]);
            // A short way can end early, at the least height of a card.
            let most = (0.3 * (from - to).abs()).max(5.0);
            let jump = |two: &[f32]| (two[0] - two[1]).abs();
            let jumps: Vec<_> = tall.windows(2).map(jump).collect();
            let smooth = jumps.iter().all(|jump| *jump <= most);
            let moving = jumps.iter().filter(|jump| **jump > 0.05).count();
            let moves = moving > 1 || type_scale == 1.0 && from == to;
            assert!(smooth && moves, "{type_scale}: {tall:?}");
            to
        };
        let running = turn(&mut stepper, "run");
        assert!(running < idle - 5.0, "{type_scale}: {idle} to {running}");
        assert!(!says(&stepper, INVITATION), "{type_scale}");
        let stop = card_of(&stepper, "stop").1;
        assert!((right(stop) - right(run)).abs() < 1.0, "{stop:?} {run:?}");
        let closed = turn(&mut stepper, "stop");
        assert!((closed - idle).abs() < 0.5, "{type_scale}: {idle} {closed}");
        assert!(says(&stepper, INVITATION), "{type_scale}");
    }
}

#[test]
fn a_widget_that_draws_before_its_header_settled_ends_where_a_slower_one_does() {
    // Large enough for texts of different heights.
    for type_scale in [1.3, 2.0] {
        // Where the transcript goes from and to, and the card then. One draws in the midst of what
        // Run changed, one after it. `place` is the height of the open card and how much of it the
        // reader misses; without it they are at the end.
        let opened = |early: bool, place: Option<[f32; 2]>| {
            let mut stepper = post("nothing");
            stepper.runtime_mut().set_system_text_scale(type_scale);
            show_widget(&mut stepper, ready(), "Pick a plan", 12);
            if let Some([whole, misses]) = place {
                posts_below(&mut stepper);
                let place = room(&stepper).1 - 52.0 - whole + misses;
                let by = keyed(&elements(&stepper), WIDGET).rect[1] - place;
                let to = offset(&stepper, "transcript") as f32 + by;
                stepper.update(move |_: &mut AppState, tx: &mut Tx| {
                    tx.scroll_to_instant("transcript", 0.0, to);
                });
                stepper.step_frames(5).expect("placed");
            }
            let before = offset(&stepper, "transcript");
            let run = target(&mut stepper, Some(&format!("run-{WIDGET}")));
            press_at(&mut stepper, run);
            stepper.step_frames(1).expect("pressed");
            loaded(&mut stepper, widget_key());
            if !early {
                stepper.step_frames(60).expect("settled");
            }
            let header = part(&stepper, "header").rect[3];
            draws(&mut stepper, widget_key(), (354, 200));
            let mut last = offset(&stepper, "transcript");
            for _ in 0..60 {
                stepper.step_frames(1).expect("opening");
                let now = offset(&stepper, "transcript");
                if let Some([_, misses]) = place {
                    let most = before + f64::from(misses.max(0.0));
                    assert!(now >= last - 0.5 && now <= most + 1.0, "{last} to {now}");
                }
                last = now;
            }
            let settled = part(&stepper, "header").rect[3];
            assert_eq!(header > settled + 0.2, early, "{header} {settled}");
            let after = offset(&stepper, "transcript");
            (before, after, extent(&stepper), room(&stepper))
        };
        let (_, late, (first, last), _) = opened(false, None);
        let (_, early, (_, bottom), (_, composer)) = opened(true, None);
        assert!((early - late).abs() < 1.0, "{type_scale}: {early} {late}");
        assert!(bottom <= composer + 1.0, "{type_scale}: {bottom}");
        // It fits, just or with less to spare than the header still loses, or misses a little.
        for misses in [-1.5, -10.0, 4.0, 20.0] {
            for draws_early in [false, true] {
                let (before, after, ..) = opened(draws_early, Some([last - first, misses]));
                let moved = after - before - f64::from(misses.max(0.0));
                assert!(
                    moved.abs() < 1.0,
                    "{type_scale}, {draws_early}, {misses}: {moved}"
                );
            }
        }
    }
}

#[test]
fn a_scroll_beside_a_card_makes_up_for_what_moved_the_card_meanwhile() {
    let mut fit = crate::chat::Fit::new(100.0, [0.0, 100.0], 300.0);
    // The end holds it back, and moves up in between.
    assert_eq!(fit.go(0.5, 300.0, [500.0, 520.0]), 520.0);
    assert_eq!(fit.go(0.6, 290.0, [510.0, 510.0]), 510.0);
    // Posts above grew by 30 points, and the card stayed where it was.
    assert_eq!(fit.go(0.8, 290.0, [540.0, 700.0]), 610.0);
    // The last scroll was taken back.
    assert_eq!(fit.go(1.0, 290.0, [540.0, 700.0]), 630.0);
}

#[test]
fn a_card_that_shrinks_after_the_chat_end_held_its_scroll_back_owes_only_what_it_needs() {
    let held = || {
        let mut fit = crate::chat::Fit::new(40.0, [0.0, 100.0], 300.0);
        // 20 points by now, of which the end allows 5.
        assert_eq!(fit.go(0.5, 300.0, [500.0, 505.0]), 505.0);
        fit
    };
    // `needed` for the smaller size, and where it ends then.
    for (needed, ends) in [(-30.0, 505.0), (0.0, 505.0), (8.0, 513.0), (90.0, 540.0)] {
        let mut fit = held().resized(needed, [50.0, 80.0], 295.0, [505.0, 505.0]);
        // There is room again.
        let put = fit.go(0.5, 295.0, [505.0, 700.0]);
        let card = 295.0 - (put - 505.0);
        assert_eq!(fit.go(1.0, card, [put, 700.0]), ends, "{needed}");
    }
    // The end took 3 more points before the new size came.
    let mut fit = held().resized(90.0, [50.0, 80.0], 298.0, [502.0, 502.0]);
    assert_eq!(fit.go(1.0, 298.0, [502.0, 700.0]), 540.0);
    // Something else took the 5 points back, which even a card that now fits doesn't show.
    let mut fit = held().resized(5.0, [50.0, 80.0], 300.0, [500.0, 700.0]);
    assert_eq!(fit.go(0.0, 300.0, [500.0, 700.0]), 505.0);
}

/// Show a frame as the app does, and return the colours the widget has then.
fn colors_of(stepper: &mut Stepper) -> Arc<str> {
    stepper.step_frames(2).expect("frame");
    let run = run_of(stepper).expect("running");
    let colors = stepper.state().widgets.colors_of(run);
    colors.expect("known colours")
}

#[test]
fn a_running_widget_gets_the_theme_and_every_change_of_it() {
    let palette = |dark| encode_colors(theme::Palette::with(dark, glass(false)).widget_colors());
    assert_ne!(palette(true), palette(false));
    let mut stepper = about_to_open();
    assert_eq!(colors_of(&mut stepper), palette(true));
    stepper.step_frames(60).expect("open");
    let run = run_of(&stepper);
    for full in [false, true] {
        if full {
            let full = button(&stepper, "maximize");
            let full = target(&mut stepper, Some(&full));
            drag(&mut stepper, full, full);
            stepper.step_frames(60).expect("full screen");
            keyed(&elements(&stepper), "widget-screen");
        }
        for dark in [false, true] {
            stepper.runtime_mut().set_system_dark(dark);
            assert_eq!(colors_of(&mut stepper), palette(dark), "{full}");
            assert_eq!(run_of(&stepper), run, "{full}: started again");
        }
    }
}

fn press_stop(stepper: &mut Stepper) {
    let stop = button(stepper, "stop");
    let stop = target(stepper, Some(&stop));
    drag(stepper, stop, stop);
}

#[test]
fn a_running_widget_has_its_controls_where_run_was_at_any_width() {
    let long = "Weekly inverter availability by block, with outages and curtailment";
    for (width, type_scale, below) in [
        (390.0, 1.0, false),
        (320.0, 1.0, false),
        (250.0, 1.0, true),
        (250.0, 2.0, true),
    ] {
        let mut stepper = scene("chat", (width, 844.0), true, glass(false));
        stepper.runtime_mut().set_system_text_scale(type_scale);
        show_widget(&mut stepper, ready(), long, 0);
        run_widget(&mut stepper, widget_key());
        draws(&mut stepper, widget_key(), (354, 300));
        stepper.step_frames(60).expect("open");
        assert!(says(&stepper, "Running"), "{width}");
        let (card, stop) = card_of(&stepper, "stop");
        let (_, full) = card_of(&stepper, "maximize");
        let [words, header, picture] =
            ["words", "header", "picture"].map(|key| part(&stepper, key).rect);
        for (name, rect) in [("stop", stop), ("full", full), ("picture", picture)] {
            assert!(within(card, rect), "{width}: {name} {rect:?} in {card:?}");
        }
        for button in [stop, full] {
            assert!(
                button[2] >= 44.0 && button[3] >= 44.0,
                "{width}: {button:?}"
            );
            assert!(within(header, button), "{width}: {button:?} in {header:?}");
            let clear = if below {
                button[1] >= words[1] + words[3]
            } else {
                button[0] >= words[0] + words[2]
            };
            assert!(clear, "{width}: {button:?} {words:?}");
        }
        assert!(full[0] >= stop[0] + stop[2], "{width}: {stop:?} {full:?}");
        assert!(picture[1] >= header[1] + header[3] - 0.5, "{width}");
        // They show no text, but have a name.
        assert!(!says(&stepper, "Stop") && !says(&stepper, "Full screen"));
        let tree = stepper.runtime().accessibility_json().to_string();
        assert!(tree.contains("\"Stop") && tree.contains("\"Full screen"));
    }
}

#[test]
fn a_card_opens_and_closes_through_the_heights_between() {
    let mut stepper = about_to_open();
    let closed = height(&stepper);
    let opening = heights(&mut stepper, 40);
    let open = opening[39];
    assert!(open > closed + 200.0, "{opening:?}");
    assert!(opening.is_sorted(), "{opening:?}");
    let between = |all: &[f32]| {
        let inner = all
            .iter()
            .filter(|now| **now > closed + 5.0 && **now < open - 5.0);
        inner.count()
    };
    assert!(between(&opening) > 4, "{opening:?}");

    // The process ends at once, and its last picture goes with the card.
    let stop = center(card_of(&stepper, "stop").1);
    let closing = tapped(&mut stepper, stop, 7);
    assert_eq!(stepper.state().widgets.kept(), 1);
    part(&stepper, "picture");
    let picture = center(part(&stepper, "body").rect);
    let rest = tapped(&mut stepper, picture, 42);
    let closing: Vec<_> = closing.into_iter().chain(rest).collect();
    assert!(closing.is_sorted_by(|a, b| a >= b), "{closing:?}");
    assert!(between(&closing) > 4, "{closing:?}");
    assert!((closing[48] - idle_height()).abs() < 1.0, "{closing:?}");
    assert_eq!(stepper.state().widgets.kept(), 0);
    let shown = elements(&stepper);
    let mut keys = shown.iter().filter_map(|element| element.key.as_deref());
    assert!(!keys.any(|key| key == "picture"));
    card_of(&stepper, "run");
}

#[test]
fn stopping_an_opening_card_turns_it_around_where_it_is() {
    let mut stepper = about_to_open();
    let opening = heights(&mut stepper, 5);
    let turned = opening[4];
    let stop = center(card_of(&stepper, "stop").1);
    let closing = tapped(&mut stepper, stop, 42);
    assert!(turned > opening[0] + 5.0, "{opening:?}");
    // The press takes a frame, in which it still opens.
    assert!((closing[0] - turned).abs() < 60.0, "{turned} {closing:?}");
    let jump = |two: &[f32]| (two[0] - two[1]).abs();
    let most = closing.windows(2).map(jump).fold(0.0, f32::max);
    assert!(most < 100.0, "{turned} {closing:?}");
    assert!(closing[2..].is_sorted_by(|a, b| a >= b), "{closing:?}");
    assert!((closing[41] - idle_height()).abs() < 1.0, "{closing:?}");
    let chat = stepper.state().model.chat.as_ref().expect("chat");
    assert_eq!(chat.arriving, None);
}

#[test]
fn a_failure_closes_the_card_over_its_last_picture_and_says_why() {
    let mut stepper = about_to_open();
    stepper.step_frames(60).expect("open");
    let open = heights(&mut stepper, 1)[0];
    fails(&mut stepper);
    let closing = heights(&mut stepper, 5);
    assert!(closing[4] < open && closing[4] > 100.0, "{closing:?}");
    part(&stepper, "picture");
    stepper.step_frames(60).expect("closed");
    assert!(says(&stepper, "Widget stopped: it broke"));
    card_of(&stepper, "run");
    assert_eq!(stepper.state().widgets.kept(), 0);
}

#[test]
fn reduced_motion_opens_a_card_at_once_in_the_same_place() {
    let mut moving = about_to_open();
    moving.step_frames(60).expect("open");
    let mut still = post("nothing");
    still.runtime_mut().set_system_reduced_motion(true);
    show_widget(&mut still, ready(), "Pick a plan", 12);
    run_widget(&mut still, widget_key());
    draws(&mut still, widget_key(), (354, 300));
    let all = heights(&mut still, 20);
    let open = extent(&moving);
    let whole = open.1 - open.0;
    let between = |now: &&f32| **now > 70.0 && **now < whole - 1.0;
    assert_eq!(all.iter().filter(between).count(), 0, "{all:?}");
    let (first, last) = extent(&still);
    assert!((first - open.0).abs() < 1.0 && (last - open.1).abs() < 1.0);
}

/// The box around the red picture of the widget in the next frame, and the card it belongs to.
fn painted(stepper: &mut Stepper) -> (Option<[f32; 4]>, [f32; 4]) {
    let (frame, _) = stepper.step_and_read_rgba().expect("frame");
    let width = frame.width as usize;
    let mut found: Option<[f32; 4]> = None;
    for (y, row) in frame.bytes.chunks_exact(width * 4).enumerate() {
        let red = |pixel: &[u8]| pixel[0] > pixel[1].max(pixel[2]).saturating_add(12);
        let mut end = 0;
        // Some words and the edges of letters are red too, but never this wide.
        for part in row.as_chunks::<4>().0.chunk_by(|a, b| red(a) == red(b)) {
            let start = end;
            end += part.len();
            if part.len() >= 100 && red(&part[0]) {
                let (x, y, last) = (start as f32, y as f32, (end - 1) as f32);
                let [left, top, right, bottom] = found.unwrap_or([x, y, last, y]);
                found = Some([left.min(x), top.min(y), right.max(last), bottom.max(y)]);
            }
        }
    }
    let [x, y, w, h] = keyed(&elements(stepper), WIDGET).rect;
    (found, [x, y, x + w, y + h])
}

/// How tall the picture shows in each of the next `count` frames, always at least `margin` above
/// the end of its card.
fn shows_inside(stepper: &mut Stepper, count: usize, margin: f32, what: &str) -> Vec<f32> {
    let next = |frame| {
        let (picture, card) = painted(stepper);
        let Some(shown) = picture else {
            return 0.0;
        };
        let inside = shown[0] >= card[0]
            && shown[1] >= card[1]
            && shown[2] <= card[2]
            && shown[3] <= card[3] - margin;
        assert!(inside, "{what}, frame {frame}: {shown:?} leaves {card:?}");
        shown[3] - shown[1] + 1.0
    };
    (0..count).map(next).collect()
}

/// Click at `at` without stepping, so the frames right after it are checked too.
fn click(stepper: &mut Stepper, at: (f32, f32)) {
    let _input = input_time::scope(Some(Instant::now()));
    let runtime = stepper.runtime_mut();
    runtime.pointer_down(at.0, at.1);
    runtime.pointer_up(at.0, at.1);
}

#[test]
fn a_picture_shows_only_inside_its_card_however_it_opens_and_closes() {
    for reduced in [false, true] {
        let mut stepper = post("nothing");
        stepper.runtime_mut().set_system_reduced_motion(reduced);
        show_widget(&mut stepper, ready(), "Pick a plan", 12);
        run_widget(&mut stepper, widget_key());
        stepper.step_frames(60).expect("started");
        assert_eq!(painted(&mut stepper).0, None);

        draws(&mut stepper, widget_key(), (354, 300));
        let opening = shows_inside(&mut stepper, 60, 10.0, &format!("opening, {reduced}"));
        let whole = part(&stepper, "picture").rect[3];
        assert!(
            whole > 250.0 && (opening[59] - whole).abs() < 2.0,
            "{reduced}: {opening:?}"
        );
        let partly = |all: &[f32]| all.iter().any(|now| *now > 5.0 && *now < whole - 10.0);
        assert!(reduced || partly(&opening), "{opening:?}");

        let stop = center(card_of(&stepper, "stop").1);
        click(&mut stepper, stop);
        let closing = shows_inside(&mut stepper, 60, 10.0, &format!("closing, {reduced}"));
        assert_eq!(closing[59], 0.0, "{reduced}: {closing:?}");
        assert_eq!(partly(&closing), !reduced, "{closing:?}");
        assert!((height(&stepper) - idle_height()).abs() < 1.0);

        // Failing closes it too.
        run_widget(&mut stepper, widget_key());
        stepper.step_frames(60).expect("started");
        draws(&mut stepper, widget_key(), (354, 300));
        stepper.step_frames(60).expect("open");
        fails(&mut stepper);
        let failing = shows_inside(&mut stepper, 60, 10.0, &format!("failing, {reduced}"));
        assert_eq!(failing[59], 0.0, "{reduced}: {failing:?}");
    }
}

#[test]
fn a_run_that_draws_while_the_last_one_closes_stays_inside_the_card() {
    for reduced in [false, true] {
        for frames in [1, 3, 8] {
            let mut stepper = about_to_open();
            stepper.runtime_mut().set_system_reduced_motion(reduced);
            stepper.step_frames(60).expect("open");
            let stop = center(card_of(&stepper, "stop").1);
            click(&mut stepper, stop);
            let what = format!("{frames}, {reduced}");
            shows_inside(&mut stepper, frames, 10.0, &what);
            let run = target(&mut stepper, Some(&format!("run-{WIDGET}")));
            click(&mut stepper, run);
            shows_inside(&mut stepper, 1, 10.0, &what);
            loaded(&mut stepper, widget_key());
            // Less than what still shows of the last one.
            draws(&mut stepper, widget_key(), (354, 20));
            let all = shows_inside(&mut stepper, 60, 0.0, &what);
            let whole = part(&stepper, "picture").rect[3];
            assert!((all[59] - whole).abs() < 2.0, "{what}: {all:?}");
        }
    }
}

#[test]
fn nothing_below_an_opening_card_belongs_to_its_widget() {
    for (reduced, frames) in [(false, 2), (false, 6), (false, 12), (true, 1)] {
        let mut stepper = about_to_open();
        stepper.runtime_mut().set_system_reduced_motion(reduced);
        stepper.step_frames(frames).expect("opening");
        presses(&stepper);
        let [x, y, w, h] = keyed(&elements(&stepper), WIDGET).rect;
        for below in [2.0, 30.0] {
            click(&mut stepper, (x + w / 2.0, y + h + below));
            stepper.step_frames(1).expect("clicked");
        }
        assert_eq!(presses(&stepper), [], "{reduced}, {frames}");
    }
}

#[test]
fn scrolling_while_a_card_opens_ends_its_scroll() {
    let mut stepper = about_to_open();
    stepper.step_frames(5).expect("opening");
    wheel(&mut stepper, 60.0);
    stepper.step_frames(2).expect("scrolled");
    let chat = stepper.state().model.chat.as_ref().expect("chat");
    assert_eq!(chat.arriving, None);
    stepper.step_frames(60).expect("open");
    let (_, bottom) = room(&stepper);
    let (_, last) = extent(&stepper);
    assert!(last > bottom, "{last} was still brought above {bottom}");
}

/// The run of the widget.
fn run_of(stepper: &Stepper) -> Option<u64> {
    let chat = stepper.state().model.chat.as_ref().expect("chat");
    chat.widgets.run(&widget_key())
}

fn fails(stepper: &mut Stepper) {
    let run = run_of(stepper).expect("running");
    stepper.update(move |s: &mut AppState, tx: &mut Tx| {
        s.widgets.fail(run, "it broke");
        s.widgets_ready(tx);
    });
}

/// Where the widget was pressed since the last call.
fn presses(stepper: &Stepper) -> Vec<(i32, i32)> {
    let heard = (stepper.state().widgets).heard(run_of(stepper).expect("running"));
    let presses = heard.into_iter().filter_map(|input| match input {
        Input::Down(x, y) => Some((x, y)),
        _ => None,
    });
    presses.collect()
}

fn content(stepper: &Stepper) -> [f32; 4] {
    let run = run_of(stepper).expect("running");
    part(stepper, &format!("content-{run}")).rect
}

#[test]
fn an_opening_widget_takes_input_only_where_it_shows() {
    // Part way, and open.
    for frames in [6, 60] {
        for corner in 0..4 {
            let mut stepper = about_to_open();
            stepper.step_frames(frames).expect("opening");
            let [x, y, w, h] = content(&stepper);
            let full = part(&stepper, "picture").rect;
            assert!(h > 20.0, "{frames}: {h}");
            assert_eq!(h < full[3] - 5.0, frames == 6, "{frames}: {h}");
            presses(&stepper);
            let at = (
                if corner % 2 == 0 {
                    x + 1.0
                } else {
                    x + w - 1.0
                },
                if corner < 2 { y + 1.0 } else { y + h - 1.0 },
            );
            stepper.runtime_mut().pointer_move(at.0, at.1);
            drag(&mut stepper, at, at);
            let run = run_of(&stepper).expect("running");
            let heard = stepper.state().widgets.heard(run);
            let inside = |input: &Input| matches!(input, Input::Down(..) | Input::Move(..));
            assert!(!heard.iter().any(inside), "{frames}, {corner}: {heard:?}");
        }
        // Just above the edge it shows down to, it is that place of the whole picture.
        let mut stepper = about_to_open();
        stepper.step_frames(frames).expect("opening");
        let [x, y, w, h] = content(&stepper);
        let full = part(&stepper, "picture").rect;
        presses(&stepper);
        let at = (x + w / 2.0, y + h - 2.0);
        drag(&mut stepper, at, at);
        let pressed = presses(&stepper);
        let wanted = (177.0, (h - 2.0) / full[3] * 300.0);
        assert_eq!(pressed.len(), 1, "{frames}");
        let (px, py) = (pressed[0].0 as f32, pressed[0].1 as f32);
        assert!(
            (px - wanted.0).abs() < 3.0,
            "{frames}: {pressed:?} {wanted:?}"
        );
        assert!(
            (py - wanted.1).abs() < 3.0,
            "{frames}: {pressed:?} {wanted:?}"
        );
    }
}

#[test]
fn a_press_held_from_an_earlier_run_does_nothing_to_the_next() {
    for control in ["stop", "maximize", "content"] {
        let mut stepper = about_to_open();
        stepper.step_frames(60).expect("open");
        let place = |stepper: &Stepper| match control {
            "content" => content(stepper),
            _ => card_of(stepper, control).1,
        };
        let at = center(place(&stepper));
        let first = run_of(&stepper);
        stepper.runtime_mut().pointer_down(at.0, at.1);
        stepper.step_frames(2).expect("held");
        fails(&mut stepper);
        stepper.step_frames(2).expect("failed");
        stepper.update(|s: &mut AppState, _: &mut Tx| {
            s.chat(|chat, _| chat.run_widget(widget_key(), &ready()));
        });
        loads(&mut stepper, widget_key());
        draws(&mut stepper, widget_key(), (354, 300));
        stepper.step_frames(60).expect("open again");
        let second = run_of(&stepper);
        assert!(second.is_some() && second != first, "{control}");
        let [x, y, w, h] = place(&stepper);
        let under = (x..x + w).contains(&at.0) && (y..y + h).contains(&at.1);
        assert!(under, "{control}: nothing is under the finger");
        presses(&stepper);
        stepper.runtime_mut().pointer_up(at.0, at.1);
        stepper.step_frames(5).expect("released");
        assert_eq!(run_of(&stepper), second, "{control}");
        assert_eq!(presses(&stepper), [], "{control}");
        let chat = stepper.state().model.chat.as_ref().expect("chat");
        assert_eq!(chat.widgets.maximized(), None, "{control}");
    }
}

#[test]
fn a_widget_that_shrinks_while_it_opens_never_moves_the_reader_back_or_at_once() {
    let (whole, _) = drawn_after(posts_below, (354, 300));
    let furthest = offset(&whole, "transcript");
    for frames in [2, 4, 7, 10] {
        let mut stepper = post("nothing");
        show_widget(&mut stepper, ready(), "Pick a plan", 12);
        run_widget(&mut stepper, widget_key());
        posts_below(&mut stepper);
        stepper.step_frames(60).expect("posts");
        draws(&mut stepper, widget_key(), (354, 300));
        stepper.step_frames(frames).expect("opening");
        let mut trail = vec![trace(&stepper)];
        draws(&mut stepper, widget_key(), (354, 100));
        let mut last = offset(&stepper, "transcript");
        for _ in 0..60 {
            stepper.step_frames(1).expect("shrinking");
            let now = offset(&stepper, "transcript");
            trail.push(trace(&stepper));
            assert!(
                now >= last - 0.5,
                "{frames}: back from {last} to {now}\n{trail:#?}"
            );
            assert!(now <= last + 60.0, "{frames}: from {last} to {now} at once");
            last = now;
        }
        assert!(
            last <= furthest + 1.0,
            "{frames}: {last} is past {furthest}"
        );
        let (top, bottom) = room(&stepper);
        let (first, end) = extent(&stepper);
        assert!(first >= top - 1.0 && end <= bottom + 1.0, "{frames}");
        let chat = stepper.state().model.chat.as_ref().expect("chat");
        assert_eq!(chat.arriving, None, "{frames}");
    }
}

#[test]
fn away_from_the_latest_post_a_widget_opens_clear_of_the_jump_circle() {
    for (height, fits) in [(300, true), (900, false)] {
        let (stepper, _) = drawn_after(posts_below, (354, height));
        let at = offset(&stepper, "transcript");
        assert!(at < f64::from(stepper.state().chat_end) - 50.0, "{height}");
        assert_eq!(shown(&stepper), Some(1.0), "{height}");
        let circle = pose_rect(&stepper, &jump_key(&stepper).expect("a circle"));
        let (top, _) = room(&stepper);
        let (first, last) = extent(&stepper);
        assert_eq!(last <= circle[1] + 1.0, fits, "{height}: {last} {circle:?}");
        // The title and the controls show in any case.
        for rect in [
            part(&stepper, "header").rect,
            card_of(&stepper, "stop").1,
            card_of(&stepper, "maximize").1,
        ] {
            assert!(rect[1] >= top - 1.0, "{height}: {rect:?} at {first}");
            assert!(rect[1] + rect[3] <= circle[1], "{height}: {rect:?}");
        }
    }
}

#[test]
fn a_last_picture_stays_only_while_its_channel_is_read() {
    type End = fn(&mut AppState);
    let ends: [(&str, End); 3] = [
        ("background", |s| s.act(|model| model.set_foreground(false))),
        ("closed", |s| {
            let watch = s.model.chat.as_ref().expect("chat").watching();
            s.handle(Event::Channel(watch, ChannelUpdate::Closed));
        }),
        ("left", |s| assert!(s.back())),
    ];
    for running in [true, false] {
        for (name, end) in ends {
            let mut stepper = about_to_open();
            stepper.step_frames(60).expect("open");
            if !running {
                press_stop(&mut stepper);
                assert_eq!(stepper.state().widgets.kept(), 1, "{name}");
            }
            stepper.update(move |s: &mut AppState, _: &mut Tx| end(s));
            assert_eq!(stepper.state().widgets.kept(), 0, "{name}");
        }
    }
    // A lost connection that is tried again ends nothing.
    let mut stepper = about_to_open();
    stepper.step_frames(60).expect("open");
    let run = run_of(&stepper);
    receive(&mut stepper, ChannelUpdate::Retrying);
    assert!(run.is_some() && run_of(&stepper) == run);
    part(&stepper, "picture");
}
