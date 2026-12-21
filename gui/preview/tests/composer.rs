#![cfg(target_os = "linux")]

mod common;
mod fixture {
    include!(concat!(env!("OUT_DIR"), "/composer-fixture.rs"));

    use crate::common::Runtime;
    use slint::platform::WindowEvent;
    use slint::{LogicalPosition, ModelRc, PhysicalSize, Rgb8Pixel, VecModel};

    const WINDOW_W: u32 = 430;
    const WINDOW_H: u32 = 600;
    const BOTTOM_MARGIN: f32 = 12.0;
    const PAD_LEFT: f32 = 20.0;
    const PAD_Y: f32 = 6.0;

    struct Harness {
        fixture: ComposerFixture,
        runtime: Runtime,
        pixels: Vec<Rgb8Pixel>,
    }

    impl Harness {
        fn new() -> Self {
            let runtime = Runtime::new();
            let fixture = ComposerFixture::new().unwrap();
            fixture.set_composer_width(369.0);
            runtime
                .surface
                .set_size(PhysicalSize::new(WINDOW_W, WINDOW_H));
            fixture.show().unwrap();
            let mut harness = Self {
                fixture,
                runtime,
                pixels: vec![Rgb8Pixel::new(0, 0, 0); (WINDOW_W * WINDOW_H) as usize],
            };
            harness.advance(400);
            harness
        }

        fn advance(&mut self, ms: u64) {
            self.runtime.advance(ms);
            self.runtime.surface.draw_if_needed(|renderer| {
                let _ = renderer.render(&mut self.pixels, WINDOW_W as usize);
            });
        }

        fn settle(&mut self) {
            for _ in 0..30 {
                self.advance(16);
            }
        }

        /// Replaces the draft and renders only the edit frame.
        fn set_text_now(&mut self, text: &str) {
            self.fixture.set_text(text.into());
            self.advance(0);
        }

        fn set_text(&mut self, text: &str) {
            self.set_text_now(text);
            self.settle();
        }

        /// Stages files and renders only the first frame.
        fn stage_files(&mut self, names: &[&str]) {
            let rows = names
                .iter()
                .enumerate()
                .map(|(index, name)| DraftFileRow {
                    key: format!("key-{index}").into(),
                    name: (*name).into(),
                    glyph: String::new().into(),
                })
                .collect::<Vec<_>>();
            self.fixture.set_files(ModelRc::new(VecModel::from(rows)));
            self.advance(0);
        }

        fn set_files(&mut self, names: &[&str]) {
            self.stage_files(names);
            self.settle();
        }

        fn composer_left(&self) -> f32 {
            12.0
        }

        fn composer_top(&self) -> f32 {
            WINDOW_H as f32 - BOTTOM_MARGIN - self.fixture.get_composer_height()
        }

        fn editor_left(&self) -> f32 {
            self.composer_left() + PAD_LEFT
        }

        fn editor_top(&self) -> f32 {
            WINDOW_H as f32 - BOTTOM_MARGIN - PAD_Y - self.fixture.get_editor_height()
        }

        fn editor_bottom(&self) -> f32 {
            WINDOW_H as f32 - BOTTOM_MARGIN - PAD_Y
        }

        fn tap(&mut self, x: f32, y: f32) {
            self.runtime.click(self.fixture.window(), x, y);
            self.advance(0);
        }

        fn focus_editor(&mut self) {
            let x = self.editor_left() + self.fixture.get_editor_width() / 2.0;
            let y = self.editor_top() + self.fixture.get_editor_height() / 2.0;
            self.tap(x, y);
            assert!(self.fixture.get_editor_has_focus(), "editor did not focus");
        }

        fn dispatch_key(&self, text: slint::SharedString) {
            let window = self.fixture.window();
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text });
        }

        fn shift_enter(&mut self) {
            use slint::platform::Key;
            let shift: slint::SharedString = Key::Shift.into();
            self.fixture
                .window()
                .dispatch_event(WindowEvent::KeyPressed {
                    text: shift.clone(),
                });
            self.dispatch_key(Key::Return.into());
            self.fixture
                .window()
                .dispatch_event(WindowEvent::KeyReleased { text: shift });
            self.advance(16);
        }

        /// Height of one laid-out line, derived from a one-line draft.
        fn line_height(&mut self) -> f32 {
            let text = self.fixture.get_text();
            self.set_text("x");
            let line = self.fixture.get_draft_height();
            self.set_text(text.as_str());
            line
        }

        /// The box hugs the draft (or the minimum) exactly and never clips it.
        fn assert_hugs_draft(&self) {
            let draft = self.fixture.get_draft_height();
            let expected = (draft + 2.0 * PAD_Y).clamp(
                self.fixture.get_min_draft_height(),
                self.fixture
                    .get_max_draft_height()
                    .max(self.fixture.get_min_draft_height()),
            );
            assert!(
                (self.fixture.get_box_height() - expected).abs() < 0.5,
                "box {} should hug draft {draft} (expected {expected})",
                self.fixture.get_box_height()
            );
            assert!(
                (self.fixture.get_editor_height() - (expected - 2.0 * PAD_Y)).abs() < 0.5,
                "editor viewport {} out of step with box {expected}",
                self.fixture.get_editor_height()
            );
            self.assert_no_clipped_draft();
        }

        /// Dark (glyph) pixels in one row of the editor column, ignoring the caret.
        fn ink(&self, y: usize) -> usize {
            let x0 = (self.editor_left() + 2.0) as usize;
            let x1 = (self.editor_left() + self.fixture.get_editor_width() - 2.0) as usize;
            (x0..x1)
                .filter(|&x| {
                    let pixel = self.pixels[y * WINDOW_W as usize + x];
                    u32::from(pixel.r) + u32::from(pixel.g) + u32::from(pixel.b) < 450
                })
                .count()
        }

        /// Text is painted, and no glyph is cut by the selected viewport edges.
        fn assert_edges_clean(&self, top_edge: bool, bottom_edge: bool) {
            let top = self.editor_top().ceil() as usize;
            let bottom = self.editor_bottom().floor() as usize - 1;
            assert!(
                (top..=bottom).any(|y| self.ink(y) >= 3),
                "no draft text painted in the editor viewport"
            );
            assert!(
                !top_edge || self.ink(top) < 3,
                "a draft line is clipped at the viewport top: ink {}",
                self.ink(top)
            );
            assert!(
                !bottom_edge || self.ink(bottom) < 3,
                "a draft line is clipped at the viewport bottom: ink {}",
                self.ink(bottom)
            );
        }

        /// A non-scrolled draft has no glyph cut by either viewport edge.
        fn assert_ink_inside(&self) {
            self.assert_edges_clean(true, true);
        }

        fn press_key(&mut self, key: slint::platform::Key) {
            self.dispatch_key(key.into());
            self.advance(16);
        }

        fn type_text(&mut self, text: &str) {
            for character in text.chars() {
                self.dispatch_key(character.to_string().into());
                self.advance(16);
            }
        }

        fn wheel(&mut self, x: f32, y: f32, delta_y: f32) {
            self.runtime.wheel(self.fixture.window(), x, y, delta_y);
            self.advance(0);
        }

        fn remove_chip(&mut self, row: usize, scroll_offset: f32) {
            let x = self.composer_left() + self.fixture.get_current_width() - 16.0;
            let y = self.composer_top() + row as f32 * 28.0 + 1.0 + 13.0 + scroll_offset;
            self.tap(x, y);
            self.settle();
        }

        fn assert_no_clipped_draft(&self) {
            let draft = self.fixture.get_draft_height();
            let available = self.fixture.get_editor_height() + self.fixture.get_scroll_overflow();
            assert!(
                available + 0.5 >= draft,
                "available editor height {available} clips draft height {draft} (overflow {}, overflow-height {})",
                self.fixture.get_overflowing(),
                self.fixture.get_scroll_overflow(),
            );
            let scroll_y = self.fixture.get_scroll_y();
            let overflow = self.fixture.get_scroll_overflow();
            assert!(
                scroll_y <= 0.01 && scroll_y >= -overflow - 0.5,
                "scroll offset {scroll_y} outside [{} , 0]",
                -overflow
            );
            if !self.fixture.get_overflowing() {
                assert_eq!(scroll_y, 0.0, "non-overflowing draft should stay at rest");
            }
        }
    }

    // Shape of the #316 report: a wrapping first paragraph and a second one.
    const TWO_PARAGRAPHS: &str =
        "A first paragraph long enough to wrap beside the actions\nThen a second one";

    fn box_hugs_wrapped_and_explicit_lines_without_excess_space() {
        let mut h = Harness::new();
        let line = h.line_height();
        let editor_width = h.fixture.get_editor_width();

        h.set_text("");
        assert_eq!(h.fixture.get_box_height(), 56.0);
        h.assert_hugs_draft();

        // #316: two paragraphs hug their lines without a
        // reserved action column height.
        h.set_text(TWO_PARAGRAPHS);
        assert!(h.fixture.get_draft_height() >= 2.0 * (line - 1.0));
        h.assert_hugs_draft();
        h.assert_ink_inside();
        assert!(h.fixture.get_box_height() <= 3.0 * line + 2.0 * PAD_Y + 0.5);

        // Each further line grows the box by exactly one line, never more.
        h.set_text("");
        let mut previous = h.fixture.get_box_height();
        for lines in 1..=9 {
            let draft = (0..lines)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n");
            h.set_text(&draft);
            h.assert_hugs_draft();
            let height = h.fixture.get_box_height();
            assert!(height >= previous, "{lines} lines shrank the box");
            if previous > 56.0 && height < 168.0 {
                assert!(
                    (height - previous - line).abs() < 1.5,
                    "{lines} lines grew {previous} -> {height}, line {line}"
                );
            }
            assert_eq!(
                h.fixture.get_editor_width(),
                editor_width,
                "editor column must not reflow"
            );
            if !h.fixture.get_overflowing() {
                h.assert_ink_inside();
            }
            previous = height;
        }

        // Soft-wrapped prose grows like explicit lines.
        h.set_text(
            "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen",
        );
        assert!(h.fixture.get_draft_height() > 1.5 * line);
        h.assert_hugs_draft();
        h.assert_ink_inside();

        // Unbroken tokens wrap rather than widen the editor.
        h.set_text(&"x".repeat(600));
        assert_eq!(h.fixture.get_box_height(), 168.0);
        assert!(h.fixture.get_overflowing());
        assert_eq!(h.fixture.get_editor_width(), editor_width);
        h.assert_hugs_draft();

        // Clearing (as after a send) resets height, overflow and scroll.
        h.set_text("");
        assert_eq!(h.fixture.get_box_height(), 56.0);
        assert!(!h.fixture.get_overflowing());
        assert_eq!(h.fixture.get_scroll_y(), 0.0);
        h.assert_hugs_draft();

        // Terminal composer without attachments: same rules, wider column.
        h.fixture.set_supports_attachments(false);
        h.set_text("quick gyp\njump lazy\nbrown fox\nstays whole");
        assert!(h.fixture.get_editor_width() > editor_width);
        h.assert_hugs_draft();
        h.assert_ink_inside();
    }

    fn size_changes_apply_on_the_first_frame() {
        let mut h = Harness::new();
        let tall = (0..5)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        for text in [tall.as_str(), "", tall.as_str(), "short"] {
            h.set_text_now(text);
            h.assert_hugs_draft();
            let first = (h.fixture.get_composer_height(), h.fixture.get_box_height());
            if !h.fixture.get_overflowing() {
                h.assert_ink_inside();
            }
            h.settle();
            assert_eq!(
                (h.fixture.get_composer_height(), h.fixture.get_box_height()),
                first,
                "size kept moving after the edit frame ({text:?})"
            );
        }
    }

    fn trailing_newline_and_caret_line_are_reserved_while_typing() {
        let mut h = Harness::new();
        let line = h.line_height();
        h.set_text("");
        h.focus_editor();
        h.type_text("first line");
        h.shift_enter();
        assert_eq!(h.fixture.get_text(), "first line\n");
        assert!(h.fixture.get_draft_height() >= 2.0 * (line - 1.0));
        h.type_text("second");
        h.shift_enter();
        h.shift_enter();
        assert_eq!(h.fixture.get_text(), "first line\nsecond\n\n");
        assert!(
            h.fixture.get_draft_height() >= 4.0 * (line - 1.0),
            "caret on the fourth line must be inside the box: {}",
            h.fixture.get_draft_height()
        );
        h.assert_hugs_draft();
        h.assert_ink_inside();
        h.press_key(slint::platform::Key::Backspace);
        h.press_key(slint::platform::Key::Backspace);
        h.settle();
        assert_eq!(h.fixture.get_text(), "first line\nsecond");
        h.assert_hugs_draft();
        h.assert_ink_inside();

        // Plain Enter submits instead of inserting a newline.
        let submitted = std::rc::Rc::new(std::cell::Cell::new(0));
        let counter = submitted.clone();
        h.fixture.on_submit(move || counter.set(counter.get() + 1));
        h.press_key(slint::platform::Key::Return);
        assert_eq!(submitted.get(), 1);
        assert_eq!(h.fixture.get_text(), "first line\nsecond");

        // In a tall box the send action is hit-testable at the bottom edge.
        h.set_text("one\ntwo\nthree\nfour\nfive");
        assert!(h.fixture.get_box_height() > 90.0);
        let send_x = h.composer_left() + h.fixture.get_current_width() - 6.0 - 22.0;
        let send_y = h.editor_bottom() - 22.0 + PAD_Y;
        h.tap(send_x, send_y);
        assert_eq!(
            submitted.get(),
            2,
            "bottom-aligned send button did not activate"
        );
    }

    fn long_drafts_cap_scroll_and_follow_the_caret() {
        let mut h = Harness::new();
        let long_draft =
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu ".repeat(7);
        h.set_text_now(long_draft.as_str());
        assert!(h.fixture.get_overflowing());
        assert_eq!(h.fixture.get_box_height(), 168.0);
        assert_eq!(h.fixture.get_editor_height(), 168.0 - 2.0 * PAD_Y);
        h.assert_hugs_draft();

        // IME inset / rotation: a smaller maximum clamps and scrolls, then restores.
        h.fixture.set_max_draft_height(104.0);
        h.advance(0);
        assert_eq!(h.fixture.get_box_height(), 104.0);
        h.assert_hugs_draft();
        h.fixture.set_max_draft_height(40.0);
        h.advance(0);
        assert_eq!(
            h.fixture.get_box_height(),
            56.0,
            "the minimum wins over a tiny maximum"
        );
        h.assert_hugs_draft();
        h.fixture.set_max_draft_height(168.0);
        h.advance(0);
        assert_eq!(h.fixture.get_box_height(), 168.0);
        h.assert_hugs_draft();

        let wide_editor = h.fixture.get_editor_width();
        h.fixture.set_composer_width(296.0);
        h.settle();
        assert!(h.fixture.get_editor_width() < wide_editor);
        h.assert_hugs_draft();
        h.fixture.set_composer_width(369.0);
        h.settle();

        // Caret reveal follows the caret to both ends.
        h.focus_editor();
        let overflow = h.fixture.get_scroll_overflow();
        assert!(overflow > 0.0);
        for _ in 0..40 {
            h.press_key(slint::platform::Key::DownArrow);
        }
        h.press_key(slint::platform::Key::End);
        assert!(
            h.fixture.get_scroll_y() <= -overflow + 1.0,
            "caret at end should reveal the last line: {} / {}",
            h.fixture.get_scroll_y(),
            -overflow
        );
        h.assert_no_clipped_draft();
        h.assert_edges_clean(false, true);
        // Typing new lines at the end of a capped draft keeps the caret visible.
        h.shift_enter();
        h.type_text("tail");
        let overflow = h.fixture.get_scroll_overflow();
        assert!(
            h.fixture.get_scroll_y() <= -overflow + 1.0,
            "new line at the cap must stay revealed"
        );
        h.assert_hugs_draft();

        for _ in 0..40 {
            h.press_key(slint::platform::Key::UpArrow);
        }
        h.press_key(slint::platform::Key::Home);
        assert!(
            h.fixture.get_scroll_y() >= -1.0,
            "caret at start should scroll to the top"
        );
        h.assert_no_clipped_draft();
        h.assert_edges_clean(true, false);

        // A tap on a visible line at a nonzero scroll offset places the caret there.
        let numbered = (0..12)
            .map(|index| format!("line{index:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        h.set_text(&numbered);
        h.focus_editor();
        for _ in 0..12 {
            h.press_key(slint::platform::Key::DownArrow);
        }
        h.press_key(slint::platform::Key::End);
        h.settle();
        let numbered_overflow = h.fixture.get_scroll_overflow();
        assert!(numbered_overflow > 1.0);
        assert!(h.fixture.get_scroll_y() <= -numbered_overflow + 1.0);
        let center = LogicalPosition::new(
            h.editor_left() + h.fixture.get_editor_width() / 2.0,
            h.editor_top() + h.fixture.get_editor_height() / 2.0,
        );
        let mut intermediate = None;
        for _ in 0..8 {
            h.wheel(center.x, center.y, 16.0);
            let scroll_y = h.fixture.get_scroll_y();
            if scroll_y > -numbered_overflow + 1.0 && scroll_y < -1.0 {
                intermediate = Some(scroll_y);
                break;
            }
        }
        let scroll_y = intermediate.expect("wheel should leave an intermediate scroll offset");
        let line_height = h.fixture.get_draft_height() / 12.0;
        let target_line = ((-scroll_y / line_height).ceil() as usize + 1).min(11);
        let tap_y = h.editor_top() + (target_line as f32 + 0.5) * line_height + scroll_y;
        h.tap(h.editor_left() + 20.0, tap_y);
        h.type_text("Z");
        let after_tap = h.fixture.get_text().to_string();
        let inserted = after_tap.find('Z').expect("typed character missing");
        let line_start = numbered
            .match_indices('\n')
            .nth(target_line - 1)
            .map(|(i, _)| i + 1)
            .unwrap();
        let line_end = numbered
            .match_indices('\n')
            .nth(target_line)
            .map(|(i, _)| i)
            .unwrap_or(numbered.len());
        assert!(
            inserted > line_start && inserted <= line_end,
            "tap at scroll {scroll_y} must place the caret in line {target_line}"
        );

        // Wheel scrolling clamps at both ends.
        for _ in 0..8 {
            h.wheel(center.x, center.y, 80.0);
        }
        assert!(h.fixture.get_scroll_y() >= -1.0);
        for _ in 0..8 {
            h.wheel(center.x, center.y, -80.0);
        }
        assert!(h.fixture.get_scroll_y() <= -h.fixture.get_scroll_overflow() + 1.0);
        h.assert_no_clipped_draft();
    }

    fn attachment_chips_float_without_moving_the_draft() {
        let mut h = Harness::new();
        let long_draft =
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu ".repeat(14);

        // #316: a chip plus a draft ending in a new line keeps every line whole.
        h.set_files(&["capture-0001.png"]);
        h.focus_editor();
        h.type_text("Please have a look at the attached capture");
        h.shift_enter();
        h.type_text("first: [Image 1]");
        h.shift_enter();
        h.assert_hugs_draft();
        h.assert_ink_inside();
        assert!(
            h.fixture.get_box_height() > 56.0,
            "three lines need more than the minimum"
        );

        h.set_text("short draft");
        h.set_files(&[]);
        let short_box = h.fixture.get_box_height();
        let short_editor = (h.fixture.get_editor_width(), h.fixture.get_editor_height());

        // Chips change the layout on the first frame, then only fade in.
        h.stage_files(&["one.txt", "two.txt"]);
        let panel = h.fixture.get_attachments_height();
        assert!(
            (panel - (2.0 * 28.0 + 6.0)).abs() < 0.5,
            "two chips, got {panel}"
        );
        h.settle();
        assert_eq!(
            h.fixture.get_attachments_height(),
            panel,
            "chip layout must not animate"
        );
        assert_eq!(h.fixture.get_box_height(), short_box);
        assert_eq!(
            (h.fixture.get_editor_width(), h.fixture.get_editor_height()),
            short_editor
        );
        assert!((h.fixture.get_composer_height() - short_box - panel).abs() < 0.5);
        h.set_files(&[]);
        assert_eq!(h.fixture.get_attachments_height(), 0.0);

        // Chips on an overflowing, scrolled draft do not touch its scroll state.
        h.set_text(&long_draft);
        let base = (
            h.fixture.get_editor_width(),
            h.fixture.get_editor_height(),
            h.fixture.get_draft_height(),
            h.fixture.get_scroll_overflow(),
        );
        h.focus_editor();
        for _ in 0..60 {
            h.press_key(slint::platform::Key::DownArrow);
        }
        h.press_key(slint::platform::Key::End);
        let x = h.editor_left() + base.0 / 2.0;
        let y = h.editor_top() + base.1 / 2.0;
        h.wheel(x, y, 10.0);
        let base_scroll = h.fixture.get_scroll_y();
        assert!(base_scroll < -1.0 && base_scroll > -base.3 + 1.0);

        h.set_files(&["design-notes.txt"]);
        let row_y = (h.composer_top() + 13.0) as usize;
        let left_x = (h.composer_left() + 16.0) as usize;
        assert_eq!(
            h.pixels[row_y * WINDOW_W as usize + left_x],
            h.pixels[0],
            "area outside the compact chip must stay transparent"
        );
        assert!((h.fixture.get_attachments_height() - 34.0).abs() < 0.5);
        assert_eq!(
            (
                h.fixture.get_editor_width(),
                h.fixture.get_editor_height(),
                h.fixture.get_draft_height(),
                h.fixture.get_scroll_overflow(),
            ),
            base
        );
        assert_eq!(h.fixture.get_scroll_y(), base_scroll);
        h.assert_no_clipped_draft();

        h.remove_chip(0, 0.0);
        assert_eq!(h.fixture.get_removed_key(), "key-0");
        assert_eq!(h.fixture.get_scroll_y(), base_scroll);

        // Many files cap at three visible rows and scroll to expose the last key.
        let many = [
            "one.txt",
            "two.txt",
            "three.txt",
            "four.txt",
            "five.txt",
            "six.txt",
            "seven.txt",
        ];
        h.set_files(&many);
        assert!((h.fixture.get_attachments_height() - (3.0 * 28.0 + 6.0)).abs() < 0.5);
        h.wheel(h.composer_left() + 100.0, h.composer_top() + 40.0, -1000.0);
        h.settle();
        h.remove_chip(6, -112.0);
        assert_eq!(h.fixture.get_removed_key(), "key-6");

        // Limited height (keyboard up) shows one row, more again once the draft shrinks.
        h.set_files(&[]);
        h.fixture.set_available_height(202.0);
        h.set_files(&["one.txt", "two.txt", "three.txt"]);
        assert!((h.fixture.get_attachments_height() - 34.0).abs() < 0.5);
        h.set_text_now("short draft");
        assert!(
            h.fixture.get_attachments_height() > 34.0,
            "budget follows the box immediately"
        );
        h.fixture.set_available_height(100000.0);

        // Narrow width: chips still float and the editor geometry is unchanged.
        h.fixture.set_composer_width(260.0);
        h.set_files(&[]);
        h.set_text("short draft");
        let narrow = (h.fixture.get_editor_width(), h.fixture.get_editor_height());
        h.set_files(&["fresh.txt"]);
        assert_eq!(
            (h.fixture.get_editor_width(), h.fixture.get_editor_height()),
            narrow
        );
        h.assert_hugs_draft();
    }

    #[test]
    fn composer_sizing_scrolling_and_attachments() {
        box_hugs_wrapped_and_explicit_lines_without_excess_space();
        size_changes_apply_on_the_first_frame();
        trailing_newline_and_caret_line_are_reserved_while_typing();
        long_drafts_cap_scroll_and_follow_the_caret();
        attachment_chips_float_without_moving_the_draft();
    }
}
