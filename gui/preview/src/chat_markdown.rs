use crate::{ChatBlock, ChatBlockKind, ChatTableAlignment, ChatTableCell, ChatTableRow};
use pulldown_cmark::{Alignment, Event, Options, Parser, Tag, TagEnd};
use slint::{ModelRc, StyledText, VecModel};
use std::{borrow::Cow, ops::Range};

// GFM pads short rows with empty cells. Bound that expansion before building UI models.
const TABLE_CELL_BUDGET: usize = 2048;

/// Project a UTF-8 chat body once for the shared timeline. The original body is
/// not modified, and untrusted markup cannot fetch assets or open links.
pub fn chat_markdown(body: &str) -> ModelRc<ChatBlock> {
    ModelRc::new(VecModel::from(blocks(body)))
}

fn blocks(body: &str) -> Vec<ChatBlock> {
    let mut result = Vec::new();
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    let mut events = Parser::new_ext(body, options).into_offset_iter();
    let mut table_cells_left = TABLE_CELL_BUDGET;
    let mut end = 0;
    while let Some((event, outer)) = events.next() {
        let gap = blank_lines(&body[end..outer.start.max(end)]);
        end = outer.end.max(end);
        let block = match event {
            Event::Start(Tag::Table(alignments)) => {
                table(body, &mut events, &alignments, &mut table_cells_left).map_or_else(
                    || ChatBlock {
                        text: StyledText::from_plain_text(&body[outer]),
                        ..ChatBlock::default()
                    },
                    |rows| ChatBlock {
                        kind: ChatBlockKind::Table,
                        table_rows: ModelRc::new(VecModel::from(rows)),
                        ..ChatBlock::default()
                    },
                )
            }
            Event::Start(tag) => {
                let mut code = String::new();
                let mut inner: Option<Range<usize>> = None;
                let mut depth = 1;
                for (event, range) in events.by_ref() {
                    match event {
                        Event::Start(_) => depth += 1,
                        Event::End(_) => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        Event::Text(text) if matches!(tag, Tag::CodeBlock(_)) => {
                            code.push_str(&text);
                        }
                        _ => {}
                    }
                    if let Some(inner) = &mut inner {
                        inner.start = inner.start.min(range.start);
                        inner.end = inner.end.max(range.end);
                    } else {
                        inner = Some(range);
                    }
                }
                let raw = &body[outer];
                match tag {
                    Tag::Heading { level, .. } => ChatBlock {
                        kind: ChatBlockKind::Heading,
                        level: level as i32,
                        text: styled(inner.map_or("", |range| &body[range])),
                        ..ChatBlock::default()
                    },
                    Tag::CodeBlock(_) => ChatBlock {
                        kind: ChatBlockKind::Code,
                        text: StyledText::from_plain_text(code.strip_suffix('\n').unwrap_or(&code)),
                        ..ChatBlock::default()
                    },
                    Tag::BlockQuote(_) => ChatBlock {
                        kind: ChatBlockKind::Quote,
                        text: styled(&quote_body(raw)),
                        ..ChatBlock::default()
                    },
                    _ => ChatBlock {
                        text: styled(raw.trim_end_matches(['\r', '\n'])),
                        ..ChatBlock::default()
                    },
                }
            }
            Event::Rule => ChatBlock {
                kind: ChatBlockKind::Rule,
                ..ChatBlock::default()
            },
            _ => ChatBlock {
                text: StyledText::from_plain_text(&body[outer]),
                ..ChatBlock::default()
            },
        };
        result.push(ChatBlock {
            blank_lines: gap,
            ..block
        });
    }
    result
}

fn table<'a>(
    body: &'a str,
    events: &mut impl Iterator<Item = (Event<'a>, Range<usize>)>,
    alignments: &[Alignment],
    cells_left: &mut usize,
) -> Option<Vec<ChatTableRow>> {
    let mut rows = Vec::new();
    let mut cells = Vec::new();
    let mut cut_off = false;
    for (event, range) in events {
        match event {
            Event::End(TagEnd::Table) => return (!cut_off).then_some(rows),
            Event::Start(Tag::TableCell) if !cut_off => {
                if *cells_left == 0 {
                    cut_off = true;
                    continue;
                }
                *cells_left -= 1;
                let alignment = match alignments.get(cells.len()) {
                    Some(Alignment::Center) => ChatTableAlignment::Center,
                    Some(Alignment::Right) => ChatTableAlignment::Right,
                    _ => ChatTableAlignment::Left,
                };
                let source = body[range].trim();
                // In GFM, a pipe escaped to keep it inside a cell loses the backslash
                // even in a code span. Standalone CommonMark only unescapes it outside code.
                let text = if source.contains("\\|") {
                    styled(&source.replace("\\|", "|"))
                } else {
                    styled(source)
                };
                cells.push(ChatTableCell { text, alignment });
            }
            Event::End(TagEnd::TableHead | TagEnd::TableRow) if !cut_off => {
                rows.push(ChatTableRow {
                    cells: ModelRc::new(VecModel::from(std::mem::take(&mut cells))),
                });
            }
            _ => {}
        }
    }
    None
}

fn styled(source: &str) -> StyledText {
    StyledText::from_markdown(source).unwrap_or_else(|_| StyledText::from_plain_text(source))
}

fn quote_body(source: &str) -> Cow<'_, str> {
    fn unquote(line: &str) -> &str {
        line.trim_start_matches(' ')
            .strip_prefix('>')
            .map_or(line, |line| line.strip_prefix(' ').unwrap_or(line))
    }
    if !source.contains('\n') {
        return unquote(source).into();
    }
    let mut result = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        result.push_str(unquote(line));
    }
    result.into()
}

fn blank_lines(gap: &str) -> i32 {
    // pulldown's outer ranges normally include the first block's closing LF.
    gap.bytes().filter(|&byte| byte == b'\n').count() as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model as _;

    #[test]
    fn table_cells_preserve_inline_style_alignment_and_padding() {
        let body = "Before\n\n| Name | Result | Count |\n| :--- | :---: | ---: |\n| **A** | `x\\|y` | 32 |\n| B |\n\nAfter";
        let rendered = blocks(body);
        assert_eq!(rendered.len(), 3);
        assert_eq!(rendered[1].kind, ChatBlockKind::Table);
        assert_eq!(rendered[1].blank_lines, 1);
        let table = &rendered[1].table_rows;
        assert_eq!(table.row_count(), 3);
        let first = table.row_data(1).unwrap().cells;
        assert_eq!(first.row_data(0).unwrap().text, styled("**A**"));
        let result = first.row_data(1).unwrap();
        assert_eq!(result.alignment, ChatTableAlignment::Center);
        assert_eq!(result.text, styled("`x|y`"));
        assert_eq!(
            first.row_data(2).unwrap().alignment,
            ChatTableAlignment::Right
        );
        let sparse = table.row_data(2).unwrap().cells;
        assert_eq!(sparse.row_count(), 3);
        assert_eq!(sparse.row_data(2).unwrap().text, styled(""));
        assert_eq!(rendered[2].text, styled("After"));
    }

    #[test]
    fn an_over_budget_table_keeps_its_source_and_does_not_consume_the_next_paragraph() {
        let row = "| value |\n";
        let table = format!("| name |\n| --- |\n{}", row.repeat(TABLE_CELL_BUDGET));
        let rendered = blocks(&format!("{table}\nAfter"));
        assert_eq!(rendered[0].kind, ChatBlockKind::Prose);
        assert_eq!(rendered[0].text, StyledText::from_plain_text(&table));
        assert_eq!(rendered[1].text, styled("After"));
    }

    #[test]
    fn projects_headings_and_preserves_blank_lines_and_code() {
        let body = "# **Outcome**\n\nFirst paragraph.\n\n\nSecond paragraph.\n\n```sh\n  echo '**not bold**'\n\n  true\n```\n";
        let blocks = blocks(body);
        assert_eq!(blocks[0].kind, ChatBlockKind::Heading);
        assert_eq!(blocks[0].text, styled("**Outcome**"));
        assert_eq!(blocks[1].blank_lines, 1);
        assert_eq!(blocks[2].blank_lines, 2);
        assert_eq!(blocks[3].kind, ChatBlockKind::Code);
        assert_eq!(
            blocks[3].text,
            StyledText::from_plain_text("  echo '**not bold**'\n\n  true")
        );
    }
}
