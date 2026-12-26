#![cfg(target_os = "linux")]

mod common;

use bkpr_mobile_preview::{
    ChannelChoice, ChatAttachment, ChatBlock, ChatIntent, ChatPage, ChatPreview, ChatRow,
    DraftEdit, DraftFileRow, ForegroundPane,
};
use common::{Runtime, rows};
use slint::{ComponentHandle, PhysicalSize, Rgb8Pixel, SharedString};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

struct Harness {
    runtime: Runtime,
    view: ForegroundPane,
    width: u32,
    height: u32,
    edits: Rc<RefCell<Vec<String>>>,
    removed: Rc<RefCell<Vec<String>>>,
    chosen: Rc<RefCell<Vec<String>>>,
    discarded: Rc<Cell<u32>>,
    dismissed: Rc<Cell<u32>>,
    opened: Rc<RefCell<Vec<String>>>,
    previewed: Rc<RefCell<Vec<String>>>,
    image_visibility: Rc<RefCell<Vec<String>>>,
}

impl Harness {
    fn new(height: u32, channels: &[(&str, &str)], files: &[&str]) -> Self {
        Self::new_at(393, height, channels, files)
    }

    fn new_at(width: u32, height: u32, channels: &[(&str, &str)], files: &[&str]) -> Self {
        let runtime = Runtime::new();
        runtime.surface.set_size(PhysicalSize::new(width, height));
        let view = ForegroundPane::new().unwrap();
        view.set_manual_connection(true);
        view.set_can_connect(true);
        view.set_reading_chat(true);
        view.set_chat_session("Fixture".into());
        view.set_chat_workspace("Workspace".into());
        view.set_chat_channel_id(channels[0].0.into());
        view.set_chat_channel(0);
        view.set_chat_channels(rows(
            channels
                .iter()
                .map(|(id, label)| ChannelChoice {
                    id: (*id).into(),
                    label: (*label).into(),
                })
                .collect(),
        ));
        view.set_chat_writable(true);
        view.set_chat_live(true);
        view.set_chat_draft_editable(true);
        view.set_chat_can_send(true);
        view.set_chat_attachments_supported(true);
        view.set_chat_can_attach(true);
        view.set_chat_draft_files(rows(file_rows(files)));

        let edits = Rc::new(RefCell::new(Vec::<String>::new()));
        let removed = Rc::new(RefCell::new(Vec::<String>::new()));
        let chosen = Rc::new(RefCell::new(Vec::<String>::new()));
        let discarded = Rc::new(Cell::new(0));
        let dismissed = Rc::new(Cell::new(0));
        let opened = Rc::new(RefCell::new(Vec::<String>::new()));
        let previewed = Rc::new(RefCell::new(Vec::<String>::new()));
        let image_visibility = Rc::new(RefCell::new(Vec::<String>::new()));
        let recorded_edits = edits.clone();
        view.on_edit_chat_draft(
            move |_channel, text, _old_anchor, _old_caret, _anchor, _caret| {
                recorded_edits.borrow_mut().push(text.to_string());
                DraftEdit {
                    text,
                    accepted: true,
                }
            },
        );
        let recorded_removed = removed.clone();
        view.on_remove_chat_draft_file(move |_channel, key| {
            recorded_removed.borrow_mut().push(key.to_string());
        });
        let recorded_chosen = chosen.clone();
        view.on_choose_chat_channel(move |channel| {
            recorded_chosen.borrow_mut().push(channel.to_string());
        });
        let recorded_discarded = discarded.clone();
        view.on_discard_chat_draft(move |_channel| {
            recorded_discarded.set(recorded_discarded.get() + 1);
        });
        let recorded_dismissed = dismissed.clone();
        let weak_view = view.as_weak();
        view.on_dismiss_chat_post_toast(move || {
            recorded_dismissed.set(recorded_dismissed.get() + 1);
            if let Some(view) = weak_view.upgrade() {
                view.set_chat_post_toast(Default::default());
            }
        });
        let recorded_opened = opened.clone();
        view.on_open_chat_image(move |_channel, post, id| {
            recorded_opened.borrow_mut().push(format!("{post}:{id}"));
        });
        let recorded_previewed = previewed.clone();
        view.on_preview_attachment(move |_channel, post, id| {
            recorded_previewed.borrow_mut().push(format!("{post}:{id}"));
        });
        let recorded_visibility = image_visibility.clone();
        view.on_chat_image_visible(
            move |_channel, post, id, _full, _occurrence, _visit, visible| {
                recorded_visibility
                    .borrow_mut()
                    .push(format!("{post}:{id}={visible}"));
            },
        );
        view.on_chat_draft_edit_settled(|_| {});

        view.show().unwrap();
        runtime.settle();
        Self {
            runtime,
            view,
            width,
            height,
            edits,
            removed,
            chosen,
            discarded,
            dismissed,
            opened,
            previewed,
            image_visibility,
        }
    }

    fn click(&mut self, x: f32, y: f32) {
        self.runtime.click(self.view.window(), x, y);
        self.runtime.settle();
    }

    fn set_draft(&mut self, text: &str) {
        self.view.invoke_restore_chat_draft(text.into(), -1, -1);
        self.runtime.settle();
    }

    fn set_history(&mut self, history: Vec<ChatRow>) {
        self.view.set_chat_history(rows(vec![ChatPage {
            rows: rows(history),
        }]));
        self.view.set_chat_history_revision(1);
        self.runtime.settle();
    }

    fn show_toast(&mut self, text: &str) {
        let serial = self.view.get_chat_post_toast_serial() + 1;
        self.view.set_chat_post_toast(text.into());
        self.view.set_chat_post_toast_serial(serial);
    }

    fn type_key(&mut self, text: &str) {
        let text: SharedString = text.into();
        self.view
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.clone() });
        self.view
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyReleased { text });
        self.runtime.settle();
    }

    fn render(&self) -> Vec<Rgb8Pixel> {
        let mut pixels =
            vec![Rgb8Pixel::new(255, 255, 255); self.width as usize * self.height as usize];
        self.runtime.surface.draw_if_needed(|renderer| {
            let _ = renderer.render(&mut pixels, self.width as usize);
        });
        pixels
    }
}

fn file_rows(names: &[&str]) -> Vec<DraftFileRow> {
    names
        .iter()
        .enumerate()
        .map(|(index, name)| DraftFileRow {
            key: format!("key-{index}").into(),
            name: (*name).into(),
            glyph: SharedString::default(),
        })
        .collect()
}

fn attachment(id: &str, name: &str, description: &str, size: &str) -> ChatAttachment {
    ChatAttachment {
        id: id.into(),
        name: name.into(),
        description: description.into(),
        size: size.into(),
        previewable: true,
        byte_len: 18_432,
        inline_action: SharedString::default(),
        glyph: SharedString::default(),
    }
}

fn post(id: &str, author: &str, attachments: Vec<ChatAttachment>) -> ChatRow {
    ChatRow {
        id: id.into(),
        author: author.into(),
        body: rows(Vec::<ChatBlock>::new()),
        intent: ChatIntent::Note,
        reply: false,
        source: false,
        coordinator: false,
        backend: false,
        timestamp: SharedString::default(),
        attachments: rows(attachments),
    }
}

const CHANNELS: &[(&str, &str)] = &[("#desk", "#desk")];

#[test]
fn workspace_chat_composer_regressions() {
    staged_chips_float_above_a_short_chat();
    constrained_chat_keeps_floating_chips_and_typing_usable();
    floating_attachment_chips_do_not_activate_covered_channel_tabs();
    delivery_note_and_discard_stay_reachable_with_staged_chips();
    channel_menu_overlays_staged_chips_and_stays_usable();
    post_attachment_lists_are_collapsed_by_default_and_fit_narrow_widths();
    inline_preview_reveal_opens_collapsed_post_disclosure();
    disclosure_expansion_preserves_reading_anchor();
    transient_post_toast_lifecycle_and_layout();
    backend_events_are_marked_apart_from_a_lookalike_author();
}

/// Set `BKPR_CHAT_SNAPSHOTS` to a directory to keep the frames for inspection.
fn backend_events_are_marked_apart_from_a_lookalike_author() {
    for width in [393, 320] {
        let frame = |backend| {
            let mut h = Harness::new_at(width, 480, CHANNELS, &[]);
            h.set_history(vec![
                ChatRow {
                    backend,
                    ..post("first", "Bkpr", Vec::new())
                },
                post("second", "Bkpr", Vec::new()),
            ]);
            let pixels = h.render();
            if let Some(directory) = std::env::var_os("BKPR_CHAT_SNAPSHOTS") {
                let mut out = format!("P6\n{width} 480\n255\n").into_bytes();
                out.extend(pixels.iter().flat_map(|pixel| [pixel.r, pixel.g, pixel.b]));
                std::fs::write(
                    std::path::Path::new(&directory).join(format!("event-{width}-{backend}.ppm")),
                    out,
                )
                .unwrap();
            }
            pixels
        };
        assert!(frame(true) != frame(false), "event marker at {width}px");
    }
}

fn staged_chips_float_above_a_short_chat() {
    let mut h = Harness::new(160, CHANNELS, &["one.txt", "two.txt", "three.txt"]);

    // Three staged chips float above the editor with no disclosure pill:
    // panel 2..86, chip rows 3..29 / 31..57 / 59..85, editor 98..142.
    h.click(365.0, 16.0);
    assert_eq!(h.removed.borrow().as_slice(), ["key-0"]);

    h.click(82.0, 120.0);
    h.type_key("a");
    assert_eq!(h.edits.borrow().as_slice(), ["a"]);
}

fn constrained_chat_keeps_floating_chips_and_typing_usable() {
    let mut h = Harness::new(100, CHANNELS, &["one.txt", "two.txt", "three.txt"]);

    // Edge-to-edge footer fits one floating chip row (10..44) above the
    // 56px editor (44..100); the chip remove control stays reachable.
    h.click(365.0, 24.0);
    assert_eq!(h.removed.borrow().as_slice(), ["key-0"]);

    h.click(82.0, 72.0);
    h.type_key("a");
    assert_eq!(h.edits.borrow().as_slice(), ["a"]);
}

fn floating_attachment_chips_do_not_activate_covered_channel_tabs() {
    let mut h = Harness::new(192, &[("#desk", "#desk"), ("#team", "#team")], &["one.txt"]);

    // The compact staged chip overlaps the channel rail (66..110).
    // Tapping the chip body must not select the channel tab underneath.
    h.click(320.0, 104.0);
    assert!(
        h.chosen.borrow().is_empty(),
        "chip body tap reached channel rail: {:?}",
        h.chosen.borrow()
    );
    assert!(h.removed.borrow().is_empty());

    // A disabled remove control must still be covered by the chip pointer shield.
    h.view.set_chat_draft_editable(false);
    h.runtime.settle();
    h.click(365.0, 104.0);
    assert!(
        h.removed.borrow().is_empty() && h.chosen.borrow().is_empty(),
        "disabled remove target leaked a tap: removed {:?}, chosen {:?}",
        h.removed.borrow(),
        h.chosen.borrow()
    );
    h.view.set_chat_draft_editable(true);
    h.runtime.settle();

    // The remove control still receives its tap when enabled.
    h.click(365.0, 104.0);
    assert_eq!(h.removed.borrow().as_slice(), ["key-0"]);

    // The rail remains reachable outside the floating chip.
    h.click(300.0, 86.0);
    assert_eq!(h.chosen.borrow().as_slice(), ["#team"]);
}

fn delivery_note_and_discard_stay_reachable_with_staged_chips() {
    let mut h = Harness::new(264, CHANNELS, &["one.txt", "two.txt", "three.txt"]);
    let draft = "word ".repeat(100);
    h.set_draft(&draft);
    h.view.set_chat_post_status("Upload failed".into());
    h.view.set_chat_can_discard(true);
    h.runtime.settle();

    // With the note reserved, the 48px note stays visible at y = 0..48 and
    // floating chips occupy one compact row above the editor. This fixture
    // records the Discard callback and keeps the draft, so verify callback
    // reachability plus continued typing rather than a cleared draft.
    h.click(322.0, 24.0);
    assert_eq!(h.discarded.get(), 1);

    h.click(82.0, 180.0);
    h.type_key("q");
    assert!(
        h.edits
            .borrow()
            .last()
            .is_some_and(|text| text.len() == draft.len() + 1 && text.contains('q')),
        "typing after the Discard tap must still reach the editor: {:?}",
        h.edits.borrow()
    );
}

fn channel_menu_overlays_staged_chips_and_stays_usable() {
    let mut h = Harness::new(
        372,
        &[
            ("#desk", "#desk"),
            ("#team", "#team"),
            ("#coordinator", "#coordinator"),
            ("#random", "#random"),
        ],
        &["one.txt", "two.txt"],
    );
    h.set_draft(&"word ".repeat(100));

    // The overflow menu overlays the disabled composer/attached chips instead
    // of relying on collapsing the now-removed disclosure pill.
    h.click(350.0, 88.0);
    h.click(280.0, 135.0);
    assert_eq!(h.chosen.borrow().as_slice(), ["#desk"]);
}

fn post_attachment_lists_are_collapsed_by_default_and_fit_narrow_widths() {
    for width in [393, 280] {
        // Tall enough that expanding the first post does not auto-follow and
        // shift the computed post positions used below.
        let mut h = Harness::new_at(width, 800, CHANNELS, &[]);
        h.set_history(vec![
            post(
                "post-with-files",
                "Mobile design",
                vec![
                    attachment("a1", "design-notes.txt", "Composer notes", "18 KB"),
                    attachment("a2", "mobile-review.md", "Checklist", "6 KB"),
                ],
            ),
            post("post-plain", "Native review", Vec::new()),
            post(
                "post-third",
                "Build shell",
                vec![attachment("b1", "build.log", "Build output", "4 KB")],
            ),
        ]);

        // The post disclosure is collapsed by default: no attachment card can
        // receive a tap and no hidden thumbnail reports itself visible.
        h.click(54.0, 225.0);
        assert!(h.opened.borrow().is_empty());
        assert!(
            h.image_visibility
                .borrow()
                .iter()
                .all(|entry| !entry.ends_with("=true")),
            "collapsed thumbnails reported visible: {:?}",
            h.image_visibility.borrow()
        );

        h.click(78.0, 168.0);
        h.click(54.0, 225.0);
        assert_eq!(
            h.opened.borrow().as_slice(),
            ["post-with-files:a1"],
            "expanded attachments should expose their card at {width}px"
        );
        assert!(
            h.image_visibility
                .borrow()
                .iter()
                .any(|entry| entry == "post-with-files:a1=true"),
            "expanded thumbnail should be observed: {:?}",
            h.image_visibility.borrow()
        );

        h.click(78.0, 168.0);
        h.click(54.0, 225.0);
        assert_eq!(
            h.opened.borrow().len(),
            1,
            "collapsed attachments must not accept taps at {width}px"
        );
        assert_eq!(
            h.image_visibility
                .borrow()
                .iter()
                .rev()
                .find(|entry| entry.starts_with("post-with-files:a1="))
                .map(String::as_str),
            Some("post-with-files:a1=false"),
            "collapsing must withdraw thumbnail visibility"
        );

        // The post without attachments must not add an empty disclosure row:
        // the following post's header and thumbnail stay at their plain-post
        // layout positions (header center 281, thumbnail center 338).
        h.click(78.0, 281.0);
        h.click(54.0, 338.0);
        assert!(
            h.opened
                .borrow()
                .iter()
                .any(|entry| entry == "post-third:b1"),
            "plain post shifted the following disclosure at {width}px: {:?}",
            h.opened.borrow()
        );
    }
}

fn inline_preview_reveal_opens_collapsed_post_disclosure() {
    let mut h = Harness::new(800, CHANNELS, &[]);
    h.set_history(vec![post(
        "post-with-files",
        "Mobile design",
        vec![
            attachment("a1", "design-notes.txt", "Composer notes", "18 KB"),
            attachment("a2", "mobile-review.md", "Checklist", "6 KB"),
        ],
    )]);
    h.click(54.0, 225.0);
    assert!(h.opened.borrow().is_empty());

    h.view.set_chat_preview(ChatPreview {
        post: "post-with-files".into(),
        attachment: "a1".into(),
        busy: true,
        saving: false,
        status: SharedString::default(),
        raster: slint::Image::default(),
    });
    h.view
        .invoke_reveal_chat_preview("post-with-files".into(), "a1".into());
    h.runtime.settle();
    h.click(54.0, 225.0);
    assert_eq!(h.opened.borrow().as_slice(), ["post-with-files:a1"]);

    // Collapsing while the preview is still loading cancels the pending
    // reveal, closes the active preview, and later completion must not reopen.
    h.click(78.0, 168.0);
    assert_eq!(
        h.previewed.borrow().as_slice(),
        ["post-with-files:a1"],
        "collapsing must close the matching active preview"
    );
    h.view.set_chat_preview(ChatPreview {
        post: "post-with-files".into(),
        attachment: "a1".into(),
        busy: false,
        saving: false,
        status: SharedString::default(),
        raster: slint::Image::default(),
    });
    h.runtime.settle();
    h.click(54.0, 225.0);
    assert_eq!(
        h.opened.borrow().as_slice(),
        ["post-with-files:a1"],
        "preview completion must not reopen a manually collapsed disclosure"
    );
}

fn disclosure_expansion_preserves_reading_anchor() {
    let mut h = Harness::new(300, CHANNELS, &[]);
    h.set_history(vec![post(
        "post-with-files",
        "Mobile design",
        vec![
            attachment("a1", "design-notes.txt", "Composer notes", "18 KB"),
            attachment("a2", "mobile-review.md", "Checklist", "6 KB"),
        ],
    )]);
    h.runtime.settle();
    assert_eq!(h.view.get_chat_anchor(), 0.0);

    h.click(78.0, 168.0);
    h.runtime.advance(400);
    h.runtime.settle();
    assert_eq!(
        h.view.get_chat_anchor(),
        0.0,
        "expanding a visible earlier disclosure must not follow the new thread bottom"
    );
}

fn transient_post_toast_lifecycle_and_layout() {
    let mut h = Harness::new(480, CHANNELS, &[]);
    let baseline = h.render();
    let composer_start = (480 - 12 - 56) * 393;
    let composer_end = composer_start + 56 * 393;
    let baseline_composer = baseline[composer_start..composer_end].to_vec();
    let toast_start = 356 * 393;
    let toast_end = 396 * 393;
    let baseline_toast = baseline[toast_start..toast_end].to_vec();

    h.show_toast("Message sent");
    h.runtime.advance(16);
    h.runtime.settle();
    let shown = h.render();
    assert_ne!(
        baseline_toast,
        shown[toast_start..toast_end],
        "message sent toast should paint above the composer"
    );
    assert_eq!(
        baseline_composer,
        shown[composer_start..composer_end],
        "toast must not move or cover the composer"
    );

    // Typing remains usable while the toast overlay is visible.
    h.click(120.0, 440.0);
    h.type_key("x");
    assert_eq!(h.edits.borrow().as_slice(), ["x"]);
    let still = h.render();
    assert_ne!(
        baseline_toast,
        still[toast_start..toast_end],
        "toast must remain until its lifetime expires"
    );

    h.runtime.advance(1600);
    h.runtime.settle();
    assert_eq!(h.dismissed.get(), 1);
    assert_eq!(h.view.get_chat_post_toast().as_str(), "");
    assert_eq!(
        baseline_toast,
        h.render()[toast_start..toast_end],
        "auto-dismissed toast must leave no residue"
    );

    h.show_toast("Message sent");
    h.runtime.advance(16);
    h.runtime.settle();
    assert_ne!(baseline_toast, h.render()[toast_start..toast_end]);
    h.click(315.0, 376.0);
    assert_eq!(h.dismissed.get(), 2);
    assert_eq!(baseline_toast, h.render()[toast_start..toast_end]);
    h.runtime.advance(3000);
    h.runtime.settle();
    assert_eq!(h.dismissed.get(), 2);

    h.show_toast("Message sent");
    h.runtime.advance(16);
    h.runtime.settle();
    assert_ne!(baseline_toast, h.render()[toast_start..toast_end]);
    h.view.set_chat_post_toast(Default::default());
    h.runtime.advance(16);
    h.runtime.settle();
    assert_eq!(h.dismissed.get(), 2);
    assert_eq!(baseline_toast, h.render()[toast_start..toast_end]);
    h.runtime.advance(3000);
    h.runtime.settle();
    assert_eq!(h.dismissed.get(), 2);

    // A notification arriving while the previous one is visible restarts the
    // full lifetime even when its text is identical.
    let before = h.dismissed.get();
    h.show_toast("Message sent");
    h.runtime.advance(16);
    h.runtime.advance(1200);
    assert_eq!(h.dismissed.get(), before);
    h.show_toast("Message sent");
    h.runtime.advance(16);
    h.runtime.advance(1500);
    assert_eq!(
        h.dismissed.get(),
        before,
        "a successive notification must restart its lifetime"
    );
    h.runtime.advance(1000);
    assert_eq!(h.dismissed.get(), before + 1);
    h.runtime.settle();

    drop(h);
    // With the channel menu open, an exposed toast body must not swallow the
    // outside tap that closes the menu.
    let mut menu = Harness::new(
        372,
        &[
            ("#desk", "#desk"),
            ("#team", "#team"),
            ("#coordinator", "#coordinator"),
            ("#random", "#random"),
        ],
        &["one.txt", "two.txt"],
    );
    menu.show_toast("Message sent");
    menu.runtime.advance(16);
    menu.runtime.settle();
    let toast_baseline = menu.render();
    menu.click(350.0, 88.0);
    assert_ne!(menu.render(), toast_baseline, "channel menu should open");
    menu.click(80.0, 206.0);
    assert_eq!(
        menu.render(),
        toast_baseline,
        "toast body must not intercept the channel-menu dismissal tap"
    );
}
