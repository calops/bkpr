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

        fn set_text(&mut self, text: &str) {
            self.fixture.set_text(text.into());
            self.settle();
        }

        fn set_files(&mut self, names: &[&str]) {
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

        fn press_key(&mut self, key: slint::platform::Key) {
            let text: slint::SharedString = key.into();
            self.fixture
                .window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            self.fixture
                .window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            self.advance(16);
        }

        fn type_text(&mut self, text: &str) {
            for character in text.chars() {
                let text: slint::SharedString = character.to_string().into();
                self.fixture
                    .window()
                    .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                self.fixture
                    .window()
                    .dispatch_event(WindowEvent::KeyReleased { text });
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

        // Horizontal bands of dark glyph pixels inside the editor viewport.
        fn text_bands(&self) -> Vec<(usize, usize)> {
            let x0 = (self.editor_left() + 2.0) as usize;
            let x1 = (self.editor_left() + self.fixture.get_editor_width() - 2.0) as usize;
            let y0 = (self.editor_top() + 1.0) as usize;
            let y1 = (self.editor_bottom() - 1.0) as usize;
            let stride = WINDOW_W as usize;
            let rows = (y0..y1).filter(|&y| {
                (x0..x1)
                    .filter(|&x| {
                        let pixel = self.pixels[y * stride + x];
                        u32::from(pixel.r) + u32::from(pixel.g) + u32::from(pixel.b) < 450
                    })
                    .count()
                    >= 2
            });
            let mut bands: Vec<(usize, usize)> = Vec::new();
            for y in rows {
                match bands.last_mut() {
                    Some((_, end)) if y <= *end + 3 => *end = y,
                    _ => bands.push((y, y)),
                }
            }
            bands
        }
    }

    #[test]
    fn composer_growth_clamping_scrolling_and_floating_attachments() {
        let mut h = Harness::new();

        // Empty, one-line and wrapped drafts grow without clipping and shrink back.
        assert_eq!(h.fixture.get_composer_height(), 56.0);
        assert!(!h.fixture.get_overflowing());
        assert!(!h.fixture.get_actions_stacked());
        assert_eq!(h.fixture.get_attachments_height(), 0.0);
        h.assert_no_clipped_draft();

        h.set_text("short draft");
        assert_eq!(h.fixture.get_composer_height(), 56.0);
        assert!(!h.fixture.get_overflowing());
        h.assert_no_clipped_draft();

        let two_lines = "one two three four five six seven eight nine ten eleven twelve";
        h.set_text(two_lines);
        assert!(!h.fixture.get_overflowing());
        h.assert_no_clipped_draft();

        let three_lines = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty twentyone";
        let prior_height = h.fixture.get_composer_height();
        h.set_text(three_lines);
        assert!(
            h.fixture.get_composer_height() > prior_height,
            "wrapped draft must grow the composer: {prior_height} -> {}",
            h.fixture.get_composer_height()
        );
        assert!(h.fixture.get_actions_stacked());
        assert!(!h.fixture.get_overflowing());
        h.assert_no_clipped_draft();

        // A large text replacement reserves its target editor height immediately
        // so growth cannot clip lines while the surface animates.
        let long_draft =
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu ".repeat(7);
        h.fixture.set_text(long_draft.as_str().into());
        h.advance(16);
        assert!(h.fixture.get_overflowing());
        assert_eq!(h.fixture.get_editor_height(), 168.0 - 2.0 * PAD_Y);
        h.assert_no_clipped_draft();
        h.settle();
        assert_eq!(h.fixture.get_composer_height(), 168.0);
        assert!(h.fixture.get_scroll_overflow() > 0.0);
        assert!(h.fixture.get_actions_stacked());
        h.assert_no_clipped_draft();

        // Long unbroken tokens wrap and clamp identically to prose.
        let token = "x".repeat(600);
        h.set_text(&token);
        assert_eq!(h.fixture.get_composer_height(), 168.0);
        assert!(h.fixture.get_overflowing());
        h.assert_no_clipped_draft();

        // Removing text shrinks back and clears overflow/scroll.
        h.set_text("short again");
        assert_eq!(h.fixture.get_composer_height(), 56.0);
        assert!(!h.fixture.get_overflowing());
        assert_eq!(h.fixture.get_scroll_overflow(), 0.0);
        assert_eq!(h.fixture.get_scroll_y(), 0.0);
        assert!(
            !h.fixture.get_actions_stacked(),
            "short draft must unstack the actions"
        );
        h.assert_no_clipped_draft();

        // Rendered check: without stacking, a four-line draft fits its box exactly
        // and every rendered line retains its full height.
        h.fixture.set_supports_attachments(false);
        h.settle();
        h.fixture
            .set_text("quick gyp\njump lazy\nbrown fox\nstays whole".into());
        h.advance(16);
        assert!(!h.fixture.get_overflowing());
        assert!(!h.fixture.get_actions_stacked());
        assert!(
            (h.fixture.get_editor_height() - h.fixture.get_draft_height()).abs() < 1.0,
            "non-stacked box should hug its wrapped lines"
        );
        let bands = h.text_bands();
        assert_eq!(
            bands.len(),
            4,
            "expected four visible text lines, got {bands:?}"
        );
        let first_height = bands[0].1 - bands[0].0;
        let last_height = bands[3].1 - bands[3].0;
        assert!(
            last_height + 3 >= first_height && first_height + 3 >= last_height,
            "last rendered line is clipped on the growth frame: bands {bands:?}"
        );
        h.assert_no_clipped_draft();
        h.settle();
        h.fixture.set_supports_attachments(true);
        h.set_text("");
        h.settle();

        // Wrapped prose crossing the stacking threshold renders complete lines
        // on the growth frame; unstacking does not clip the shorter draft.
        h.fixture.set_text(three_lines.into());
        h.advance(16);
        assert!(h.fixture.get_actions_stacked());
        h.assert_no_clipped_draft();
        let wrapped_bands = h.text_bands();
        assert!(
            wrapped_bands.len() >= 3,
            "expected wrapped lines while stacking, got {wrapped_bands:?}"
        );
        let first_wrapped = wrapped_bands[0].1 - wrapped_bands[0].0;
        assert!(
            wrapped_bands.iter().all(|(top, bottom)| {
                let height = bottom - top;
                height + 3 >= first_wrapped && first_wrapped + 3 >= height
            }),
            "stacking growth frame clipped a wrapped line: {wrapped_bands:?}"
        );
        h.settle();
        h.fixture.set_text("short draft".into());
        h.advance(16);
        h.assert_no_clipped_draft();
        let shrink_bands = h.text_bands();
        assert_eq!(
            shrink_bands.len(),
            1,
            "short unstacking draft: {shrink_bands:?}"
        );
        h.settle();
        assert!(!h.fixture.get_actions_stacked());
        h.assert_no_clipped_draft();

        // IME inset / rotation resize: a smaller maximum clamps and scrolls, then restores.
        h.set_text(&long_draft);
        h.fixture.set_max_draft_height(104.0);
        h.settle();
        assert_eq!(h.fixture.get_composer_height(), 104.0);
        assert!(h.fixture.get_overflowing());
        assert_eq!(h.fixture.get_editor_height(), 92.0);
        h.assert_no_clipped_draft();
        h.fixture.set_max_draft_height(168.0);
        h.settle();
        assert_eq!(h.fixture.get_composer_height(), 168.0);
        h.assert_no_clipped_draft();

        let wide_editor = h.fixture.get_editor_width();
        h.fixture.set_composer_width(296.0);
        h.settle();
        assert!(h.fixture.get_editor_width() < wide_editor);
        assert_eq!(h.fixture.get_composer_height(), 168.0);
        h.assert_no_clipped_draft();
        h.fixture.set_composer_width(369.0);
        h.settle();

        // Max-height scrolling: caret reveal follows the caret to both ends.
        h.set_text(&long_draft);
        h.focus_editor();
        let overflow = h.fixture.get_scroll_overflow();
        assert!(overflow > 0.0);
        h.press_key(slint::platform::Key::End);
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

        for _ in 0..40 {
            h.press_key(slint::platform::Key::UpArrow);
        }
        h.press_key(slint::platform::Key::Home);
        assert!(
            h.fixture.get_scroll_y() >= -1.0,
            "caret at start should scroll to the top: {}",
            h.fixture.get_scroll_y()
        );
        h.assert_no_clipped_draft();

        // A mouse tap on a visible line at a nonzero scroll offset places the
        // caret in that exact newline-delimited line.
        let numbered = (0..12)
            .map(|index| format!("line{index:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        h.set_text(&numbered);
        h.focus_editor();
        h.press_key(slint::platform::Key::End);
        for _ in 0..12 {
            h.press_key(slint::platform::Key::DownArrow);
        }
        h.press_key(slint::platform::Key::End);
        h.settle();
        let numbered_overflow = h.fixture.get_scroll_overflow();
        assert!(numbered_overflow > 1.0);
        assert!(
            h.fixture.get_scroll_y() <= -numbered_overflow + 1.0,
            "end of numbered draft should scroll to the bottom"
        );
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
        assert!(tap_y > h.editor_top() && tap_y < h.editor_top() + h.fixture.get_editor_height());
        h.tap(h.editor_left() + 20.0, tap_y);
        h.type_text("Z");
        let after_tap = h.fixture.get_text().to_string();
        let inserted = after_tap
            .find('Z')
            .expect("typed character missing after tapping the scrolled draft");
        assert_eq!(after_tap.len(), numbered.len() + 1);
        let line_start = if target_line == 0 {
            0
        } else {
            numbered
                .match_indices('\n')
                .nth(target_line - 1)
                .map(|(index, _)| index + 1)
                .unwrap()
        };
        let line_end = numbered
            .match_indices('\n')
            .nth(target_line)
            .map(|(index, _)| index)
            .unwrap_or(numbered.len());
        assert!(
            inserted > line_start && inserted <= line_end,
            "tap at scroll {scroll_y} must place the caret in line {target_line}: {line_start}..{line_end}, inserted at {inserted}"
        );
        h.press_key(slint::platform::Key::Backspace);
        h.set_text(&long_draft);
        h.focus_editor();

        for _ in 0..40 {
            h.press_key(slint::platform::Key::DownArrow);
        }
        h.press_key(slint::platform::Key::End);
        assert!(
            h.fixture.get_scroll_y() <= -overflow + 1.0,
            "caret back at end should reveal the last line: {} / {}",
            h.fixture.get_scroll_y(),
            -overflow
        );

        // Wheel scrolling clamps at both ends; touch drag is exercised on Android.
        let center = LogicalPosition::new(
            h.editor_left() + h.fixture.get_editor_width() / 2.0,
            h.editor_top() + h.fixture.get_editor_height() / 2.0,
        );
        for _ in 0..8 {
            h.wheel(center.x, center.y, 80.0);
        }
        assert!(
            h.fixture.get_scroll_y() >= -1.0,
            "scrolling up must clamp at the top: {}",
            h.fixture.get_scroll_y()
        );
        for _ in 0..8 {
            h.wheel(center.x, center.y, -80.0);
        }
        assert!(
            h.fixture.get_scroll_y() <= -overflow + 1.0,
            "scrolling down must reach the bottom: {} / {}",
            h.fixture.get_scroll_y(),
            -overflow
        );
        h.assert_no_clipped_draft();

        // Short side-by-side drafts keep their action layout and editor geometry
        // while staged chips float directly above the box without a disclosure pill.
        h.set_text("short draft");
        let short_height = h.fixture.get_composer_height();
        let short_editor_w = h.fixture.get_editor_width();
        let short_editor_h = h.fixture.get_editor_height();
        assert!(!h.fixture.get_actions_stacked());
        h.set_files(&["one.txt", "two.txt"]);
        let short_panel = h.fixture.get_attachments_height();
        assert!(
            (short_panel - (2.0 * 28.0 + 6.0)).abs() < 0.5,
            "two staged chips should be one compact floating list, got {short_panel}"
        );
        assert!(!h.fixture.get_actions_stacked());
        assert_eq!(h.fixture.get_editor_width(), short_editor_w);
        assert_eq!(h.fixture.get_editor_height(), short_editor_h);
        assert!(
            (h.fixture.get_composer_height() - short_height - short_panel).abs() < 0.5,
            "floating panel must not change editor height"
        );
        h.set_files(&[]);

        // Floating attachments on an overflowing draft do not change the typing
        // area, draft height, overflow or scroll position.
        let overflow_draft = long_draft.repeat(2);
        h.set_text(&overflow_draft);
        let base_height = h.fixture.get_composer_height();
        let base_editor_w = h.fixture.get_editor_width();
        let base_editor_h = h.fixture.get_editor_height();
        let base_draft_h = h.fixture.get_draft_height();
        let base_overflow = h.fixture.get_overflowing();
        let base_scroll_over = h.fixture.get_scroll_overflow();
        h.focus_editor();
        for _ in 0..60 {
            h.press_key(slint::platform::Key::DownArrow);
        }
        h.press_key(slint::platform::Key::End);
        assert!(
            h.fixture.get_scroll_y() <= -base_scroll_over + 1.0,
            "caret should start at the overflow bottom"
        );
        let scroll_x = h.editor_left() + base_editor_w / 2.0;
        let scroll_y = h.editor_top() + base_editor_h / 2.0;
        h.wheel(scroll_x, scroll_y, 10.0);
        let base_scroll_y = h.fixture.get_scroll_y();
        assert!(
            base_scroll_y < -1.0 && base_scroll_y > -base_scroll_over + 1.0,
            "expected an intermediate scroll offset before staging files: {base_scroll_y} / {}",
            -base_scroll_over
        );

        h.set_files(&["design-notes.txt"]);
        let row_y = (h.composer_top() + 13.0) as usize;
        let left_x = (h.composer_left() + 16.0) as usize;
        assert_eq!(
            h.pixels[row_y * WINDOW_W as usize + left_x],
            h.pixels[0],
            "floating attachment area outside the compact chip must stay transparent"
        );
        let staged_panel = h.fixture.get_attachments_height();
        assert!(
            (staged_panel - 34.0).abs() < 0.5,
            "one staged chip plus gap should float above the box, got {staged_panel}"
        );
        assert!(
            (h.fixture.get_composer_height() - base_height - staged_panel).abs() < 0.5,
            "staged attachments must float above the box: base {base_height}, panel {staged_panel}, total {}",
            h.fixture.get_composer_height()
        );
        assert_eq!(h.fixture.get_editor_width(), base_editor_w);
        assert_eq!(h.fixture.get_editor_height(), base_editor_h);
        assert_eq!(h.fixture.get_draft_height(), base_draft_h);
        assert_eq!(h.fixture.get_overflowing(), base_overflow);
        assert_eq!(h.fixture.get_scroll_overflow(), base_scroll_over);
        assert_eq!(h.fixture.get_scroll_y(), base_scroll_y);
        assert!(h.fixture.get_actions_stacked());
        h.assert_no_clipped_draft();

        // Tapping the staged chip's remove control reports the exact attachment
        // key without disturbing the draft scroll offset.
        h.remove_chip(0, 0.0);
        assert_eq!(h.fixture.get_removed_key(), "key-0");
        assert_eq!(h.fixture.get_scroll_y(), base_scroll_y);

        // More files: the chip viewport caps at three rows, scrolls, and the
        // hidden-row remove target reports its exact key rather than the first file.
        h.set_files(&["one.txt", "two.txt", "three.txt", "four.txt", "five.txt"]);
        let multi_height = h.fixture.get_attachments_height();
        assert!(
            (multi_height - (3.0 * 28.0 + 6.0)).abs() < 0.5,
            "multi-file staging should cap at three floating rows, got {multi_height}"
        );
        h.set_files(&[
            "one.txt",
            "two.txt",
            "three.txt",
            "four.txt",
            "five.txt",
            "six.txt",
            "seven.txt",
        ]);
        assert_eq!(
            h.fixture.get_attachments_height(),
            multi_height,
            "the chip list must cap at three visible rows and scroll instead"
        );
        let chips_x = h.composer_left() + 100.0;
        h.wheel(chips_x, h.composer_top() + 40.0, -1000.0);
        h.settle();
        h.remove_chip(6, -112.0);
        assert_eq!(
            h.fixture.get_removed_key(),
            "key-6",
            "scrolling the chip list must expose the last staged file's remove target"
        );
        assert_eq!(h.fixture.get_editor_width(), base_editor_w);
        assert_eq!(h.fixture.get_editor_height(), base_editor_h);
        h.assert_no_clipped_draft();

        // Shrinking a draft keeps the chip row budget anchored to the
        // still-animated box height instead of jumping ahead of it.
        h.set_files(&[]);
        h.fixture.set_available_height(202.0);
        h.set_text(&long_draft);
        h.set_files(&["one.txt", "two.txt", "three.txt"]);
        assert!(
            (h.fixture.get_attachments_height() - 34.0).abs() < 0.5,
            "limited height should show one floating row"
        );
        h.fixture.set_text("short draft".into());
        h.advance(16);
        let shrinking_panel = h.fixture.get_attachments_height();
        assert!(
            shrinking_panel < 60.0,
            "chip rows jumped ahead of the shrinking glass: {shrinking_panel}"
        );
        h.settle();
        assert!(h.fixture.get_attachments_height() > shrinking_panel);
        h.fixture.set_available_height(100000.0);

        // Removing every staged file retires the floating list; a new attachment shows it again.
        h.set_files(&[]);
        h.settle();
        assert_eq!(h.fixture.get_attachments_height(), 0.0);
        h.set_files(&["fresh.txt"]);
        assert!((h.fixture.get_attachments_height() - 34.0).abs() < 0.5);

        // Narrow phone width: staged chips stay floating and do not reduce the text area.
        h.fixture.set_composer_width(260.0);
        h.set_text("short draft");
        let narrow_editor_w = h.fixture.get_editor_width();
        let narrow_editor_h = h.fixture.get_editor_height();
        let narrow_panel = h.fixture.get_attachments_height();
        assert!(narrow_panel > 0.0);
        h.tap(h.composer_left() + 100.0, h.composer_top() + 16.0);
        h.settle();
        assert_eq!(h.fixture.get_attachments_height(), narrow_panel);
        assert_eq!(h.fixture.get_editor_width(), narrow_editor_w);
        assert_eq!(h.fixture.get_editor_height(), narrow_editor_h);
        h.assert_no_clipped_draft();
    }
}
