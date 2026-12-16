#![cfg(target_os = "linux")]

mod fixture {
    include!(concat!(env!("OUT_DIR"), "/markdown-table-fixture.rs"));

    use slint::platform::{
        Platform, WindowAdapter, set_platform,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    };
    use slint::{ModelRc, StyledText, VecModel};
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
        set_platform(Box::new(Surface(surface))).expect("set test platform");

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
    }
}
