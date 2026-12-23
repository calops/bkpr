//! Width-specific table composition over borrowed Markdown cell text.
use super::{Document, Layout, LayoutRow, LineView, QuoteLayout, RowRange, Run, Style, TextLayout};
use pulldown_cmark::Alignment;
use std::ops::Range;

#[derive(Debug)]
pub(super) struct Table {
    pub(super) lines: Range<usize>,
    rows: Vec<Vec<usize>>,
    alignments: Vec<Alignment>,
}

pub(super) struct Builder {
    table: Table,
}

impl Builder {
    pub(super) fn new(start: usize, alignments: Vec<Alignment>) -> Self {
        Self {
            table: Table {
                lines: start..start,
                rows: Vec::new(),
                alignments,
            },
        }
    }

    pub(super) fn start_row(&mut self) {
        self.table.rows.push(Vec::new());
    }

    pub(super) fn cell(&mut self, line: usize) {
        self.table
            .rows
            .last_mut()
            .expect("open table row")
            .push(line);
    }

    pub(super) fn header(&self) -> bool {
        self.table.rows.len() == 1
    }

    pub(super) fn finish(mut self, end: usize) -> Table {
        self.table.lines.end = end;
        self.table
    }
}

#[derive(Debug)]
pub(super) struct Cell {
    range: Option<RowRange>,
    before: usize,
    after: usize,
    rule: usize,
    separator: &'static str,
    prefix: &'static str,
}

impl Cell {
    fn text(range: RowRange) -> Self {
        Self {
            range: Some(range),
            before: 0,
            after: 0,
            rule: 0,
            separator: "",
            prefix: "",
        }
    }

    pub(super) fn runs<'a>(&self, document: &'a Document) -> impl Iterator<Item = Run<'a>> {
        let line = self.range.map(|range| LineView {
            document,
            range,
            prefix: [""; 2],
        });
        let generated = |text, count| {
            (0..count).map(move |_| Run {
                text,
                style: Style {
                    marker: true,
                    border: true,
                    ..Style::default()
                },
                source: None,
                hyperlink: None,
            })
        };
        generated(self.prefix, usize::from(!self.prefix.is_empty()))
            .chain(generated(" ", self.before))
            .chain(line.into_iter().flat_map(LineView::runs))
            .chain(generated("─", self.rule))
            .chain(generated(" ", self.after))
            .chain(generated(
                self.separator,
                usize::from(!self.separator.is_empty()),
            ))
    }
}

impl Table {
    pub(super) fn layout(&self, document: &Document, columns: usize, layout: &mut Layout) {
        let count = self.alignments.len();
        let mut natural = vec![1; count];
        let mut widths = vec![1; count];
        let depth = document.lines[self.lines.start].prefix.quote_depth;
        let mut body_width = 0;
        for row in &self.rows {
            for (col, &line) in row.iter().enumerate() {
                let line = &document.lines[line];
                let width = crate::text_width(&document.text[line.text.clone()]);
                natural[col] = natural[col].max(width);
                let atom = document.atom_width(&line.text, usize::MAX);
                widths[col] = widths[col].max(width.min(8)).max(atom);
                if depth != 0 {
                    let fitting_atom = if atom <= columns {
                        atom
                    } else {
                        document.atom_width(&line.text, columns)
                    };
                    let minimum = document.preserve_quoted_graphemes(line, columns, fitting_atom);
                    widths[col] = widths[col].max(minimum);
                    body_width = body_width.max(minimum);
                }
            }
        }
        let quote = QuoteLayout::fit(depth, columns.saturating_sub(body_width.max(2)));
        let columns = columns - quote.columns();
        let separators = count * 3 + 1;
        let minimum = widths.iter().sum::<usize>();
        if separators + minimum > columns {
            self.stacked(document, columns, layout, quote);
            return;
        }
        let mut spare = columns - separators - minimum;
        while spare != 0 {
            let next = (0..count)
                .filter(|&col| widths[col] < natural[col])
                .max_by(|&a, &b| (natural[a] * widths[b]).cmp(&(natural[b] * widths[a])));
            let Some(col) = next else {
                break;
            };
            widths[col] += 1;
            spare -= 1;
        }
        self.rule(&widths, layout, quote, ["╭", "┬", "╮"]);
        let mut starts = Vec::with_capacity(count);
        for (row_index, row) in self.rows.iter().enumerate() {
            starts.clear();
            starts.extend(row.iter().map(|&line| document.lines[line].text.start));
            loop {
                let begin = layout.cells.len();
                let mut more = false;
                for (col, (&line, &width)) in row.iter().zip(&widths).enumerate() {
                    let (range, next) = document.cut_line(line, starts[col], width);
                    starts[col] = next;
                    more |= next < document.lines[line].text.end;
                    let used = if range.start == range.end
                        && range.start < document.lines[line].text.end
                    {
                        1
                    } else {
                        crate::text_width(&document.text[range.start..range.end])
                    };
                    let padding = width - used;
                    let before = match self.alignments[col] {
                        Alignment::Right => padding,
                        Alignment::Center => padding / 2,
                        _ => 0,
                    };
                    layout.cells.push(Cell {
                        before,
                        after: padding - before,
                        prefix: if col == 0 { "│ " } else { "" },
                        separator: if col + 1 == count { " │" } else { " │ " },
                        ..Cell::text(range)
                    });
                }
                layout
                    .rows
                    .push(LayoutRow::Table(begin..layout.cells.len(), quote));
                if !more {
                    break;
                }
            }
            if row_index + 1 < self.rows.len() {
                self.rule(&widths, layout, quote, ["├", "┼", "┤"]);
            }
        }
        self.rule(&widths, layout, quote, ["╰", "┴", "╯"]);
    }

    fn rule(
        &self,
        widths: &[usize],
        layout: &mut Layout,
        quote: QuoteLayout,
        [left, join, right]: [&'static str; 3],
    ) {
        let begin = layout.cells.len();
        for (col, &width) in widths.iter().enumerate() {
            layout.cells.push(Cell {
                range: None,
                before: 0,
                after: 0,
                rule: width + 2,
                prefix: if col == 0 { left } else { "" },
                separator: if col + 1 == widths.len() { right } else { join },
            });
        }
        layout
            .rows
            .push(LayoutRow::Table(begin..layout.cells.len(), quote));
    }

    fn stacked(
        &self,
        document: &Document,
        columns: usize,
        layout: &mut Layout,
        quote: QuoteLayout,
    ) {
        let header = &self.rows[0];
        let prefix = TextLayout {
            quote,
            ..TextLayout::default()
        };
        let labels: Vec<_> = header
            .iter()
            .map(|&line| {
                (
                    line,
                    crate::text_width(&document.text[document.lines[line].text.clone()]) > columns,
                )
            })
            .collect();
        if self.rows.len() == 1 || labels.iter().any(|&(_, long)| long) {
            for &label in header {
                document.reflow_line(label, columns, |range| {
                    layout.rows.push(LayoutRow::Text(range, prefix))
                });
            }
            layout.rows.push(LayoutRow::Table(
                layout.cells.len()..layout.cells.len(),
                quote,
            ));
        }
        for (row_index, row) in self.rows.iter().skip(1).enumerate() {
            if row_index != 0 {
                layout.rows.push(LayoutRow::Table(
                    layout.cells.len()..layout.cells.len(),
                    quote,
                ));
            }
            for (&(label, long), &value) in labels.iter().zip(row) {
                if long {
                    let start = layout.cells.len();
                    let range = (columns > 1).then(|| {
                        document
                            .cut_line(label, document.lines[label].text.start, columns - 1)
                            .0
                    });
                    layout.cells.push(Cell {
                        range,
                        before: 0,
                        after: 0,
                        rule: 0,
                        prefix: "",
                        separator: "…",
                    });
                    layout
                        .rows
                        .push(LayoutRow::Table(start..layout.cells.len(), quote));
                } else {
                    document.reflow_line(label, columns, |range| {
                        layout.rows.push(LayoutRow::Text(range, prefix))
                    });
                }
                let line = &document.lines[value];
                let atom = document.atom_width(&line.text, columns);
                let minimum = document.preserve_quoted_graphemes(line, columns, atom);
                let indent = (usize::from(columns >= 4) * 2).min(columns - minimum);
                document.reflow_line(value, columns - indent, |range| {
                    let start = layout.cells.len();
                    layout.cells.push(Cell {
                        before: indent,
                        ..Cell::text(range)
                    });
                    layout
                        .rows
                        .push(LayoutRow::Table(start..layout.cells.len(), quote));
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stacked_quote_table_keeps_a_representable_wide_value() {
        let glyph = "क्क्क";
        let source = format!("> > | Name | State |\n> > | --- | --- |\n> > | {glyph} | ready |");
        let doc = Document::parse(&source);
        let start = source.find(glyph).unwrap();
        for columns in [5, 7] {
            let rows = doc.wrap(columns);
            assert!(
                rows.iter()
                    .flat_map(|row| &row.runs)
                    .any(|run| run.source == Some(start..start + glyph.len()) && run.text == glyph),
            );
            assert!(
                !rows
                    .iter()
                    .flat_map(|row| &row.runs)
                    .any(|run| run.text == "�")
            );
        }
    }

    #[test]
    fn quoted_tables_share_the_gutter_without_splitting_an_attachment_caption() {
        let source = "> | Image | Note |\n> | --- | --- |\n> | [Image 1] | ready |\n";
        let start = source.find("[Image 1]").unwrap();
        let caption = start..start + "[Image 1]".len();
        let doc = Document::parse_highlighted_with_atoms(source, std::slice::from_ref(&caption));
        for (columns, gutter) in [(9, 0), (12, 2), (36, 2)] {
            let rows = doc.wrap(columns);
            assert!(rows.iter().all(|row| {
                row.quote_columns == gutter
                    && row.quote_columns
                        + row
                            .runs
                            .iter()
                            .map(|run| crate::text_width(run.text))
                            .sum::<usize>()
                        <= columns
            }));
            assert_eq!(
                rows.iter()
                    .flat_map(|row| &row.runs)
                    .find(|run| run.source.as_ref() == Some(&caption))
                    .unwrap()
                    .text,
                "[Image 1]",
            );
        }
    }

    #[test]
    fn table_columns_reserve_caption_width_or_stack() {
        let source = "| Image | Note |\n| --- | --- |\n| [Image 1] | 12345678 |\n";
        let start = source.find("[Image 1]").unwrap();
        let caption = start..start + "[Image 1]".len();
        let document =
            Document::parse_highlighted_with_atoms(source, std::slice::from_ref(&caption));
        for (width, grid) in [(24, true), (23, false), (9, false)] {
            let rows = document.wrap(width);
            assert_eq!(rows[0].runs[0].text == "╭", grid);
            assert!(rows.iter().all(|row| {
                row.runs
                    .iter()
                    .map(|run| crate::text_width(run.text))
                    .sum::<usize>()
                    <= width
            }));
            assert_eq!(
                rows.iter()
                    .flat_map(|row| &row.runs)
                    .filter(|run| run.source.as_ref() == Some(&caption))
                    .map(|run| run.text)
                    .collect::<Vec<_>>(),
                ["[Image 1]"]
            );
        }
    }

    #[test]
    fn narrow_records_show_long_headers_once_without_expanding_each_record() {
        let source = format!(
            "| {} |\n| --- |\n{}",
            "Header".repeat(200),
            "| done |\n".repeat(64)
        );
        let document = Document::parse(&source);
        let rows = document.wrap(4);
        assert!(rows.len() < source.len());
        let labels = rows
            .iter()
            .filter(|row| row.runs.iter().any(|run| run.text == "…"))
            .count();
        assert_eq!(labels, 64);
        let done: String = rows
            .iter()
            .flat_map(|row| &row.runs)
            .filter(|run| {
                run.source
                    .as_ref()
                    .is_some_and(|range| &source[range.clone()] == run.text)
                    && !run.style.label
            })
            .map(|run| run.text)
            .collect();
        assert_eq!(done, "done".repeat(64));
    }
}
