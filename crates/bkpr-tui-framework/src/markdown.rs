//! Parse CommonMark into inert, styled text for the shared scene compositor.
use pulldown_cmark::{CodeBlockKind, CowStr, Event, LinkType, Options, Parser, Tag, TagEnd};
use std::{fmt::Write as _, ops::Range};
use unicode_segmentation::UnicodeSegmentation as _;
use unicode_width::UnicodeWidthStr as _;

#[path = "markdown_table.rs"]
mod table;

#[path = "markdown_image.rs"]
mod illustration;
pub use illustration::{Illustration, IllustrationBlock, IllustrationImage};

#[path = "markdown_code.rs"]
mod code;
pub use code::Token as CodeToken;

/// Authored emphasis eligible for a dedicated Markdown ink.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Emphasis {
    /// No authored strong emphasis or heading.
    #[default]
    None,
    /// Authored strong emphasis outside a heading.
    Strong,
    /// An authored heading, including strong text nested in it.
    Heading,
}

/// Semantic flags that a caller can project into its own theme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    /// Bold typography, including generated labels.
    pub bold: bool,
    /// Inline emphasis.
    pub italic: bool,
    /// Inline code span.
    pub inline_code: bool,
    /// Block code, fenced or indented.
    pub fenced_code: bool,
    /// Optional worker-parsed code token, independent of the current palette.
    pub code_token: Option<CodeToken>,
    /// Authored emphasis, separate from bold typography on generated labels.
    pub emphasis: Emphasis,
    /// A code language label or table column label.
    pub label: bool,
    /// A generated layout marker, such as a list prefix.
    pub marker: bool,
    /// A generated table edge or rule, using the shared border ink.
    pub border: bool,
    /// Text within a block quote.
    pub quote: bool,
    /// A link label or its inert, displayed destination.
    pub link: bool,
}

/// Part of a row with one semantic style and, where available, exact source bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct Run<'a> {
    /// Printable text borrowed from the document or its fixed layout markers.
    pub text: &'a str,
    /// Semantic styling, independent of terminal capabilities.
    pub style: Style,
    /// UTF-8 byte range in the original input; when present its bytes equal `text`.
    /// Generated text, transformations and discontiguous graphemes have no range.
    pub source: Option<Range<usize>>,
    /// Validated absolute HTTP(S) or mail URI, when this text is clickable.
    pub hyperlink: Option<&'a str>,
}

/// One display row, in left-to-right paint order.
#[derive(Debug, PartialEq, Eq)]
pub struct Row<'a> {
    /// Printable text runs after the quote gutter, without split graphemes.
    pub runs: Vec<Run<'a>>,
    /// Cells reserved before the runs for decorative quote rails and spacing.
    pub quote_columns: usize,
    /// Cell width of the layout-only prefix omitted when copying continuation rows.
    pub continuation_prefix: usize,
    /// Spaces hidden by the soft wrap to the next row of this logical line.
    /// `None` marks the end of the logical line.
    pub join_spaces: Option<usize>,
    /// A generated language header, excluded from copied code.
    pub code_header: bool,
}

/// Width-specific row ranges. Build once and borrow runs only for requested rows.
#[derive(Debug, Default)]
pub struct Layout {
    rows: Vec<LayoutRow>,
    cells: Vec<table::Cell>,
    illustrations: Vec<IllustrationBlock>,
}

impl Layout {
    /// Number of display rows, including empty logical lines.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the layout has no display rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Inline illustration slots in this width-specific layout.
    pub fn illustrations(&self) -> &[IllustrationBlock] {
        &self.illustrations
    }
}

#[derive(Debug)]
enum LayoutRow {
    Text(RowRange, TextLayout),
    Table(Range<usize>, QuoteLayout),
    Illustration(QuoteLayout),
}

#[derive(Clone, Copy, Debug, Default)]
struct QuoteLayout {
    active: bool,
    rails: u8,
    gap: bool,
}

impl QuoteLayout {
    fn fit(depth: usize, budget: usize) -> Self {
        let rails = depth
            .min(MAX_INDENT)
            .min(budget.saturating_sub(1).max(1))
            .min(budget);
        Self {
            active: depth != 0,
            rails: rails as u8,
            gap: rails != 0 && rails < budget,
        }
    }

    fn columns(self) -> usize {
        usize::from(self.rails) + usize::from(self.gap)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct TextLayout {
    quote: QuoteLayout,
    indent: u8,
    marker: u8,
}

impl TextLayout {
    fn list_columns(self) -> usize {
        usize::from(self.indent) + usize::from(self.marker)
    }
}

#[derive(Clone, Copy, Debug)]
struct RowRange {
    line: usize,
    start: usize,
    end: usize,
}

impl RowRange {
    fn join_spaces(self, next: usize) -> usize {
        // Replacements have an empty byte range, but consume a whole grapheme.
        if self.start == self.end {
            0
        } else {
            next - self.end
        }
    }
}

/// One row borrowing its text and semantic styles from the parsed document.
pub struct RowView<'a, 'layout> {
    line: Option<LineView<'a>>,
    document: &'a Document,
    cells: &'layout [table::Cell],
    quote: QuoteLayout,
    copy_quote: &'static str,
    /// Cell width of the list prefix omitted when copying continuation rows.
    pub continuation_prefix: usize,
    /// Spaces hidden by the soft wrap; `None` ends the logical line.
    pub join_spaces: Option<usize>,
    /// A generated language header, excluded from copied code.
    pub code_header: bool,
}

impl<'a, 'layout> RowView<'a, 'layout> {
    /// Printable runs in display order without copying text or allocating run storage.
    pub fn runs(self) -> impl Iterator<Item = Run<'a>> {
        self.line.into_iter().flat_map(LineView::runs).chain(
            self.cells
                .iter()
                .flat_map(move |cell| cell.runs(self.document)),
        )
    }

    /// Normalized quote marker to include when copying a full logical row.
    /// Decorative rails and soft-wrap continuation rows do not contribute text.
    pub fn copy_quote_prefix(&self) -> &'static str {
        self.copy_quote
    }

    /// Paint the row's quote face, rails and code face. Returns the bounds for text
    /// after the decorative gutter. Code retains its own background within those bounds.
    pub fn paint_background(
        &self,
        frame: &mut bkpr_protocol::Frame,
        theme: &crate::Theme,
        bounds: crate::Rect,
    ) -> crate::Rect {
        use bkpr_protocol::ColorSource;

        let gutter = (self.quote.columns() as u16).min(bounds.width);
        let content = crate::Rect {
            x: bounds.x.saturating_add(gutter),
            width: bounds.width - gutter,
            ..bounds
        };
        let code = self
            .line
            .as_ref()
            .is_some_and(|line| self.document.lines[line.range.line].verbatim)
            .then(|| theme.panel_style(crate::Role::Base));
        if !self.quote.active && code.is_none() {
            return content;
        }
        for y in bounds.y..bounds.y.saturating_add(bounds.height) {
            let Some(row) = frame.rows.get_mut(usize::from(y)) else {
                break;
            };
            let face = self
                .quote
                .active
                .then(|| row.cells.get(usize::from(bounds.x)))
                .flatten()
                .and_then(|cell| theme.markdown_quote_background(cell.style.background_source));
            let cells = row
                .cells
                .iter_mut()
                .skip(usize::from(bounds.x))
                .take(usize::from(bounds.width));
            let ink = theme.style(crate::Role::Secondary);
            for (offset, cell) in cells.enumerate() {
                if let Some(code) = code.filter(|_| offset >= usize::from(gutter)) {
                    cell.style.background = code.background;
                    cell.style.background_source = code.background_source;
                } else if let Some(rgb) = face {
                    cell.style.background = rgb;
                    cell.style.background_source = ColorSource::Rgb(rgb);
                }
                if offset < usize::from(self.quote.rails).min(usize::from(gutter)) {
                    cell.text.clear();
                    cell.text.push('▎');
                    cell.width = 1;
                    cell.hyperlink = None;
                    cell.style.foreground = ink.foreground;
                    cell.style.foreground_source = ink.foreground_source;
                }
            }
        }
        content
    }
}

struct LineView<'a> {
    document: &'a Document,
    range: RowRange,
    prefix: [&'a str; 2],
}

impl<'a> LineView<'a> {
    fn runs(self) -> impl Iterator<Item = Run<'a>> {
        let line = &self.document.lines[self.range.line];
        let prefix_style = Style {
            marker: true,
            fenced_code: line.verbatim,
            quote: line.prefix.quote_depth != 0,
            ..Style::default()
        };
        let spans = &self.document.spans[line.spans.clone()];
        let start = self.range.start;
        let spans = &spans[spans.partition_point(|span| span.text.end <= start)..];
        let replacement = (start == self.range.end && start < line.text.end).then(|| Run {
            text: "�",
            style: spans[0].style,
            source: None,
            hyperlink: self.document.link_target(spans[0].hyperlink),
        });
        self.prefix
            .into_iter()
            .filter(|text| !text.is_empty())
            .map(move |text| Run {
                text,
                style: prefix_style,
                source: None,
                hyperlink: None,
            })
            .chain(replacement)
            .chain(self.document.row_runs(start..self.range.end, spans))
    }
}

/// Immutable parsed content, reusable at any positive text width.
#[derive(Debug, Default)]
pub struct Document {
    text: String,
    markers: String,
    lines: Vec<Line>,
    spans: Vec<Span>,
    tables: Vec<table::Table>,
    images: Vec<ImageLink>,
    hyperlinks: Vec<String>,
    atoms: Vec<Range<usize>>,
}

/// An inert Markdown image destination; clients resolve only authorized resources.
#[derive(Debug)]
pub struct ImageLink {
    /// Original parser destination, never fetched or opened by the renderer.
    pub destination: String,
    /// Sanitized alt-text fallback, including its image label.
    pub alt_text: String,
    lines: Range<usize>,
}
impl Document {
    /// Parse bounded UTF-8 input, retaining line breaks and spacing between blocks.
    /// Raw HTML is omitted; images and link destinations remain visible as text.
    /// Escape terminal controls and directional formatting before reflow.
    pub fn parse(source: &str) -> Self {
        Self::parse_with_syntax(source, &[], false)
    }

    /// Parse and highlight code on a worker; grammar initialization and lexing can block.
    /// Unknown languages retain their literal code and supplied language label.
    pub fn parse_highlighted(source: &str) -> Self {
        Self::parse_with_syntax(source, &[], true)
    }

    /// Parse Markdown with atomic ASCII captions at exact, sorted source byte ranges.
    /// Captions do not change Markdown metadata. Captions whose source would be
    /// hidden are displayed separately without exposing the surrounding syntax.
    pub fn parse_highlighted_with_atoms(source: &str, ranges: &[Range<usize>]) -> Self {
        let mut previous = 0;
        for range in ranges {
            if range.start < previous
                || !source.get(range.clone()).is_some_and(|text| {
                    !text.is_empty() && text.bytes().all(|byte| matches!(byte, b' '..=b'~'))
                })
            {
                return Self::parse_highlighted(source);
            }
            previous = range.end;
        }
        Self::parse_with_syntax(source, ranges, true)
    }

    fn parse_with_syntax(source: &str, atoms: &[Range<usize>], highlight: bool) -> Self {
        let mut builder = Builder {
            source,
            atom_sources: atoms,
            emitted_atoms: vec![false; atoms.len()],
            highlight,
            ..Builder::default()
        };
        for (event, range) in Parser::new_ext(source, Options::ENABLE_TABLES).into_offset_iter() {
            builder.omitted_captions(range.start);
            match event {
                Event::Start(tag) => builder.start(tag, range),
                Event::End(tag) => {
                    builder.end(tag);
                    builder.omitted_captions(range.end);
                }
                Event::Text(text) => {
                    let offset = source_offset(source, &text, range);
                    if builder.code_block {
                        let mut offset = offset;
                        for part in text.split_inclusive('\n') {
                            if let Some(line) = part.strip_suffix('\n') {
                                builder.code_text(line.strip_suffix('\r').unwrap_or(line), offset);
                                builder.finish_line(true);
                            } else {
                                builder.code_text(part, offset);
                            }
                            offset = offset.map(|start| start + part.len());
                        }
                    } else {
                        builder.safe(&text, offset, false);
                    }
                }
                Event::Code(text) => builder.inline_code(&text, range),
                Event::SoftBreak | Event::HardBreak => builder.finish_line(true),
                Event::Rule => {
                    builder.literal("─");
                    builder.end_block();
                }
                _ => (),
            }
        }
        builder.omitted_captions(source.len());
        builder.finish_line(false);
        builder.doc
    }

    /// Reflow to at most `columns` per row, measured like [`crate::text_width`],
    /// without copying the parsed text. At zero columns there are no rows.
    /// An unpaintable grapheme gets a one-cell replacement; prefixes compact
    /// before they take the columns needed for body text.
    pub fn wrap(&self, columns: usize) -> Vec<Row<'_>> {
        let mut layout = Layout::default();
        self.layout(columns, &mut layout);
        let mut rows = Vec::with_capacity(layout.len());
        for index in 0..layout.len() {
            let row = self.row(&layout, index).expect("laid out row");
            rows.push(Row {
                quote_columns: row.quote.columns(),
                continuation_prefix: row.continuation_prefix,
                join_spaces: row.join_spaces,
                code_header: row.code_header,
                runs: row.runs().collect(),
            });
        }
        rows
    }

    /// Inert image references in source order.
    pub fn images(&self) -> &[ImageLink] {
        &self.images
    }
    /// Replace the layout with compact row ranges for this document and width.
    /// At zero columns the layout is empty.
    pub fn layout(&self, columns: usize, layout: &mut Layout) {
        self.layout_illustrations(columns, (0, 0), false, layout, |_| None);
    }

    /// Lay out authorized inline illustrations for this viewport and cell size.
    /// `cells` is `(cell_width, cell_height)` in pixels. Returning `None` retains
    /// the source alt-text fallback, `Pending` reserves the full-width fallback
    /// slot, and `Sized` preserves each image's fitted size while consecutive
    /// images flow into shared rows while their columns fit.
    pub fn layout_illustrations(
        &self,
        columns: usize,
        cells: (u32, u32),
        images_supported: bool,
        layout: &mut Layout,
        mut image: impl FnMut(usize) -> Option<IllustrationImage>,
    ) {
        layout.rows.clear();
        layout.cells.clear();
        layout.illustrations.clear();
        if columns == 0 {
            return;
        }
        layout.rows.reserve(self.lines.len());
        let viewport = u16::try_from(columns).unwrap_or(u16::MAX);
        let mut table_index = 0;
        let mut line = 0;
        let mut image_index = 0;
        while line < self.lines.len() {
            if let Some(link) = self.images.get(image_index)
                && link.lines.start == line
            {
                if let Some(first) = image(image_index) {
                    let depth = self.lines[line].prefix.quote_depth;
                    let quote = QuoteLayout::fit(depth, usize::from(viewport.saturating_sub(2)));
                    let gutter = quote.columns() as u16;
                    let width = viewport - gutter;
                    let illustration = Illustration::new(width, cells.0, cells.1, images_supported);
                    if let IllustrationImage::Block { rows } = first {
                        let start = layout.rows.len();
                        let end = start + usize::from(rows.max(1));
                        layout
                            .rows
                            .extend((start..end).map(|_| LayoutRow::Illustration(quote)));
                        layout.illustrations.push(IllustrationBlock::new(
                            illustration,
                            image_index,
                            gutter..viewport,
                            start..end,
                            None,
                        ));
                        line = link.lines.end;
                        image_index += 1;
                        continue;
                    }
                    let height = illustration.height();
                    let mut row_active = false;
                    let mut row_first_block = 0usize;
                    let mut row_blocks = 0usize;
                    let mut row_rows = 0..0usize;
                    let mut cursor = gutter;
                    let mut item_index = image_index;
                    let mut item = first;
                    let end_line = loop {
                        let (slot, fitted) = illustration.slot(item);
                        let slot = slot.max(1).min(width);
                        let place = if row_active {
                            cursor
                                .checked_add(1)
                                .and_then(|start| start.checked_add(slot).map(|end| (start, end)))
                                .filter(|&(_, end)| end <= viewport)
                        } else {
                            Some((gutter, gutter + slot))
                        };
                        let (left, right) = match place {
                            Some(columns) => columns,
                            None => {
                                if row_blocks == 1 {
                                    layout.illustrations[row_first_block].columns =
                                        gutter..viewport;
                                }
                                row_active = false;
                                row_blocks = 0;
                                (gutter, gutter + slot)
                            }
                        };
                        if !row_active {
                            let start = layout.rows.len();
                            layout
                                .rows
                                .extend((0..height).map(|_| LayoutRow::Illustration(quote)));
                            row_rows = start..layout.rows.len();
                            row_first_block = layout.illustrations.len();
                            row_active = true;
                        }
                        layout.illustrations.push(IllustrationBlock::new(
                            illustration,
                            item_index,
                            left..right,
                            row_rows.clone(),
                            fitted,
                        ));
                        row_blocks += 1;
                        cursor = right;
                        let end_line = self.images[item_index].lines.end;
                        if !images_supported {
                            break end_line;
                        }
                        let next_index = item_index + 1;
                        let Some(next) = self.images.get(next_index) else {
                            break end_line;
                        };
                        if next.lines.start < end_line
                            || self.lines[next.lines.start].prefix.quote_depth != depth
                            || self.table_between(end_line, next.lines.start)
                            || !(end_line..next.lines.start).all(|gap| self.blank_gap(gap, depth))
                        {
                            break end_line;
                        }
                        let Some(next_source) = image(next_index)
                            .filter(|next| !matches!(next, IllustrationImage::Block { .. }))
                        else {
                            break end_line;
                        };
                        item_index = next_index;
                        item = next_source;
                    };
                    if row_blocks == 1 {
                        layout.illustrations[row_first_block].columns = gutter..viewport;
                    }
                    image_index = item_index + 1;
                    line = end_line;
                    continue;
                }
                image_index += 1;
            }
            if let Some(table) = self.tables.get(table_index)
                && table.lines.start == line
            {
                table.layout(self, columns, layout);
                line = table.lines.end;
                table_index += 1;
            } else {
                let prefix = self.text_layout(&self.lines[line], columns);
                let body = columns - prefix.quote.columns() - prefix.list_columns();
                self.reflow_line(line, body, |range| {
                    layout.rows.push(LayoutRow::Text(range, prefix));
                });
                line += 1;
            }
        }
    }

    /// Borrow a row from a layout built for this document, or `None` out of bounds.
    pub fn row<'a, 'layout>(
        &'a self,
        layout: &'layout Layout,
        index: usize,
    ) -> Option<RowView<'a, 'layout>> {
        match layout.rows.get(index)? {
            LayoutRow::Text(range, prefix) => {
                let join_spaces = match layout.rows.get(index + 1) {
                    Some(LayoutRow::Text(next, _)) if next.line == range.line => {
                        Some(range.join_spaces(next.start))
                    }
                    _ => None,
                };
                let line = &self.lines[range.line];
                let first = range.start == line.text.start;
                let marker_len = usize::from(prefix.marker);
                let marker = if first && line.prefix.show_marker && marker_len != 0 {
                    let full = self.list_marker(&line.prefix);
                    if marker_len == full.len() { full } else { "- " }
                } else {
                    &SPACES[..marker_len]
                };
                let copy_quote = if first && !line.gap {
                    match prefix.quote.columns() {
                        0 => "",
                        1 => ">",
                        _ => "> ",
                    }
                } else {
                    ""
                };
                Some(RowView {
                    line: Some(LineView {
                        document: self,
                        range: *range,
                        prefix: [&SPACES[..usize::from(prefix.indent)], marker],
                    }),
                    document: self,
                    cells: &[],
                    quote: prefix.quote,
                    copy_quote,
                    continuation_prefix: if first { 0 } else { prefix.list_columns() },
                    join_spaces,
                    code_header: line.code_header,
                })
            }
            LayoutRow::Table(cells, quote) => Some(RowView {
                line: None,
                document: self,
                cells: &layout.cells[cells.clone()],
                quote: *quote,
                copy_quote: "",
                continuation_prefix: 0,
                join_spaces: None,
                code_header: false,
            }),
            LayoutRow::Illustration(quote) => Some(RowView {
                line: None,
                document: self,
                cells: &[],
                quote: *quote,
                copy_quote: "",
                continuation_prefix: 0,
                join_spaces: None,
                code_header: false,
            }),
        }
    }

    fn table_between(&self, start: usize, end: usize) -> bool {
        if start >= end {
            return false;
        }
        let first = self
            .tables
            .partition_point(|table| table.lines.end <= start);
        self.tables
            .get(first)
            .is_some_and(|table| table.lines.start < end)
    }

    fn blank_gap(&self, index: usize, depth: usize) -> bool {
        self.lines.get(index).is_some_and(|line| {
            !line.verbatim
                && !line.code_header
                && line.prefix.quote_depth == depth
                && line.prefix.item.is_none()
                && line.prefix.indent == 0
                && self
                    .text
                    .get(line.text.clone())
                    .is_some_and(|text| text.chars().all(|ch| ch.is_whitespace()))
        })
    }

    fn reflow_line(&self, line_index: usize, body_columns: usize, mut emit: impl FnMut(RowRange)) {
        let line = &self.lines[line_index];
        let mut start = line.text.start;
        loop {
            let (range, next) = self.cut_line(line_index, start, body_columns);
            emit(range);
            start = next;
            if start == line.text.end {
                break;
            }
        }
    }

    fn cut_line(&self, line: usize, start: usize, columns: usize) -> (RowRange, usize) {
        let logical = &self.lines[line];
        let spans = &self.spans[logical.spans.clone()];
        let cut = row_cut(
            &self.text[start..logical.text.end],
            columns,
            logical.verbatim,
            start,
            spans,
            &self.atoms,
        );
        (
            RowRange {
                line,
                start,
                end: if cut.replace { start } else { start + cut.end },
            },
            start + cut.next,
        )
    }

    fn atom_width(&self, text: &Range<usize>, columns: usize) -> usize {
        let first = self.atoms.partition_point(|atom| atom.end <= text.start);
        self.atoms[first..]
            .iter()
            .take_while(|atom| atom.start < text.end)
            .map(|atom| crate::text_width(&self.text[atom.clone()]))
            .filter(|&width| width <= columns)
            .max()
            .unwrap_or(0)
    }

    fn preserve_quoted_graphemes(&self, line: &Line, columns: usize, minimum: usize) -> usize {
        let widest = usize::from(line.widest_quoted_grapheme);
        if widest <= columns {
            return minimum.max(widest);
        }
        if minimum >= columns {
            return minimum;
        }
        // An oversized cluster must not hide a smaller one that fits this viewport.
        minimum.max(widest_grapheme(&self.text[line.text.clone()], columns))
    }

    fn list_marker(&self, prefix: &Prefix) -> &str {
        match &prefix.item {
            Some(Marker::Bullet) => "- ",
            Some(Marker::Ordered(range)) => &self.markers[range.clone()],
            None => "",
        }
    }

    fn text_layout(&self, line: &Line, columns: usize) -> TextLayout {
        let prefix = &line.prefix;
        if prefix.quote_depth == 0 && prefix.indent == 0 && prefix.item.is_none() {
            return TextLayout::default();
        }
        let minimum = self.atom_width(&line.text, columns).max(2);
        let budget = columns.saturating_sub(self.preserve_quoted_graphemes(line, columns, minimum));
        let marker = self.list_marker(prefix).len();
        let marker = if marker <= budget {
            marker
        } else {
            usize::from(budget >= 2) * 2
        };
        let remaining = budget - marker;
        // Keep list nesting ahead of any additional quote rails.
        let outer = QuoteLayout::fit(prefix.quote_depth.min(1), remaining);
        let indent = prefix.indent.min(remaining - outer.columns());
        let quote = QuoteLayout::fit(prefix.quote_depth, remaining - indent);
        TextLayout {
            quote,
            indent: indent as u8,
            marker: marker as u8,
        }
    }

    fn row_runs<'a>(
        &'a self,
        range: Range<usize>,
        mut spans: &'a [Span],
    ) -> impl Iterator<Item = Run<'a>> {
        let mut start = range.start;
        let mut atoms = &self.atoms[self.atoms.partition_point(|atom| atom.end <= start)..];
        std::iter::from_fn(move || {
            if start == range.end {
                return None;
            }
            // Use the same boundaries as reflow, even next to combining marks.
            let boundary = match atoms.first() {
                Some(atom) if start < atom.start => atom.start,
                Some(atom) => {
                    atoms = &atoms[1..];
                    atom.end
                }
                None => range.end,
            }
            .min(range.end);
            span_at(&mut spans, start);
            let fragment = self.row_fragment(start..boundary, spans);
            start = boundary;
            Some(fragment)
        })
        .flatten()
    }

    fn row_fragment<'a>(
        &'a self,
        range: Range<usize>,
        mut spans: &'a [Span],
    ) -> impl Iterator<Item = Run<'a>> {
        let mut offset = range.start;
        let mut boundary = offset;
        let mut graphemes = self.text[range.clone()].graphemes(true);
        let mut cross_span = None;
        std::iter::from_fn(move || {
            if let Some(run) = cross_span.take() {
                return Some(run);
            }
            if offset == range.end {
                return None;
            }
            let start = offset;
            let span = span_at(&mut spans, start);
            let limit = span.text.end.min(range.end);
            if limit == range.end {
                offset = limit;
                return Some(self.run(span, start..limit));
            }
            let mut aligned = start;
            while boundary <= limit {
                aligned = boundary;
                boundary += graphemes.next().expect("span ends inside the row").len();
            }
            offset = aligned;
            if aligned < limit {
                // Markdown delimiters can separate a base and its marks. Keep
                // the complete displayed grapheme under the first span's style.
                let run = Run {
                    text: &self.text[aligned..boundary],
                    style: span.style,
                    source: None,
                    hyperlink: self.link_target(span.hyperlink),
                };
                offset = boundary;
                if aligned == start {
                    return Some(run);
                }
                cross_span = Some(run);
            }
            Some(self.run(span, start..aligned))
        })
    }

    fn run(&self, span: &Span, text: Range<usize>) -> Run<'_> {
        let source = span.source.map(|source| {
            let start = source + text.start - span.text.start;
            start..start + text.len()
        });
        Run {
            text: &self.text[text],
            style: span.style,
            source,
            hyperlink: self.link_target(span.hyperlink),
        }
    }

    fn link_target(&self, index: Option<usize>) -> Option<&str> {
        index.map(|index| self.hyperlinks[index].as_str())
    }
}

// An ordered marker holds a u64 and ". "; continuation padding matches its width.
const SPACES: &str = "                        ";
const MAX_INDENT: usize = 6;
const MAX_CELL_BYTES: usize = 8192;

fn widest_grapheme(text: &str, columns: usize) -> usize {
    text.graphemes(true)
        .filter(|glyph| glyph.len() <= MAX_CELL_BYTES)
        .map(|glyph| glyph.width())
        .filter(|&width| width <= columns)
        .max()
        .unwrap_or(0)
}

#[derive(Debug)]
struct Line {
    text: Range<usize>,
    spans: Range<usize>,
    prefix: Prefix,
    widest_quoted_grapheme: u16,
    gap: bool,
    verbatim: bool,
    code_header: bool,
}

#[derive(Debug)]
struct Prefix {
    quote_depth: usize,
    indent: usize,
    item: Option<Marker>,
    show_marker: bool,
}

#[derive(Debug)]
struct Span {
    text: Range<usize>,
    style: Style,
    source: Option<usize>,
    hyperlink: Option<usize>,
}

fn span_at<'a>(spans: &mut &'a [Span], offset: usize) -> &'a Span {
    let mut remaining = *spans;
    while remaining[0].text.end <= offset {
        remaining = &remaining[1..];
    }
    *spans = remaining;
    &remaining[0]
}

struct Cut {
    end: usize,
    next: usize,
    replace: bool,
}

fn row_cut(
    rest: &str,
    columns: usize,
    verbatim: bool,
    start: usize,
    mut spans: &[Span],
    atoms: &[Range<usize>],
) -> Cut {
    let breakable = |offset, glyph: &str, spans: &mut &[Span]| {
        !verbatim && glyph == " " && !span_at(spans, start + offset).style.inline_code
    };
    let mut used = 0;
    let mut cell_bytes = 0;
    let mut word_break: Option<(usize, usize)> = None;
    let mut in_space = false;
    let mut offset = 0;
    let mut atoms = &atoms[atoms.partition_point(|atom| atom.start < start)..];
    let mut chunk = "".grapheme_indices(true);
    let mut chunk_start = 0;
    let mut glyphs = std::iter::from_fn(|| {
        loop {
            if let Some((byte, glyph)) = chunk.next() {
                return Some((chunk_start + byte, glyph));
            }
            if offset == rest.len() {
                return None;
            }
            let atom = atoms.first().filter(|atom| atom.end - start <= rest.len());
            if let Some(atom) = atom.filter(|atom| atom.start - start == offset) {
                let from = offset;
                offset = atom.end - start;
                atoms = &atoms[1..];
                let text = &rest[from..offset];
                if text.width() <= columns {
                    return Some((from, text));
                }
                // A caption wider than the viewport must remain readable as text.
                chunk_start = from;
                chunk = text.grapheme_indices(true);
            } else {
                chunk_start = offset;
                offset = atom.map_or(rest.len(), |atom| atom.start - start);
                chunk = rest[chunk_start..offset].grapheme_indices(true);
            }
        }
    });
    while let Some((offset, glyph)) = glyphs.next() {
        let cells = glyph.width();
        // A canonical cell accepts at most 8192 text bytes, including any
        // standalone zero-width text the scene painter appends to it.
        cell_bytes = glyph.len() + if cells == 0 { cell_bytes } else { 0 };
        let fits = cell_bytes <= MAX_CELL_BYTES && cells <= columns - used;
        if offset == 0 && (!fits || cells == 0) {
            return Cut {
                end: glyph.len(),
                next: glyph.len(),
                replace: true,
            };
        }
        let space = breakable(offset, glyph, &mut spans);
        if space {
            if in_space {
                if let Some((_, next)) = &mut word_break {
                    *next = offset + 1;
                }
            } else if offset != 0 {
                word_break = Some((offset, offset + 1));
            }
        }
        if !fits {
            let (end, mut next) = word_break.unwrap_or((offset, offset));
            if space && word_break.is_some() {
                for (offset, glyph) in
                    glyphs.take_while(|&(offset, glyph)| breakable(offset, glyph, &mut spans))
                {
                    next = offset + glyph.len();
                }
            }
            return Cut {
                end,
                next,
                replace: false,
            };
        }
        in_space = space;
        used += cells;
    }
    Cut {
        end: rest.len(),
        next: rest.len(),
        replace: false,
    }
}

#[derive(Default)]
struct Builder<'a> {
    doc: Document,
    source: &'a str,
    atom_sources: &'a [Range<usize>],
    emitted_atoms: Vec<bool>,
    next_omitted: usize,
    open: Option<Line>,
    block_gap: Option<usize>,
    strong: usize,
    italic: usize,
    headings: usize,
    quotes: usize,
    code_block: bool,
    code_header: bool,
    highlight: bool,
    highlighter: Option<code::Highlighter>,
    code_token: Option<CodeToken>,
    tab_column: usize,
    tab_start: usize,
    images: usize,
    lists: Vec<List>,
    links: Vec<Link<'a>>,
    table: Option<table::Builder>,
    image_start: Option<(String, usize)>,
}

struct Link<'a> {
    suffix: Option<(CowStr<'a>, Range<usize>)>,
    hyperlink: Option<usize>,
}

struct List {
    number: Option<u64>,
    item: Option<Item>,
}

struct Item {
    marker: Marker,
    pending: bool,
}

#[derive(Clone, Debug)]
enum Marker {
    Bullet,
    Ordered(Range<usize>),
}

impl<'a> Builder<'a> {
    fn omitted_captions(&mut self, before: usize) {
        if self.image_start.is_some() || self.table.is_some() {
            return;
        }
        while self
            .atom_sources
            .get(self.next_omitted)
            .is_some_and(|range| range.end <= before)
        {
            self.emit_atom(self.next_omitted, self.style(false));
            self.next_omitted += 1;
        }
    }

    fn start(&mut self, tag: Tag<'a>, range: Range<usize>) {
        match tag {
            Tag::Strong => self.strong += 1,
            Tag::Heading { .. } => self.headings += 1,
            Tag::Emphasis => self.italic += 1,
            Tag::BlockQuote(_) => {
                self.finish_line(false);
                self.quotes += 1;
            }
            Tag::CodeBlock(kind) => {
                self.finish_line(false);
                self.code_block = true;
                let language = match &kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or(""),
                    CodeBlockKind::Indented => "",
                };
                let (header, highlighter) = code::prepare(language, self.highlight);
                self.highlighter = highlighter;
                self.code_header = true;
                self.safe(&header, None, false);
                self.finish_line(true);
                self.code_header = false;
            }
            Tag::List(number) => {
                self.finish_item_line();
                self.lists.push(List { number, item: None });
            }
            Tag::Item => {
                let list = self.lists.last_mut().expect("item in a list");
                let marker = if let Some(number) = &mut list.number {
                    let start = self.doc.markers.len();
                    write!(self.doc.markers, "{number}. ").expect("write to string");
                    *number += 1;
                    Marker::Ordered(start..self.doc.markers.len())
                } else {
                    Marker::Bullet
                };
                list.item = Some(Item {
                    marker,
                    pending: true,
                });
            }
            Tag::Link {
                link_type,
                dest_url,
                ..
            } => {
                let show_target = self.images == 0
                    && !dest_url.is_empty()
                    && !matches!(link_type, LinkType::Autolink | LinkType::Email);
                let hyperlink = if self.images == 0 {
                    let destination = if link_type == LinkType::Email {
                        std::borrow::Cow::Owned(format!("mailto:{dest_url}"))
                    } else {
                        std::borrow::Cow::Borrowed(dest_url.as_ref())
                    };
                    safe_hyperlink(&destination).map(|target| {
                        let index = self.doc.hyperlinks.len();
                        self.doc.hyperlinks.push(target);
                        index
                    })
                } else {
                    None
                };
                self.links.push(Link {
                    suffix: show_target.then_some((dest_url, range)),
                    hyperlink,
                });
            }
            Tag::Image { dest_url, .. } => {
                if self.images == 0 && self.table.is_none() && dest_url.starts_with("attachment:") {
                    self.finish_line(false);
                    self.open_line();
                    self.image_start = Some((dest_url.into_string(), self.doc.lines.len()));
                }
                self.images += 1;
                self.literal("[image: ");
            }
            Tag::Table(alignments) => {
                self.finish_line(false);
                // Materialize the block gap outside the table's cell range.
                self.open_line();
                self.open = None;
                self.table = Some(table::Builder::new(self.doc.lines.len(), alignments));
            }
            Tag::TableHead | Tag::TableRow => {
                self.table.as_mut().expect("table row").start_row();
            }
            Tag::TableCell => {
                self.open_line();
                let line = self.doc.lines.len();
                self.table.as_mut().expect("table cell").cell(line);
            }
            _ => (),
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Heading(_) => {
                self.headings -= 1;
                self.end_block();
            }
            TagEnd::Strong => self.strong -= 1,
            TagEnd::Emphasis => self.italic -= 1,
            TagEnd::BlockQuote(_) => {
                self.finish_line(false);
                self.quotes -= 1;
                self.mark_block_gap();
            }
            TagEnd::CodeBlock => {
                self.end_block();
                self.code_block = false;
                self.highlighter = None;
            }
            TagEnd::Paragraph => self.end_block(),
            TagEnd::List(_) => {
                self.finish_line(false);
                self.lists.pop();
                if self.lists.is_empty() {
                    self.mark_block_gap();
                }
            }
            TagEnd::Item => {
                self.finish_item_line();
                self.lists.last_mut().expect("item in a list").item = None;
            }
            TagEnd::Link => {
                if let Some((dest, range)) =
                    self.links.last_mut().and_then(|link| link.suffix.take())
                {
                    let offset = source_offset(self.source, &dest, range);
                    self.literal(" (");
                    self.safe(&dest, offset, false);
                    self.literal(")");
                }
                self.links.pop();
            }
            TagEnd::Image => {
                self.literal("]");
                self.images -= 1;
                if self.images == 0
                    && let Some((destination, start)) = self.image_start.take()
                {
                    self.finish_line(false);
                    let text_start = self.doc.lines[start].text.start;
                    let alt_text = self.doc.text[text_start..].to_owned();
                    self.doc.images.push(ImageLink {
                        destination,
                        alt_text,
                        lines: start..self.doc.lines.len(),
                    });
                }
            }
            TagEnd::TableCell => self.finish_line(true),
            TagEnd::TableHead | TagEnd::TableRow => self.finish_line(false),
            TagEnd::Table => {
                self.finish_line(false);
                let table = self
                    .table
                    .take()
                    .expect("open table")
                    .finish(self.doc.lines.len());
                self.doc.tables.push(table);
                self.mark_block_gap();
            }
            _ => (),
        }
    }

    fn open_line(&mut self) {
        if self.open.is_some() {
            return;
        }
        let mut prefix = Prefix {
            quote_depth: self.quotes,
            indent: self.lists.len().saturating_sub(1).min(MAX_INDENT / 2) * 2,
            item: None,
            show_marker: false,
        };
        if let Some(item) = self.lists.last_mut().and_then(|list| list.item.as_mut()) {
            prefix.item = Some(item.marker.clone());
            prefix.show_marker = std::mem::take(&mut item.pending);
        }
        let start = self.doc.text.len();
        self.tab_column = 0;
        self.tab_start = start;
        let spans = self.doc.spans.len();
        if let Some(depth) = self.block_gap.take() {
            self.doc.lines.push(Line {
                text: start..start,
                spans: spans..spans,
                prefix: Prefix {
                    quote_depth: depth.min(self.quotes),
                    indent: 0,
                    item: None,
                    show_marker: false,
                },
                widest_quoted_grapheme: 0,
                gap: true,
                verbatim: false,
                code_header: false,
            });
        }
        self.open = Some(Line {
            text: start..start,
            spans: spans..spans,
            prefix,
            widest_quoted_grapheme: 0,
            gap: false,
            verbatim: self.code_block,
            code_header: self.code_header,
        });
    }

    fn end_block(&mut self) {
        self.finish_line(false);
        self.mark_block_gap();
    }

    fn mark_block_gap(&mut self) {
        if !self.doc.lines.is_empty() {
            self.block_gap = Some(self.block_gap.unwrap_or(self.quotes).min(self.quotes));
        }
    }

    fn finish_line(&mut self, force: bool) {
        if force {
            self.open_line();
        }
        if let Some(mut line) = self.open.take() {
            line.text.end = self.doc.text.len();
            line.spans.end = self.doc.spans.len();
            if line.prefix.quote_depth != 0 {
                let text = &self.doc.text[line.text.clone()];
                if !text.is_ascii() {
                    line.widest_quoted_grapheme = widest_grapheme(text, usize::MAX) as u16;
                }
            }
            self.doc.lines.push(line);
        }
    }

    fn finish_item_line(&mut self) {
        let pending = self
            .lists
            .last()
            .and_then(|list| list.item.as_ref())
            .is_some_and(|item| item.pending);
        self.finish_line(pending);
    }

    fn style(&self, inline_code: bool) -> Style {
        let emphasis = if self.headings != 0 {
            Emphasis::Heading
        } else if self.strong != 0 {
            Emphasis::Strong
        } else {
            Emphasis::None
        };
        let label = self.code_header || self.table.as_ref().is_some_and(table::Builder::header);
        Style {
            bold: label || emphasis != Emphasis::None,
            italic: self.italic != 0,
            emphasis,
            label,
            marker: false,
            border: false,
            inline_code,
            fenced_code: self.code_block,
            code_token: self.code_token,
            quote: self.quotes != 0,
            link: !self.links.is_empty(),
        }
    }

    fn inline_code(&mut self, value: &CowStr<'_>, range: Range<usize>) {
        let offset = source_offset(self.source, value, range.clone());
        let first = self
            .atom_sources
            .partition_point(|atom| atom.end <= range.start);
        if offset.is_some()
            || self
                .atom_sources
                .get(first)
                .is_none_or(|atom| atom.start >= range.end)
        {
            self.safe(value, offset, true);
            return;
        }

        // The parser supplies the normalized text, not an offset map. Align
        // unchanged text on either side of normalized whitespace/container
        // prefixes and GFM's escaped table pipe, without reparsing the span.
        let raw = &self.source[range.clone()];
        let delimiter = raw.len() - raw.trim_end_matches('`').len();
        let body_start = range.start + delimiter;
        let mut raw = &self.source[body_start..range.end - delimiter];
        let mut rendered = value.as_ref();
        let mut source = body_start;
        let table = self.table.is_some();
        let trivia = |c: char| matches!(c, ' ' | '\t' | '\r' | '\n' | '>');
        while !rendered.is_empty() {
            let mut matched = 0;
            loop {
                let input = &raw[matched..];
                let output = &rendered[matched..];
                let Some(c) = input.chars().next() else {
                    break;
                };
                if trivia(c) {
                    let from = input.trim_start_matches(trivia);
                    let to = output.trim_start_matches(trivia);
                    let input_prefix = &input[..input.len() - from.len()];
                    let output_prefix = &output[..output.len() - to.len()];
                    if input_prefix != output_prefix {
                        break;
                    }
                    matched += input_prefix.len();
                } else if output.starts_with(c) && !(table && input.starts_with("\\|")) {
                    matched += c.len_utf8();
                } else {
                    break;
                }
            }
            self.safe(&rendered[..matched], Some(source), true);
            raw = &raw[matched..];
            rendered = &rendered[matched..];
            source += matched;
            if table && raw.starts_with("\\|") {
                raw = &raw[1..];
                source += 1;
            } else {
                let input = raw.trim_start_matches(trivia);
                let output = rendered.trim_start_matches(trivia);
                let skipped = raw.len() - input.len();
                let normalized = rendered.len() - output.len();
                if skipped == 0 && normalized == 0 {
                    self.safe(rendered, None, true);
                    break;
                }
                self.safe(&rendered[..normalized], None, true);
                source += skipped;
                raw = input;
                rendered = output;
            }
        }
    }

    fn code_text(&mut self, value: &str, source: Option<usize>) {
        if let Some(mut highlighter) = self.highlighter.take() {
            let valid = highlighter.line(value, |range, token| {
                self.code_token = token;
                self.code_plain(
                    &value[range.clone()],
                    source.map(|start| start + range.start),
                );
            });
            if valid {
                self.highlighter = Some(highlighter);
            }
        } else {
            self.code_plain(value, source);
        }
        self.code_token = None;
    }

    fn code_plain(&mut self, value: &str, source: Option<usize>) {
        let mut start = 0;
        for (at, _) in value.match_indices('\t') {
            self.safe(&value[start..at], source.map(|s| s + start), false);
            self.open_line();
            // Measure complete graphemes across syntax fragments, once between tabs.
            self.tab_column += crate::text_width(&self.doc.text[self.tab_start..]);
            let spaces = 4 - self.tab_column % 4;
            self.literal(&SPACES[..spaces]);
            self.tab_column += spaces;
            self.tab_start = self.doc.text.len();
            start = at + 1;
        }
        self.safe(&value[start..], source.map(|s| s + start), false);
    }

    fn literal(&mut self, value: &str) {
        self.append(value, self.style(false), None);
    }

    fn safe(&mut self, value: &str, source: Option<usize>, inline_code: bool) {
        let style = self.style(inline_code);
        let mut start = 0;
        for (offset, escaped) in value.char_indices().filter(|&(_, c)| unsafe_for_display(c)) {
            self.append(&value[start..offset], style, source.map(|s| s + start));
            self.open_line();
            let from = self.doc.text.len();
            self.doc.text.extend(escaped.escape_unicode());
            self.record_span(from, style, None);
            start = offset + escaped.len_utf8();
        }
        self.append(&value[start..], style, source.map(|s| s + start));
    }

    fn append(&mut self, value: &str, style: Style, source: Option<usize>) {
        if value.is_empty() {
            return;
        }
        let Some(source) = source.filter(|_| !self.atom_sources.is_empty()) else {
            self.append_text(value, style, source);
            return;
        };
        let mut plain = 0;
        let first = self.atom_sources.partition_point(|atom| atom.end <= source);
        for (index, atom) in self.atom_sources.iter().enumerate().skip(first) {
            if atom.start >= source + value.len() {
                break;
            }
            let start = atom.start.saturating_sub(source);
            let end = (atom.end - source).min(value.len());
            self.append_text(&value[plain..start], style, Some(source + plain));
            if self.image_start.is_some() {
                // A replaceable alt-text row can't own an annotation. Keep the
                // original alt text and project the caption after the image.
                self.append_text(&value[start..end], style, None);
            } else {
                self.emit_atom(index, style);
            }
            plain = end;
        }
        self.append_text(&value[plain..], style, Some(source + plain));
    }

    fn emit_atom(&mut self, index: usize, style: Style) {
        if std::mem::replace(&mut self.emitted_atoms[index], true) {
            return;
        }
        let source = &self.atom_sources[index];
        let start = self.doc.text.len();
        self.append_text(&self.source[source.clone()], style, Some(source.start));
        self.doc.atoms.push(start..self.doc.text.len());
    }

    fn append_text(&mut self, value: &str, style: Style, source: Option<usize>) {
        if value.is_empty() {
            return;
        }
        self.open_line();
        let start = self.doc.text.len();
        self.doc.text.push_str(value);
        self.record_span(start, style, source);
    }

    fn record_span(&mut self, start: usize, style: Style, source: Option<usize>) {
        let end = self.doc.text.len();
        let hyperlink = (self.images == 0)
            .then(|| self.links.last().and_then(|link| link.hyperlink))
            .flatten();
        let first = self
            .open
            .as_ref()
            .expect("span in an open line")
            .spans
            .start;
        if let Some(previous) = self.doc.spans[first..].last_mut()
            && previous.style == style
            && previous.hyperlink == hyperlink
            && previous.source.map(|s| s + previous.text.len()) == source
        {
            previous.text.end = end;
        } else {
            self.doc.spans.push(Span {
                text: start..end,
                style,
                source,
                hyperlink,
            });
        }
    }
}

fn safe_hyperlink(destination: &str) -> Option<String> {
    if destination.chars().any(unsafe_for_display) {
        return None;
    }
    let url = url::Url::parse(destination).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "mailto") {
        return None;
    }
    let target: String = url.into();
    crate::render::validate_text(&target).ok()?;
    Some(target)
}

fn source_offset(source: &str, value: &CowStr<'_>, range: Range<usize>) -> Option<usize> {
    // Borrowed parser strings may be just the content inside the event, e.g.
    // an inline code span without its backticks. Only map the actual subslice.
    if let CowStr::Borrowed(value) = value
        && let Some(start) = value.as_ptr().addr().checked_sub(source.as_ptr().addr())
        && (range.start..=range.end).contains(&start)
        && value.len() <= range.end - start
    {
        return Some(start);
    }
    (source.get(range.clone()) == Some(value.as_ref())).then_some(range.start)
}

/// Paint one semantic Markdown run with the shared theme and an optional application ink.
/// Returns the painted cell width, clipped to the frame. Input must be a parsed run.
/// Non-code runs inherit the background at their starting cell.
pub fn paint_run(
    frame: &mut bkpr_protocol::Frame,
    theme: &crate::Theme,
    x: u16,
    y: u16,
    run: Run<'_>,
    ink: Option<crate::Role>,
) -> u16 {
    use crate::Role;

    let style = run.style;
    let role = ink.unwrap_or_else(|| {
        if style.border {
            Role::Border
        } else if style.marker {
            Role::Muted
        } else if (style.label || style.emphasis == Emphasis::Heading)
            && (style.link || style.inline_code)
        {
            Role::Accent
        } else if style.link {
            Role::Info
        } else if let Some(token) = style.code_token {
            token.role()
        } else if style.inline_code {
            Role::Secondary
        } else {
            match style.emphasis {
                Emphasis::Heading => Role::MarkdownHeading,
                Emphasis::Strong => Role::MarkdownStrong,
                Emphasis::None if style.label => Role::Accent,
                Emphasis::None => Role::Base,
            }
        }
    });
    let background = frame
        .rows
        .get(usize::from(y))
        .and_then(|row| row.cells.get(usize::from(x)))
        .map(|cell| (cell.style.background, cell.style.background_source));
    crate::text(frame, x, y, run.text, false);
    let width =
        crate::text_width(run.text).min(usize::from(frame.size.cols.saturating_sub(x))) as u16;
    if let Some(row) = frame.rows.get_mut(usize::from(y)) {
        for cell in row
            .cells
            .iter_mut()
            .skip(usize::from(x))
            .take(usize::from(width))
        {
            let inverse = cell.style.inverse;
            if cell.width != 0 {
                cell.hyperlink = run.hyperlink.map(str::to_owned);
            }
            cell.style.clone_from(if style.fenced_code {
                theme.panel_style(role)
            } else {
                theme.style(role)
            });
            if !style.fenced_code
                && let Some(background) = background
            {
                (cell.style.background, cell.style.background_source) = background;
            }
            cell.style.inverse |= inverse;
            cell.style.bold |= style.bold;
            cell.style.italic |= style.italic;
            cell.style.underline = cell.style.underline.max(u8::from(style.link));
        }
    }
    width
}

fn unsafe_for_display(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{10eeee}' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_width;

    fn text(row: &Row<'_>) -> String {
        row.runs.iter().map(|run| run.text).collect()
    }

    #[test]
    fn styled_source_ranges_follow_reflow_and_transformation() {
        let source = "> 3. **ping *équipe*** `@agent` &amp; [run](https://example.test)\n> 4. next\n\n```rs\n  code\n\n  more\n```";
        let doc = Document::parse(source);
        let rows: Vec<_> = doc
            .wrap(80)
            .into_iter()
            .filter(|row| !row.code_header)
            .collect();
        assert_eq!(
            text(&rows[0]),
            "3. ping équipe @agent & run (https://example.test)"
        );
        assert_eq!(text(&rows[1]), "4. next");
        assert_eq!(
            rows[2..].iter().map(text).collect::<Vec<_>>(),
            ["", "  code", "", "  more"]
        );
        for (label, style) in [
            (
                "équipe",
                Style {
                    bold: true,
                    emphasis: Emphasis::Strong,
                    italic: true,
                    quote: true,
                    ..Style::default()
                },
            ),
            (
                "@agent",
                Style {
                    inline_code: true,
                    quote: true,
                    ..Style::default()
                },
            ),
            (
                "run",
                Style {
                    link: true,
                    quote: true,
                    ..Style::default()
                },
            ),
            (
                "  code",
                Style {
                    fenced_code: true,
                    ..Style::default()
                },
            ),
        ] {
            let run = rows
                .iter()
                .flat_map(|row| &row.runs)
                .find(|r| r.text == label)
                .unwrap();
            assert_eq!(run.style, style);
            assert_eq!(&source[run.source.clone().unwrap()], label);
        }
        for columns in [1, 4, 8, 17] {
            for row in doc.wrap(columns) {
                assert!(row.runs.iter().map(|r| text_width(r.text)).sum::<usize>() <= columns);
                for run in row.runs {
                    if let Some(range) = run.source {
                        assert_eq!(&source[range], run.text);
                    }
                }
            }
        }
    }

    #[test]
    fn block_spacing_keeps_tight_lists_and_literal_code_rows() {
        let doc = Document::parse(concat!(
            "\n\n# Report\n\nFirst paragraph\nwrapped in source.\n\nSecond paragraph\n\n",
            "- tight one\n- tight two\n\n> quoted one\n>\n> quoted two\n\n",
            "```\ncode one\n\n\ncode two\n```\n\n",
            "1. loose one\n\n2. loose two\n\nTail\n\n",
        ));
        assert_eq!(
            doc.wrap(80)
                .iter()
                .filter(|row| !row.code_header)
                .map(text)
                .collect::<Vec<_>>(),
            [
                "Report",
                "",
                "First paragraph",
                "wrapped in source.",
                "",
                "Second paragraph",
                "",
                "- tight one",
                "- tight two",
                "",
                "quoted one",
                "",
                "quoted two",
                "",
                "code one",
                "",
                "",
                "code two",
                "",
                "1. loose one",
                "",
                "2. loose two",
                "",
                "Tail",
            ],
        );
    }

    #[test]
    fn positioned_captions_survive_hidden_markup_without_exposing_it() {
        let source = "Before <!-- hidden [File 1] secret --> [external](https://example.test \"title [File 2]\") after [File 3].";
        let ranges = ["[File 1]", "[File 2]", "[File 3]"].map(|caption| {
            let from = source.find(caption).unwrap();
            from..from + caption.len()
        });
        let document = Document::parse_highlighted_with_atoms(source, &ranges);
        let rows = document.wrap(80);
        let visible = rows.iter().map(text).collect::<Vec<_>>().join("\n");
        assert!(
            !visible.contains("secret") && !visible.contains("title") && !visible.contains("<!--")
        );
        let runs = rows
            .iter()
            .flat_map(|row| row.runs.iter())
            .collect::<Vec<_>>();
        assert_eq!(
            runs.iter()
                .filter_map(|run| run.source.as_ref().filter(|source| ranges.contains(source)))
                .collect::<Vec<_>>(),
            ranges.iter().collect::<Vec<_>>(),
        );
        assert!(
            runs.iter().any(|run| run.text == "external"
                && run.hyperlink == Some("https://example.test/")),
            "{runs:?}"
        );
    }

    #[test]
    fn positioned_caption_in_link_destination_preserves_the_uri() {
        let caption = "[File 1]";
        let source = "[site](<https://example.test/a[File 1]>) then typed [File 1]";
        let start = source.find(caption).unwrap();
        let range = start..start + caption.len();
        let document = Document::parse_highlighted_with_atoms(source, std::slice::from_ref(&range));
        let rows = document.wrap(80);
        assert_eq!(
            text(&rows[0]),
            "site (https://example.test/a[File 1]) then typed [File 1]"
        );
        let mut frame = crate::blank(bkpr_protocol::Size {
            cols: 80,
            rows: 1,
            cell_width: 8,
            cell_height: 16,
        });
        let theme = crate::Theme::default();
        let mut x = 0;
        let mut annotated = Vec::new();
        for run in rows.into_iter().flat_map(|row| row.runs) {
            if run.source.as_ref() == Some(&range) {
                annotated.push(run.text);
            }
            x += paint_run(&mut frame, &theme, x, 0, run, None);
        }
        assert_eq!(annotated, [caption]);
        assert_eq!(
            frame.rows[0].cells[0].hyperlink.as_deref(),
            Some("https://example.test/a[File%201]")
        );
    }

    #[test]
    fn literal_caption_survives_parsed_brackets_and_combining_marks() {
        let source = "[File 1] then [File 2]\u{301}.\n\n[File 1]: /real";
        let ranges = ["[File 1]", "[File 2]"].map(|caption| {
            let from = source.find(caption).unwrap();
            from..from + caption.len()
        });
        let document = Document::parse_highlighted_with_atoms(source, &ranges);
        let rows = document.wrap(80);
        assert_eq!(text(&rows[0]), "[File 1] (/real) then [File 2]\u{301}.");
        for range in ranges {
            assert!(rows[0].runs.iter().any(|run| {
                run.source.as_ref() == Some(&range) && run.text == &source[range.clone()]
            }));
        }
    }

    #[test]
    fn quoted_and_list_captions_keep_their_action_at_narrow_widths() {
        for source in ["> [Image 1]\n", "> - [Image 1]\n"] {
            let start = source.find("[Image 1]").unwrap();
            let atom = start..start + "[Image 1]".len();
            let document =
                Document::parse_highlighted_with_atoms(source, std::slice::from_ref(&atom));
            for columns in 9..=14 {
                let rows = document.wrap(columns);
                assert!(
                    rows.iter()
                        .all(|row| crate::text_width(&text(row)) <= columns)
                );
                assert_eq!(
                    rows.iter()
                        .flat_map(|row| &row.runs)
                        .filter(|run| run.source.as_ref() == Some(&atom))
                        .map(|run| run.text)
                        .collect::<Vec<_>>(),
                    ["[Image 1]"]
                );
            }
        }
    }

    #[test]
    fn normalized_inline_code_keeps_exact_caption_in_place() {
        for source in [
            "`first\n[File 1] end`",
            "`[File 1] first\n[File 1] end`",
            "> - `` first\r\n>   [File 1] end ``",
            "| Code |\n| --- |\n| `first\\|[File 1] end` |",
        ] {
            let start = source.rfind("[File 1]").unwrap();
            let caption = start..start + "[File 1]".len();
            let baseline = Document::parse(source);
            let document =
                Document::parse_highlighted_with_atoms(source, std::slice::from_ref(&caption));
            let rows = document.wrap(80);
            assert_eq!(
                rows.iter().map(text).collect::<Vec<_>>(),
                baseline.wrap(80).iter().map(text).collect::<Vec<_>>(),
                "{source:?}",
            );
            let mut references = rows
                .iter()
                .flat_map(|row| &row.runs)
                .filter(|run| run.source.as_ref() == Some(&caption));
            let run = references.next().expect("exact source range");
            assert_eq!(run.text, "[File 1]");
            assert!(run.style.inline_code);
            assert!(references.next().is_none());
        }
    }

    #[test]
    fn markdown_keeps_host_controls_and_remote_images_inert() {
        let doc = Document::parse(
            "<img src=\"bad\">\n\nA &#27;\u{10eeee}\u{202e} ![alt](https://hidden.test) [link](<javascript:&#7;hi>)",
        );
        let rows = doc.wrap(100);
        assert_eq!(rows.len(), 1);
        let row = text(&rows[0]);
        assert!(row.contains(r"A \u{1b}\u{10eeee}\u{202e} [image: alt] link (javascript:\u{7}hi)"));
        assert!(!row.contains("hidden.test"));
        assert!(row.chars().all(|c| !unsafe_for_display(c)));
    }

    #[test]
    fn nested_quote_gutter_compacts_for_a_representable_wide_grapheme() {
        let glyph = "क्क्क";
        let too_wide = "क्".repeat(5) + "क";
        let source = format!("> > {glyph} {too_wide}");
        let doc = Document::parse(&source);
        let start = source.find(glyph).unwrap();

        for columns in [3, 4, 5] {
            let rows = doc.wrap(columns);
            let row = &rows[0];
            assert_eq!(text(row), glyph);
            assert_eq!(row.runs[0].source, Some(start..start + glyph.len()));
            assert!(row.quote_columns + text_width(glyph) <= columns);
            assert!(rows.iter().skip(1).any(|row| text(row) == "�"));
        }
    }

    #[test]
    fn reflow_keeps_cross_span_graphemes_and_narrow_nested_body() {
        let source = format!("{}**e**\u{301}界x", "> ".repeat(512));
        let doc = Document::parse(&source);
        let wide = doc.wrap(12);
        assert_eq!(wide[0].runs[0].text, "e\u{301}");
        assert!(wide[0].runs[0].style.bold);
        assert_eq!(wide[0].runs[0].source, None);
        assert!(wide[0].quote_columns + text_width(&text(&wide[0])) <= 12);
        let narrow = doc.wrap(1);
        assert_eq!(
            narrow.iter().map(text).collect::<Vec<_>>(),
            ["e\u{301}", "�", "x"]
        );
        assert_eq!(
            doc.wrap(2).iter().map(text).collect::<Vec<_>>(),
            ["e\u{301}", "界", "x"]
        );
    }

    #[test]
    fn a_narrow_layout_serves_tail_rows_without_materializing_offscreen_runs() {
        let prefix = "x".repeat(4096);
        let source = format!("{prefix}\n\n> **e**\u{301}界y");
        let doc = Document::parse(&source);
        let mut layout = Layout::default();
        doc.layout(1, &mut layout);
        assert_eq!(layout.len(), prefix.len() + 4);

        let row = doc.row(&layout, prefix.len() - 1).unwrap();
        assert_eq!(row.join_spaces, None);
        assert_eq!(row.runs().next().unwrap().source, Some(4095..4096));
        let row = doc.row(&layout, prefix.len()).unwrap();
        assert!(row.runs().next().is_none());
        let row = doc.row(&layout, prefix.len() + 1).unwrap();
        assert_eq!(row.join_spaces, Some(0));
        let run = row.runs().next().unwrap();
        assert_eq!(run.text, "e\u{301}");
        assert!(run.style.bold && run.style.quote && run.source.is_none());
        let replacement = doc
            .row(&layout, prefix.len() + 2)
            .unwrap()
            .runs()
            .next()
            .unwrap();
        assert_eq!(replacement.text, "�");
        assert!(replacement.source.is_none());

        doc.layout(0, &mut layout);
        assert!(layout.is_empty() && doc.row(&layout, 0).is_none());
    }

    #[test]
    fn word_breaks_never_trim_code_spaces_or_cut_a_grapheme() {
        let doc = Document::parse("`a  b`\n\nx  \u{301}z");
        let rows = doc.wrap(1);
        assert_eq!(
            rows.iter().map(text).collect::<Vec<_>>(),
            ["a", " ", " ", "b", "", "x", " \u{301}", "z"]
        );
    }

    #[test]
    fn tables_keep_columns_wrapped_cells_alignment_and_source_ranges() {
        let source = "| Work | Status | Count |\n| :--- | :---: | ---: |\n| 界**e**\u{301} | a long status with words to wrap | 12 |\n| Empty | | 3 |";
        let document = Document::parse(source);
        for width in [0, 1, 2, 8, 24, 35, 48, 80] {
            let rows = document.wrap(width);
            assert_eq!(rows.is_empty(), width == 0);
            for row in &rows {
                assert!(
                    row.runs
                        .iter()
                        .map(|run| text_width(run.text))
                        .sum::<usize>()
                        <= width
                );
                for run in &row.runs {
                    if let Some(range) = &run.source {
                        assert_eq!(&source[range.clone()], run.text);
                    }
                }
            }
            if width >= 35 {
                let lines: Vec<_> = rows.iter().map(text).collect();
                assert!(lines.first().unwrap().starts_with('╭'));
                assert!(lines.last().unwrap().ends_with('╯'));
                let table_width = text_width(&lines[0]);
                assert!(lines.iter().all(|line| text_width(line) == table_width));
                assert!(lines.iter().any(|line| line.contains("界e\u{301}")));
                assert!(lines.iter().any(|line| line.ends_with("12 │")));
                assert!(
                    rows.iter()
                        .flat_map(|row| &row.runs)
                        .any(|run| { run.text == "Count" && run.style.label && run.style.bold })
                );
            } else if width == 24 {
                let lines: Vec<_> = rows.iter().map(text).collect();
                assert!(lines.iter().any(|line| line == "Status"));
                assert!(lines.iter().any(|line| line == "  a long status with"));
            }
        }
    }

    #[test]
    fn code_wraps_keep_tabs_indentation_and_literal_spaces_distinct_from_prose() {
        let document = Document::parse(
            "```rust\n\tif 界 {\n\t\tcall(\"a  b Cafe\u{301}\");\n\t}\n```\n\nordinary words wrap here",
        );
        for width in [1, 2, 3, 12, 32] {
            let rows = document.wrap(width);
            let mut logical = String::new();
            for row in &rows {
                assert!(text_width(&text(row)) <= width);
                if row.code_header {
                    continue;
                }
                let code = row.runs.iter().any(|run| run.style.fenced_code);
                if code {
                    for run in row.runs.iter().filter(|run| !run.style.marker) {
                        logical.push_str(run.text);
                    }
                    if row.join_spaces.is_none() {
                        logical.push('\n');
                    }
                }
            }
            let wide = if width == 1 { "�" } else { "界" };
            assert_eq!(
                logical,
                format!("    if {wide} {{\n        call(\"a  b Cafe\u{301}\");\n    }}\n")
            );
        }
    }

    #[test]
    fn tab_stops_follow_display_columns_across_syntax_fragments_and_lines() {
        let source = "```rust\nlet Cafe\u{301} = \"\u{1f469}\u{200d}\u{1f4bb}\";\tlet n = 1;\t// hi\n\treturn n;\n```";
        for parse in [Document::parse, Document::parse_highlighted] {
            let document = parse(source);
            let rows: Vec<_> = document
                .wrap(80)
                .iter()
                .filter(|row| !row.code_header)
                .map(text)
                .collect();
            assert_eq!(
                rows,
                [
                    "let Cafe\u{301} = \"\u{1f469}\u{200d}\u{1f4bb}\";    let n = 1;  // hi",
                    "    return n;",
                ]
            );
        }
    }

    #[test]
    fn only_resolved_attachment_images_replace_alt_text_in_source_order() {
        let document = Document::parse(
            "Before ![diagram 界](attachment:owned) after.\n\n![missing](attachment:missing)\n\n![remote](https://example.test/no-fetch.png)\n\nAfter",
        );
        assert_eq!(document.images().len(), 2);
        let mut layout = Layout::default();
        document.layout_illustrations(24, (10, 20), true, &mut layout, |image| {
            (image == 0).then_some(IllustrationImage::Sized {
                width: 700,
                height: 166,
            })
        });
        let block = &layout.illustrations()[0];
        assert_eq!(
            block.rows.len(),
            Illustration::new(24, 10, 20, true).height()
        );
        assert_eq!(block.columns, 0..24);
        assert_eq!(block.image, 0);
        assert!(
            document
                .row(&layout, block.rows.start)
                .unwrap()
                .runs()
                .next()
                .is_none()
        );
        let lines: Vec<String> = (0..layout.len())
            .map(|index| {
                document
                    .row(&layout, index)
                    .unwrap()
                    .runs()
                    .map(|run| run.text)
                    .collect()
            })
            .collect();
        assert!(lines.iter().position(|line| line == "Before ").unwrap() < block.rows.start);
        assert!(lines.iter().position(|line| line == " after.").unwrap() >= block.rows.end);
        assert!(lines.iter().any(|line| line == "[image: missing]"));
        assert!(lines.iter().any(|line| line == "[image: remote]"));
        assert_eq!(document.images()[0].alt_text, "[image: diagram 界]");
    }

    #[test]
    fn mounted_illustration_preserves_alt_metadata_and_the_source_caption() {
        use bkpr_protocol::{Image, PixelFormat, Size};
        use std::sync::Arc;

        let caption = "[File 2]";
        let destination = "attachment:194a6846-c404-4d05-b732-1767715127b0";
        let source = format!("Before ![diagram {caption}]({destination}) then typed {caption}.");
        let start = source.find(caption).unwrap();
        let range = start..start + caption.len();
        let document =
            Document::parse_highlighted_with_atoms(&source, std::slice::from_ref(&range));
        let [link] = document.images() else {
            panic!("expected one illustration");
        };
        assert_eq!(link.alt_text, "[image: diagram [File 2]]");

        let size = Size {
            cols: 36,
            rows: 20,
            cell_width: 8,
            cell_height: 16,
        };
        let mut layout = Layout::default();
        document.layout_illustrations(
            size.cols.into(),
            (size.cell_width, size.cell_height),
            true,
            &mut layout,
            |image| {
                (document.images()[image].destination == destination).then_some(
                    IllustrationImage::Sized {
                        width: 2,
                        height: 2,
                    },
                )
            },
        );
        let [block] = layout.illustrations() else {
            panic!("expected one resolved illustration");
        };
        let image = Arc::new(Image {
            id: 1,
            generation: 1,
            width: 2,
            height: 2,
            format: PixelFormat::Rgba,
            pixels: vec![255; 2 * 2 * 4],
            source: None,
        });
        let mut frame = crate::blank(size);
        assert!(block.mount(&mut frame, &image, (0, block.rows.start as i32)));
        assert_eq!(frame.placements.len(), 1);
        assert!(Arc::ptr_eq(&frame.images[0], &image));

        let mut annotated = Vec::new();
        let mut visible = String::new();
        let theme = crate::Theme::default();
        for y in 0..layout.len() {
            let mut x = 0;
            for run in document.row(&layout, y).unwrap().runs() {
                if run.source.as_ref() == Some(&range) {
                    assert_eq!(run.text, caption);
                    annotated.push(y);
                }
                visible.push_str(run.text);
                x += paint_run(&mut frame, &theme, x, y as u16, run, None);
            }
        }
        assert_eq!(annotated, [block.rows.end]);
        assert_eq!(visible, "Before [File 2] then typed [File 2].");
    }

    #[test]
    fn consecutive_narrow_illustrations_share_rows_and_wrap() {
        let document =
            Document::parse("![a](attachment:a)\n\n![b](attachment:b)\n\n![c](attachment:c)");
        let mut layout = Layout::default();
        document.layout_illustrations(60, (10, 20), true, &mut layout, |_| {
            Some(IllustrationImage::Sized {
                width: 100,
                height: 100,
            })
        });
        let blocks = layout.illustrations();
        assert_eq!(blocks.len(), 3);
        let height = Illustration::new(60, 10, 20, true).height();
        assert_eq!(height, 12);
        assert_eq!(blocks[0].rows, 0..12);
        assert_eq!(blocks[1].rows, 0..12);
        assert_eq!(blocks[2].rows, 12..24);
        assert_eq!(blocks[0].columns, 0..24);
        assert_eq!(blocks[1].columns, 25..49);
        assert_eq!(blocks[2].columns, 0..60);
        assert_eq!(layout.len(), 24);
    }

    #[test]
    fn a_block_keeps_its_own_rows_between_flowing_images() {
        let document =
            Document::parse("![a](attachment:a)\n\n![b](attachment:b)\n\n![c](attachment:c)");
        for (rows, taken) in [(1, 1), (30, 30), (0, 1)] {
            let mut layout = Layout::default();
            document.layout_illustrations(60, (10, 20), true, &mut layout, |index| {
                Some(if index == 1 {
                    IllustrationImage::Block { rows }
                } else {
                    IllustrationImage::Sized {
                        width: 100,
                        height: 100,
                    }
                })
            });
            let blocks = layout.illustrations();
            assert_eq!(blocks.len(), 3);
            assert_eq!(blocks[1].columns, 0..60);
            assert_eq!(blocks[1].rows.len(), taken);
            assert!(blocks[0].rows.end <= blocks[1].rows.start);
            assert!(blocks[1].rows.end <= blocks[2].rows.start);
            assert_eq!(layout.len(), blocks[2].rows.end);
        }
    }

    #[test]
    fn a_quoted_block_leaves_room_for_the_quote_marks() {
        let document = Document::parse("> > ![a](attachment:a)");
        let mut layout = Layout::default();
        document.layout_illustrations(60, (10, 20), true, &mut layout, |_| {
            Some(IllustrationImage::Block { rows: 4 })
        });
        let block = &layout.illustrations()[0];
        assert_eq!((block.columns.clone(), block.rows.len()), (3..60, 4));
    }

    #[test]
    fn wide_illustrations_keep_full_rows_while_narrow_neighbors_flow() {
        for width in [700, 100] {
            let document = Document::parse("![a](attachment:a)\n\n![b](attachment:b)");
            let mut layout = Layout::default();
            document.layout_illustrations(60, (10, 20), true, &mut layout, |_| {
                Some(IllustrationImage::Sized { width, height: 166 })
            });
            let blocks = layout.illustrations();
            assert_eq!(blocks.len(), 2);
            assert_eq!(blocks[0].rows, 0..12);
            if width == 700 {
                assert_eq!(blocks[0].columns, 0..60);
                assert_eq!(blocks[1].rows, 12..24);
                assert_eq!(blocks[1].columns, 0..60);
            } else {
                // 100x166 is height-limited, so both fit side by side.
                assert_eq!(blocks[1].rows, 0..12);
                assert_eq!(blocks[0].columns, 0..15);
                assert_eq!(blocks[1].columns, 16..31);
            }
        }
    }

    #[test]
    fn mixed_prose_breaks_illustration_flow() {
        let document = Document::parse("![a](attachment:a)\n\nBetween\n\n![b](attachment:b)");
        let mut layout = Layout::default();
        document.layout_illustrations(60, (10, 20), true, &mut layout, |_| {
            Some(IllustrationImage::Sized {
                width: 100,
                height: 100,
            })
        });
        let blocks = layout.illustrations();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].rows, 0..12);
        assert_eq!(blocks[0].columns, 0..60);
        assert!(blocks[1].rows.start > blocks[0].rows.end);
        assert_eq!(blocks[1].columns, 0..60);
        let between = (blocks[0].rows.end..blocks[1].rows.start).any(|index| {
            document
                .row(&layout, index)
                .unwrap()
                .runs()
                .any(|run| run.text.contains("Between"))
        });
        assert!(between);
    }

    #[test]
    fn whitespace_between_illustrations_flows() {
        let document = Document::parse("![a](attachment:a) ![b](attachment:b)");
        let mut layout = Layout::default();
        document.layout_illustrations(60, (10, 20), true, &mut layout, |_| {
            Some(IllustrationImage::Sized {
                width: 100,
                height: 100,
            })
        });
        let blocks = layout.illustrations();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].rows, 0..12);
        assert_eq!(blocks[1].rows, 0..12);
        assert_eq!(blocks[0].columns, 0..24);
        assert_eq!(blocks[1].columns, 25..49);
    }

    #[test]
    fn empty_table_between_illustrations_breaks_flow() {
        let document = Document::parse(
            "![a](attachment:a)\n\n|  |  |\n| --- | --- |\n|  |  |\n\n![b](attachment:b)",
        );
        let mut layout = Layout::default();
        document.layout_illustrations(60, (10, 20), true, &mut layout, |_| {
            Some(IllustrationImage::Sized {
                width: 100,
                height: 100,
            })
        });
        let blocks = layout.illustrations();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].rows, 0..12);
        assert_eq!(blocks[0].columns, 0..60);
        assert!(blocks[1].rows.start > blocks[0].rows.end);
        assert_eq!(blocks[1].columns, 0..60);
    }

    #[test]
    fn pending_and_unsupported_illustrations_retain_full_width_fallback_rows() {
        let document = Document::parse("![a](attachment:a)\n\n![b](attachment:b)");
        let mut pending = Layout::default();
        document.layout_illustrations(60, (10, 20), true, &mut pending, |image| {
            Some(if image == 0 {
                IllustrationImage::Pending
            } else {
                IllustrationImage::Sized {
                    width: 100,
                    height: 100,
                }
            })
        });
        let blocks = pending.illustrations();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].rows, 0..12);
        assert_eq!(blocks[0].columns, 0..60);
        assert_eq!(blocks[1].rows, 12..24);
        assert_eq!(blocks[1].columns, 0..60);

        let mut plain = Layout::default();
        document.layout_illustrations(60, (10, 20), false, &mut plain, |_| {
            Some(IllustrationImage::Pending)
        });
        let blocks = plain.illustrations();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].rows.len(), 1);
        assert_eq!(blocks[1].rows.len(), 1);
        assert_eq!(blocks[0].columns, 0..60);
        assert_eq!(blocks[1].columns, 0..60);
        assert!(blocks[1].rows.start > blocks[0].rows.end);
    }

    #[test]
    fn highlighted_code_keeps_language_tokens_and_exact_text_through_wraps() {
        let body =
            "// comment\nfn main() {\n    let value = 42;\n    println!(\"Cafe\u{301} 界\");\n}\n";
        let source = format!("```rust\n{body}```");
        let document = Document::parse_highlighted(&source);
        for width in [1, 2, 12, 80] {
            let rows = document.wrap(width);
            assert!(
                rows.iter()
                    .filter(|row| row.code_header)
                    .map(text)
                    .collect::<String>()
                    .contains("Rust")
            );
            let mut copied = String::new();
            for row in rows.iter().filter(|row| !row.code_header) {
                assert!(text_width(&text(row)) <= width);
                copied.push_str(&text(row));
                if row.join_spaces.is_none() {
                    copied.push('\n');
                }
                for run in &row.runs {
                    if let Some(range) = &run.source {
                        assert_eq!(&source[range.clone()], run.text);
                    }
                }
            }
            assert_eq!(
                copied,
                if width == 1 {
                    body.replace('界', "�")
                } else {
                    body.into()
                }
            );
        }
        let rows = document.wrap(80);
        for (label, token) in [
            ("fn", CodeToken::Keyword),
            ("42", CodeToken::Number),
            ("comment", CodeToken::Comment),
            ("Cafe\u{301}", CodeToken::String),
        ] {
            assert!(
                rows.iter()
                    .flat_map(|row| &row.runs)
                    .any(|run| run.text.contains(label) && run.style.code_token == Some(token))
            );
        }
        let unknown_document =
            Document::parse_highlighted("```unknown-language\nliteral  code\n```");
        let unknown = unknown_document.wrap(80);
        assert!(text(&unknown[0]).contains("unknown-language"));
        assert_eq!(text(&unknown[1]), "literal  code");
    }

    #[test]
    fn hyperlinks_wrap_with_labels_without_activating_unsafe_destinations() {
        let cases = [
            (
                "[**e**\u{301}界](HTTPS://EXAMPLE.TEST/a) after".to_owned(),
                Some("https://example.test/a"),
            ),
            (
                "<reader@example.test> after".to_owned(),
                Some("mailto:reader@example.test"),
            ),
            ("[relative](../document) after".to_owned(), None),
            ("[custom](javascript:alert(1)) after".to_owned(), None),
            (
                "[control](<https://example.test/\u{1b}>) after".to_owned(),
                None,
            ),
            (
                format!("[long](https://example.test/{}) after", "a".repeat(8192)),
                None,
            ),
        ];
        for (source, target) in cases {
            let document = Document::parse(&source);
            for columns in [8, 24] {
                let mut layout = Layout::default();
                document.layout(columns, &mut layout);
                let mut frame = crate::blank(bkpr_protocol::Size {
                    cols: columns as u16,
                    rows: 8,
                    cell_width: 8,
                    cell_height: 16,
                });
                let theme = crate::Theme::default();
                for index in 0..layout.len().min(8) {
                    let mut x = 0;
                    for run in document.row(&layout, index).unwrap().runs() {
                        x += paint_run(&mut frame, &theme, x, index as u16, run, None);
                    }
                }
                assert_eq!(frame.rows[0].cells[0].hyperlink.as_deref(), target);
                for cell in frame.rows.iter().flat_map(|row| &row.cells) {
                    crate::render::validate_text(&cell.text).unwrap();
                }
                let last = document.row(&layout, layout.len() - 1).unwrap();
                let plain = last.runs().find(|run| run.text.contains("after")).unwrap();
                assert!(plain.hyperlink.is_none());
            }
        }
    }

    #[test]
    fn authored_emphasis_keeps_other_ink_and_hyperlink_owners() {
        use crate::{ColorProbe, Role, Theme, ThemeStyles};
        use bkpr_protocol::{ColorSource, Size};

        let mut theme = Theme::default();
        theme.update(&ColorProbe::default(), 0, |_| {
            let base = std::array::from_fn(|index| {
                let mut style = crate::default_style();
                style.foreground_source = ColorSource::Palette(index as u8);
                style
            });
            ThemeStyles {
                selected: base.clone(),
                panel: base.clone(),
                base,
            }
        });
        let source = "# Title **Nested** [Title link](https://example.test/a)\n\n\
            Plain **Bold [Bold link](https://example.test/b) `Inline` @peer**\n\n\
            | Column | **Bold column** |\n| --- | --- |\n| Body | Value |\n\n\
            ```rust\nfn main() {}\n```";
        let document = Document::parse_highlighted(source);
        let rows = document.wrap(80);
        let mut frame = crate::blank(Size {
            cols: 80,
            rows: rows.len() as u16,
            cell_width: 8,
            cell_height: 16,
        });
        let mut shown = Vec::new();
        for (y, row) in rows.into_iter().enumerate() {
            let mut x = 0;
            for run in row.runs {
                let range = run.source.clone();
                let text = run.text.trim();
                let leading = text_width(&run.text[..run.text.len() - run.text.trim_start().len()]);
                let override_ink = (text == "@peer").then_some(Role::Secondary);
                let width = paint_run(&mut frame, &theme, x, y as u16, run, override_ink);
                shown.push((text, usize::from(x) + leading, y, range));
                x += width;
            }
        }
        for (text, role, bold, link) in [
            ("Title", Role::MarkdownHeading, true, None),
            ("Nested", Role::MarkdownHeading, true, None),
            (
                "Title link",
                Role::Accent,
                true,
                Some("https://example.test/a"),
            ),
            ("Plain", Role::Base, false, None),
            ("Bold", Role::MarkdownStrong, true, None),
            (
                "Bold link",
                Role::Info,
                true,
                Some("https://example.test/b"),
            ),
            ("Inline", Role::Secondary, true, None),
            ("@peer", Role::Secondary, true, None),
            ("Column", Role::Accent, true, None),
            ("Bold column", Role::MarkdownStrong, true, None),
            ("fn", Role::Accent, false, None),
        ] {
            let (_, x, y, range) = shown.iter().find(|&(shown, ..)| *shown == text).unwrap();
            let cell = &frame.rows[*y].cells[*x];
            assert_eq!(
                cell.style.foreground_source,
                ColorSource::Palette(role as u8),
                "{text}"
            );
            assert_eq!(cell.style.bold, bold, "{text}");
            assert_eq!(cell.style.underline, u8::from(link.is_some()), "{text}");
            assert_eq!(cell.hyperlink.as_deref(), link, "{text}");
            assert_eq!(source[range.clone().unwrap()].trim(), text);
        }
        let (_, x, y, _) = shown
            .iter()
            .find(|(text, ..)| text.contains("Rust"))
            .unwrap();
        assert_eq!(
            frame.rows[*y].cells[*x].style.foreground_source,
            ColorSource::Palette(Role::Accent as u8)
        );
    }

    #[test]
    fn quote_face_underlies_matching_rails_but_not_the_code_body() {
        use crate::{ColorProbe, Rect, Role, Theme, ThemeStyles};
        use bkpr_protocol::{ColorSource, Size};

        let background = [24, 28, 38];
        let code = [11, 13, 19];
        let mut theme = Theme::default();
        for truecolor in [false, true] {
            theme.update(
                &ColorProbe {
                    truecolor,
                    background: Some(background),
                    foreground: Some([226, 232, 247]),
                    ..Default::default()
                },
                0,
                |_| {
                    let base = std::array::from_fn(|_| crate::default_style());
                    let mut panel = base.clone();
                    panel[Role::Base as usize].background = code;
                    panel[Role::Base as usize].background_source = ColorSource::Rgb(code);
                    ThemeStyles {
                        selected: base.clone(),
                        base,
                        panel,
                    }
                },
            );
            let doc = Document::parse(
                "> outer words wrap around here\n>\n> > inner\n>\n> ```text\n> code()\n> ```\n\noutside",
            );
            let mut layout = Layout::default();
            doc.layout(16, &mut layout);
            let mut frame = crate::blank(Size {
                cols: 20,
                rows: layout.len() as u16,
                cell_width: 10,
                cell_height: 20,
            });
            let outer = doc.row(&layout, 0).unwrap();
            let inner = (0..layout.len())
                .find(|&index| {
                    doc.row(&layout, index)
                        .unwrap()
                        .runs()
                        .any(|run| run.text == "inner")
                })
                .unwrap();
            let fenced = (inner..layout.len())
                .find(|&index| {
                    doc.row(&layout, index)
                        .unwrap()
                        .runs()
                        .any(|run| run.text == "code()")
                })
                .unwrap();
            assert!(outer.join_spaces.is_some());
            for index in 0..layout.len() {
                let row = doc.row(&layout, index).unwrap();
                let content = row.paint_background(
                    &mut frame,
                    &theme,
                    Rect {
                        x: 2,
                        y: index as u16,
                        width: 16,
                        height: 1,
                    },
                );
                let mut x = content.x;
                for run in row.runs() {
                    x += paint_run(&mut frame, &theme, x, content.y, run, None);
                }
            }

            let tint = frame.rows[0].cells[2].style.background_source;
            if truecolor {
                assert!(matches!(tint, ColorSource::Rgb(rgb) if rgb != background));
            } else {
                assert_eq!(tint, ColorSource::Default);
            }
            for index in 0..=fenced {
                let cells = &frame.rows[index].cells;
                assert_eq!(cells[2].text, "▎", "outer rail missing on row {index}");
                assert_eq!(cells[2].style.background_source, tint);
                assert_eq!(cells[3].style.background_source, tint);
                assert_eq!(cells[19].style.background_source, ColorSource::Default);
            }
            let cells = &frame.rows[inner].cells;
            assert_eq!(cells[3].text, "▎");
            assert_eq!(
                cells[3].style.foreground_source,
                cells[2].style.foreground_source
            );
            assert_eq!(cells[5].text, "i");
            assert_eq!(cells[5].style.background_source, tint);
            let cells = &frame.rows[fenced].cells;
            assert_eq!(cells[4].text, "c");
            assert!(
                cells[4..18]
                    .iter()
                    .all(|cell| cell.style.background_source == ColorSource::Rgb(code))
            );
            let outside = &frame.rows.last().unwrap().cells;
            assert_eq!(outside[2].text, "o");
            assert_eq!(outside[2].style.background_source, ColorSource::Default);
        }
    }

    #[test]
    fn quote_images_fit_and_pack_only_inside_the_same_container() {
        let doc = Document::parse(
            "> ![one](attachment:one)\n>\n> ![two](attachment:two)\n\n> ![three](attachment:three)\n\n![four](attachment:four)",
        );
        let mut layout = Layout::default();
        doc.layout_illustrations(24, (10, 20), true, &mut layout, |_| {
            Some(IllustrationImage::Sized {
                width: 60,
                height: 100,
            })
        });
        let [one, two, three, four] = layout.illustrations() else {
            panic!("expected four image slots");
        };
        assert_eq!(one.rows, two.rows);
        assert!(one.columns.start == 2 && one.columns.end < two.columns.start);
        assert!(two.rows.end < three.rows.start);
        assert!(three.rows.end < four.rows.start);
        assert_eq!(three.columns, 2..24);
        assert_eq!(four.columns, 0..24);

        doc.layout_illustrations(24, (10, 20), false, &mut layout, |_| {
            Some(IllustrationImage::Pending)
        });
        assert_eq!(layout.illustrations()[0].columns, 2..24);
        assert_eq!(layout.illustrations()[0].rows.len(), 1);
    }

    #[test]
    fn empty_nested_quote_does_not_join_images_from_separate_quote_blocks() {
        let doc = Document::parse("> ![one](attachment:a)\n\n> >\n>\n> ![two](attachment:b)");
        let mut layout = Layout::default();
        doc.layout_illustrations(24, (10, 20), true, &mut layout, |_| {
            Some(IllustrationImage::Sized {
                width: 60,
                height: 100,
            })
        });
        let [one, two] = layout.illustrations() else {
            panic!("expected two image slots");
        };
        assert_eq!(one.columns, 2..24);
        assert_eq!(two.columns, 2..24);
        assert!(one.rows.end < two.rows.start);
        let separator = doc.row(&layout, one.rows.end).unwrap();
        assert_eq!(separator.quote.columns(), 0);
        assert!(separator.runs().next().is_none());
    }

    #[test]
    fn code_background_covers_blank_rows_and_padding_without_changing_prose() {
        use crate::{ColorProbe, Rect, Role, Theme, ThemeStyles};
        use bkpr_protocol::{ColorSource, Size};
        let mut theme = Theme::default();
        theme.update(&ColorProbe::default(), 0, |_| {
            let base: [bkpr_protocol::Style; Role::COUNT] = std::array::from_fn(|_| {
                let mut style = crate::default_style();
                style.background_source = ColorSource::Palette(7);
                style
            });
            let mut panel = base.clone();
            for style in &mut panel {
                style.background_source = ColorSource::Palette(0);
            }
            ThemeStyles {
                selected: base.clone(),
                base,
                panel,
            }
        });
        let document =
            Document::parse_highlighted("Before\n\n```rust\nfn main() {}\n\n```\n\nAfter");
        let mut layout = Layout::default();
        document.layout(16, &mut layout);
        let mut frame = crate::blank(Size {
            cols: 20,
            rows: 20,
            cell_width: 9,
            cell_height: 20,
        });
        for row in &mut frame.rows {
            for cell in &mut row.cells {
                cell.style.clone_from(theme.style(Role::Base));
            }
        }
        for index in 0..layout.len() {
            let row = document.row(&layout, index).unwrap();
            let code = row
                .line
                .as_ref()
                .is_some_and(|line| document.lines[line.range.line].verbatim);
            let mut x = row
                .paint_background(
                    &mut frame,
                    &theme,
                    Rect {
                        x: 2,
                        y: index as u16,
                        width: 16,
                        height: 1,
                    },
                )
                .x;
            for run in row.runs() {
                x += paint_run(&mut frame, &theme, x, index as u16, run, None);
            }
            let expected = ColorSource::Palette(if code { 0 } else { 7 });
            assert!(
                frame.rows[index].cells[2..18]
                    .iter()
                    .all(|cell| cell.style.background_source == expected)
            );
            assert_eq!(
                frame.rows[index].cells[19].style.background_source,
                ColorSource::Palette(7)
            );
        }
    }
}
