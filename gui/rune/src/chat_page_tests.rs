//! What a touch does in a chat, a consent request and the quota details.

use super::*;
use crate::chat::{Status, card_key};
use crate::consent::ClipboardAnswer;
use bkpr_protocol::channels::AttachmentId;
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

    stepper.update(|s: &mut AppState, _: &mut Tx| s.channels_open = true);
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

fn receive(stepper: &mut Stepper, update: ChannelUpdate) {
    stepper.update(move |s: &mut AppState, tx: &mut Tx| {
        let watch = s.model.chat.as_ref().expect("chat").watching();
        s.receive(Event::Channel(watch, update), tx);
    });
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
        message.presentation.backend = message.sequence == 20;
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
