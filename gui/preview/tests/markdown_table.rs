#![cfg(target_os = "linux")]

mod fixture {
    include!(concat!(env!("OUT_DIR"), "/markdown-table-fixture.rs"));

    use slint::platform::{
        Platform, PointerEventButton, WindowAdapter, WindowEvent, set_platform,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };
    use slint::{LogicalPosition, ModelRc, PhysicalSize, Rgb8Pixel, StyledText, VecModel};
    use std::rc::Rc;

    struct Surface(Rc<MinimalSoftwareWindow>);

    impl Platform for Surface {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    fn cell(text: &str, alignment: ChatTableAlignment) -> ChatTableCell {
        let text =
            StyledText::from_markdown(text).unwrap_or_else(|_| StyledText::from_plain_text(text));
        ChatTableCell { text, alignment }
    }

    fn model(rows: Vec<Vec<ChatTableCell>>) -> ModelRc<ChatTableRow> {
        ModelRc::new(VecModel::from(
            rows.into_iter()
                .map(|cells| ChatTableRow {
                    cells: ModelRc::new(VecModel::from(cells)),
                })
                .collect::<Vec<_>>(),
        ))
    }

    fn fixture_with(rows: ModelRc<ChatTableRow>) -> MarkdownTableFixture {
        let fixture = MarkdownTableFixture::new().expect("create fixture");
        fixture.set_rows(rows);
        fixture.show().expect("show fixture");
        fixture
    }

    fn shown_fixture(
        rows: ModelRc<ChatTableRow>,
        surface: &Rc<MinimalSoftwareWindow>,
        width: u32,
        height: u32,
    ) -> MarkdownTableFixture {
        let fixture = MarkdownTableFixture::new().expect("create fixture");
        fixture.set_rows(rows);
        fixture.set_viewport_width(width as f32);
        surface.set_size(PhysicalSize::new(width, height));
        fixture.show().expect("show fixture");
        fixture
    }

    fn render(surface: &Rc<MinimalSoftwareWindow>, width: u32, height: u32) -> Vec<Rgb8Pixel> {
        slint::platform::update_timers_and_animations();
        let mut pixels = vec![Rgb8Pixel::new(0, 0, 0); (width * height) as usize];
        surface.request_redraw();
        let rendered = surface.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, width as usize);
        });
        assert!(rendered, "table fixture did not render");
        pixels
    }

    fn color_distance(a: Rgb8Pixel, b: Rgb8Pixel) -> u32 {
        u32::from(a.r.abs_diff(b.r)) + u32::from(a.g.abs_diff(b.g)) + u32::from(a.b.abs_diff(b.b))
    }

    fn content_height(fixture: &MarkdownTableFixture, width: f32) -> f32 {
        fixture.set_viewport_width(width);
        fixture.get_content_height()
    }

    fn preferred_table_width(fixture: &MarkdownTableFixture, wide: f32) -> f32 {
        let base = content_height(fixture, wide);
        let overflowed = content_height(fixture, 0.0);
        assert!(
            ((overflowed - base) - 7.0).abs() < 0.01,
            "expected the 7px horizontal scrollbar at zero width: {overflowed} vs {base}"
        );
        let mut low = 0.0_f32;
        let mut high = wide;
        while high - low > 0.01 {
            let mid = (low + high) / 2.0;
            if (content_height(fixture, mid) - base).abs() < 0.01 {
                high = mid;
            } else {
                low = mid;
            }
        }
        high
    }

    #[test]
    fn tables_cap_wrap_keep_short_columns_and_scroll() {
        let surface = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        set_platform(Box::new(Surface(surface.clone()))).expect("set test platform");

        let short = fixture_with(model(vec![
            vec![cell("Key", ChatTableAlignment::Left)],
            vec![cell("Short", ChatTableAlignment::Right)],
        ]));
        let short_height = content_height(&short, 1000.0);
        let short_column = preferred_table_width(&short, 1000.0) - 2.0;
        assert!(
            (20.0..120.0).contains(&short_column),
            "a short column should stay compact, got {short_column}px"
        );

        let long_text = "wrapping words across a wide table cell ".repeat(8);
        let long = fixture_with(model(vec![
            vec![cell("Key", ChatTableAlignment::Left)],
            vec![cell(&long_text, ChatTableAlignment::Left)],
        ]));
        let long_height = content_height(&long, 1000.0);
        let long_column = preferred_table_width(&long, 1000.0) - 2.0;
        assert!(
            (240.0..=260.0).contains(&long_column),
            "a long column should cap near 252px including padding, got {long_column}px"
        );
        assert!(
            long_height > short_height + 12.0,
            "wrapped text should make the row taller: {long_height} vs {short_height}"
        );

        let unbroken = "x".repeat(320);
        let unbroken_fixture = fixture_with(model(vec![
            vec![cell("Key", ChatTableAlignment::Center)],
            vec![cell(&unbroken, ChatTableAlignment::Center)],
        ]));
        let unbroken_height = content_height(&unbroken_fixture, 1000.0);
        let unbroken_column = preferred_table_width(&unbroken_fixture, 1000.0) - 2.0;
        assert!(
            (240.0..=260.0).contains(&unbroken_column),
            "an unbroken token must not widen past the cap, got {unbroken_column}px"
        );
        assert!(
            unbroken_height > short_height + 12.0,
            "an unbroken token must wrap onto multiple lines: {unbroken_height} vs {short_height}"
        );

        let code = format!("`{unbroken}`");
        let code_fixture = fixture_with(model(vec![
            vec![cell("Key", ChatTableAlignment::Left)],
            vec![cell(&code, ChatTableAlignment::Left)],
        ]));
        let code_height = content_height(&code_fixture, 1000.0);
        let code_column = preferred_table_width(&code_fixture, 1000.0) - 2.0;
        assert!(
            (240.0..=260.0).contains(&code_column),
            "a code span must not widen past the cap, got {code_column}px"
        );
        assert!(
            code_height > short_height + 12.0,
            "a code span must wrap onto multiple lines: {code_height} vs {short_height}"
        );

        let short_row = || {
            (0..20)
                .map(|_| cell("x", ChatTableAlignment::Left))
                .collect::<Vec<_>>()
        };
        let many = fixture_with(model(vec![short_row(), short_row()]));
        let many_width = preferred_table_width(&many, 1600.0);
        assert!(
            many_width > 393.0 && many_width < 1000.0,
            "short columns should remain compact across many columns, got {many_width}px"
        );
        assert!(
            (content_height(&many, 393.0) - content_height(&many, 1600.0) - 7.0).abs() < 0.01,
            "many columns should retain the horizontal scrollbar"
        );

        let mixed = fixture_with(model(vec![
            vec![cell("Key", ChatTableAlignment::Left)],
            vec![cell("Short", ChatTableAlignment::Left)],
            vec![cell(&long_text, ChatTableAlignment::Left)],
        ]));
        let tall = fixture_with(model(vec![
            vec![cell("Key", ChatTableAlignment::Left)],
            vec![cell(&long_text, ChatTableAlignment::Left)],
            vec![cell(&long_text, ChatTableAlignment::Left)],
        ]));
        assert!(
            content_height(&tall, 1000.0) > content_height(&mixed, 1000.0) + 12.0,
            "only the wrapped row should grow"
        );

        let align_text = "wrapping words across a wide table cell ".repeat(7);
        let aligned = shown_fixture(
            model(vec![vec![
                cell("TOP", ChatTableAlignment::Left),
                cell(&align_text, ChatTableAlignment::Left),
            ]]),
            &surface,
            400,
            240,
        );
        let aligned_width = preferred_table_width(&aligned, 1000.0);
        let aligned_height = content_height(&aligned, 400.0);
        assert!(
            aligned_width < 400.0,
            "alignment fixture must fit without scrolling"
        );
        assert!(
            aligned_height > 100.0 && aligned_height < 240.0,
            "alignment row should wrap to a tall row, got {aligned_height}px"
        );
        let aligned_pixels = render(&surface, 400, 240);
        let aligned_width_px = 400usize;
        let first_column_end = ((1.0 + aligned_width - 252.0 - 3.0) as usize).saturating_sub(2);
        assert!(first_column_end > 20, "first column is too narrow to scan");
        let background = aligned_pixels[2 * aligned_width_px + 2];
        let mut ink = 0usize;
        let mut max_y = 0usize;
        for y in 2..(aligned_height as usize - 2) {
            for x in 2..first_column_end {
                if color_distance(aligned_pixels[y * aligned_width_px + x], background) > 90 {
                    ink += 1;
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(
            ink > 20,
            "expected rendered text ink in the first cell, found {ink}"
        );
        assert!(
            max_y < aligned_height as usize / 3,
            "short cell should be top-aligned: ink ends at y={max_y}, row height={aligned_height}"
        );

        let drag_cells = |prefix: &str| {
            (0..8)
                .map(|index| cell(&format!("{prefix} {index}"), ChatTableAlignment::Left))
                .collect::<Vec<_>>()
        };
        let drag = shown_fixture(
            model(vec![drag_cells("Column"), drag_cells("Value")]),
            &surface,
            260,
            200,
        );
        let drag_height = content_height(&drag, 260.0);
        let table_height = drag_height - 7.0;
        assert!(
            table_height > 20.0 && table_height < 200.0,
            "drag fixture table height is out of bounds: {table_height}px"
        );
        let before = render(&surface, 260, 200);
        let press = LogicalPosition::new(230.0, 20.0);
        drag.window().dispatch_event(WindowEvent::PointerPressed {
            position: press,
            button: PointerEventButton::Left,
        });
        for x in [210.0_f32, 180.0, 140.0, 100.0] {
            drag.window().dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x, 20.0),
            });
        }
        let after = render(&surface, 260, 200);
        drag.window().dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(100.0, 20.0),
            button: PointerEventButton::Left,
        });
        let mut changed = 0usize;
        for y in 0..(table_height as usize).min(200) {
            for x in 0..260 {
                if color_distance(before[y * 260 + x], after[y * 260 + x]) > 15 {
                    changed += 1;
                }
            }
        }
        assert!(
            changed > 500,
            "horizontal drag should move visible table content, changed {changed} pixels"
        );
        assert!(
            (drag.get_content_height() - drag_height).abs() < 0.01,
            "horizontal drag must not reflow rows"
        );
    }
}
