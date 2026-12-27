//! Words wider than their line, such as hashes and paths, break instead of leaving the screen.

use super::*;

/// The desk chat showing exactly one post with `text`.
fn post(text: String) -> Stepper {
    let mut stepper = scene("chat", PHONE, true, glass(false));
    record(&mut stepper);
    stepper.update(move |s: &mut AppState, _: &mut Tx| {
        let chat = s.model.chat.as_mut().expect("chat");
        chat.reader.history = Default::default();
        let watch = chat.watching();
        let mut message = crate::fixtures::messages().remove(0);
        message.text = text;
        // A post never changes, so other text is another post.
        message.presentation.id = Some(MessageId("long-word".into()));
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
    });
    stepper.step_frames(30).expect("settle");
    stepper
}

/// Where the text containing `part` is drawn.
fn text_rect(stepper: &Stepper, part: &str) -> [f32; 4] {
    let shown = elements(stepper);
    let has = |element: &&ElementInfo| {
        !element.exiting && (element.text.as_deref()).is_some_and(|text| text.contains(part))
    };
    let found = shown.iter().find(has);
    found.unwrap_or_else(|| panic!("no text {part}")).rect
}

#[test]
fn a_long_word_in_a_post_breaks_within_the_screen() {
    let word = "x".repeat(160);
    for text in [word.clone(), format!("`{word}`"), format!("- {word}")] {
        let stepper = post(text.clone());
        let [x, _, width, height] = text_rect(&stepper, "xxx");
        assert!(x >= 0.0 && x + width <= PHONE.0, "{text:.4}: {x} + {width}");
        assert!(height > 40.0, "{text:.4}: one line of {height}");
    }
}

#[test]
fn a_long_word_in_the_draft_wraps_and_keeps_its_caret_in_view() {
    let mut stepper = scene("chat", PHONE, true, glass(false));
    tap(&mut stepper, "draft");
    press_key(&mut stepper, rune::Key::Text("x".repeat(220)));
    stepper.step_frames(60).expect("settle");
    let [_, height] = field_around_caret(&stepper, "draft");
    let line = crate::fonts::sans_line(15.0);
    assert!(height >= 4.0 * line, "a field of {height}");
    let shown = elements(&stepper);
    let (draft, field) = (keyed(&shown, "draft"), keyed(&shown, "composer-text"));
    assert!(draft.rect[2] <= field.rect[2] + 0.5, "wider than its field");

    press_key(&mut stepper, rune::Key::Text("x".repeat(1000)));
    stepper.step_frames(60).expect("settle");
    let [_, height] = field_around_caret(&stepper, "draft");
    assert_eq!(height, 156.0, "the tallest editor");
    assert!(offset(&stepper, "composer-text") > 100.0);
}

/// As in Slint: a column is at most 252 points wide, and a short one no wider than its text.
#[test]
fn a_long_word_in_a_table_breaks_within_its_column() {
    for (word, code) in [("x".repeat(320), ""), ("x".repeat(320), "`")] {
        let table = format!("| Key | Value |\n| --- | --- |\n| Short | {code}{word}{code} |");
        let stepper = post(table);
        let [_, _, width, height] = text_rect(&stepper, "xxx");
        assert!((200.0..=252.0).contains(&width), "{width}");
        assert!(height > 60.0, "one line of {height}");
        let short = text_rect(&stepper, "Short");
        assert!(short[2] < 60.0 && short[3] < 40.0, "{short:?}");
    }
}

/// Being able to break anywhere never squeezes columns that would rather scroll sideways.
#[test]
fn a_table_of_short_columns_still_scrolls() {
    let row = |cell: &str| format!("|{}", format!(" {cell} |").repeat(8));
    let table = [row("Column"), row("---"), row("Verified")].join("\n");
    let stepper = post(table);
    let shown = elements(&stepper);
    let viewport = (shown.iter())
        .filter_map(|element| element.key.as_deref())
        .find(|key| key.starts_with("table-viewport-"))
        .expect("table");
    let (overflow, _) = stepper.runtime().scroll_max_f64(viewport).expect("extent");
    assert!(overflow > 100.0, "{overflow}");
    let [_, _, _, height] = text_rect(&stepper, "Verified");
    assert!(height < 30.0, "a word was broken: {height}");
}
