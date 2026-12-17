use crate::{
    ChatAttachment, ChatBlock, ChatBlockKind, ChatTableAlignment, ChatTableCell, ChatTableRow,
};
use pulldown_cmark::{Alignment, Event, Options, Parser, Tag, TagEnd};
use slint::{ModelRc, StyledText, VecModel};
use std::{borrow::Cow, ops::Range};

// GFM pads short rows with empty cells. Bound that expansion before building UI models.
const TABLE_CELL_BUDGET: usize = 2048;

struct ParsedImage {
    span: Range<usize>,
    alt: String,
    destination: String,
}

/// Project a UTF-8 chat body once for the shared timeline. The original body is
/// not modified, and untrusted markup cannot fetch assets or open links.
pub fn chat_markdown(body: &str) -> ModelRc<ChatBlock> {
    ModelRc::new(VecModel::from(blocks(body, &[])))
}

/// Project a chat body with same-post attachment images resolved as inline blocks.
/// Only `attachment:` references to previewable attachments in the same post are
/// resolved; every other destination remains ordinary Markdown fallback text.
pub fn chat_markdown_with_attachments(
    body: &str,
    attachments: &[ChatAttachment],
) -> ModelRc<ChatBlock> {
    ModelRc::new(VecModel::from(blocks(body, attachments)))
}

fn blocks(body: &str, attachments: &[ChatAttachment]) -> Vec<ChatBlock> {
    let mut result = Vec::new();
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    let mut events = Parser::new_ext(body, options).into_offset_iter();
    let mut table_cells_left = TABLE_CELL_BUDGET;
    let mut next_image_slot = 0i32;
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
                let mut images: Vec<ParsedImage> = Vec::new();
                let mut active_image: Option<(usize, ParsedImage)> = None;
                let mut image_parent_depths = if matches!(&tag, Tag::Paragraph) {
                    vec![1]
                } else {
                    Vec::new()
                };
                for (event, range) in events.by_ref() {
                    match &event {
                        Event::Start(child) => {
                            if active_image.is_none()
                                && image_parent_depths.contains(&depth)
                                && let Tag::Image { dest_url, .. } = child
                            {
                                active_image = Some((
                                    depth,
                                    ParsedImage {
                                        span: range.clone(),
                                        alt: String::new(),
                                        destination: dest_url.to_string(),
                                    },
                                ));
                            }
                            if matches!(child, Tag::Paragraph | Tag::Item) {
                                image_parent_depths.push(depth + 1);
                            }
                            depth += 1;
                        }
                        Event::End(child_end) => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                            let finished = if let Some((image_depth, image)) = &mut active_image {
                                if depth == *image_depth && matches!(child_end, TagEnd::Image) {
                                    image.span.start = image.span.start.min(range.start);
                                    image.span.end = image.span.end.max(range.end);
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                            if finished && let Some((_, image)) = active_image.take() {
                                images.push(image);
                            }
                            if matches!(child_end, TagEnd::Paragraph | TagEnd::Item)
                                && image_parent_depths.last() == Some(&(depth + 1))
                            {
                                image_parent_depths.pop();
                            }
                        }
                        Event::Text(text) | Event::Code(text) => {
                            if let Some((_, image)) = &mut active_image {
                                image.alt.push_str(text);
                            }
                            if matches!(&tag, Tag::CodeBlock(_)) {
                                code.push_str(text);
                            }
                        }
                        Event::SoftBreak | Event::HardBreak => {
                            if let Some((_, image)) = &mut active_image {
                                image.alt.push(' ');
                            }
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
                if matches!(&tag, Tag::Paragraph) {
                    if let Some(blocks) = split_paragraph(body, &outer, &images, attachments) {
                        push_split_blocks(&mut result, blocks, gap, &mut next_image_slot);
                        continue;
                    }
                } else if let Some(blocks) = split_nested(
                    body,
                    &outer,
                    &images,
                    attachments,
                    matches!(tag, Tag::BlockQuote(_)),
                ) {
                    push_split_blocks(&mut result, blocks, gap, &mut next_image_slot);
                    continue;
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

fn push_split_blocks(
    result: &mut Vec<ChatBlock>,
    blocks: Vec<ChatBlock>,
    gap: i32,
    next_image_slot: &mut i32,
) {
    let mut first = true;
    for mut block in blocks {
        if block.kind == ChatBlockKind::Image {
            block.image_slot = *next_image_slot;
            *next_image_slot += 1;
        }
        result.push(ChatBlock {
            blank_lines: if first { gap } else { 0 },
            ..block
        });
        first = false;
    }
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

fn resolved_images<'a>(
    outer: &Range<usize>,
    images: &'a [ParsedImage],
    attachments: &'a [ChatAttachment],
) -> Vec<(&'a ParsedImage, &'a ChatAttachment)> {
    let mut resolved = Vec::new();
    for image in images {
        let Some(id) = image.destination.strip_prefix("attachment:") else {
            continue;
        };
        let Some(attachment) = attachments
            .iter()
            .find(|attachment| attachment.id.as_str() == id && attachment.previewable)
        else {
            continue;
        };
        if image.span.start < outer.start
            || image.span.end > outer.end
            || image.span.start >= image.span.end
        {
            continue;
        }
        resolved.push((image, attachment));
    }
    resolved.sort_by_key(|(image, _)| image.span.start);
    resolved
}

fn image_block(image: &ParsedImage, attachment: &ChatAttachment) -> ChatBlock {
    let alt = image.alt.trim();
    let label = if !alt.is_empty() {
        alt.to_owned()
    } else if !attachment.description.is_empty() {
        attachment.description.to_string()
    } else {
        attachment.name.to_string()
    };
    ChatBlock {
        kind: ChatBlockKind::Image,
        attachment: attachment.id.clone(),
        label: label.as_str().into(),
        text: StyledText::from_plain_text(label.as_str()),
        ..Default::default()
    }
}

fn split_paragraph(
    body: &str,
    outer: &Range<usize>,
    images: &[ParsedImage],
    attachments: &[ChatAttachment],
) -> Option<Vec<ChatBlock>> {
    let resolved = resolved_images(outer, images, attachments);
    if resolved.is_empty() {
        return None;
    }
    let mut blocks = Vec::new();
    let mut cursor = outer.start;
    for (image, attachment) in resolved {
        if image.span.start < cursor {
            continue;
        }
        let before = body[cursor..image.span.start].trim();
        if !before.is_empty() {
            blocks.push(ChatBlock {
                text: styled(before),
                ..Default::default()
            });
        }
        blocks.push(image_block(image, attachment));
        cursor = image.span.end;
    }
    let after = body[cursor..outer.end].trim_matches(['\r', '\n']);
    let after = after.trim();
    if !after.is_empty() {
        blocks.push(ChatBlock {
            text: styled(after),
            ..Default::default()
        });
    }
    (!blocks.is_empty()).then_some(blocks)
}

fn split_nested(
    body: &str,
    outer: &Range<usize>,
    images: &[ParsedImage],
    attachments: &[ChatAttachment],
    quoted: bool,
) -> Option<Vec<ChatBlock>> {
    let resolved = resolved_images(outer, images, attachments);
    if resolved.is_empty() {
        return None;
    }
    let mut blocks = Vec::new();
    let mut cursor = outer.start;
    let text_block = |piece: &str, starts_line: bool| -> Option<ChatBlock> {
        if quoted {
            let cleaned = quote_body_from(piece, starts_line);
            let cleaned = cleaned.trim();
            (!cleaned.is_empty()).then(|| ChatBlock {
                kind: ChatBlockKind::Quote,
                text: styled(cleaned),
                ..Default::default()
            })
        } else {
            let cleaned = piece.trim_matches(['\r', '\n']).trim();
            (!cleaned.is_empty()).then(|| ChatBlock {
                text: styled(cleaned),
                ..Default::default()
            })
        }
    };
    for (image, attachment) in resolved {
        if image.span.start < cursor {
            continue;
        }
        let starts_line = cursor == outer.start || body[..cursor].ends_with('\n');
        if let Some(block) = text_block(&body[cursor..image.span.start], starts_line) {
            blocks.push(block);
        }
        blocks.push(image_block(image, attachment));
        cursor = image.span.end;
    }
    let starts_line = cursor == outer.start || body[..cursor].ends_with('\n');
    if let Some(block) = text_block(&body[cursor..outer.end], starts_line) {
        blocks.push(block);
    }
    (!blocks.is_empty()).then_some(blocks)
}

fn styled(source: &str) -> StyledText {
    StyledText::from_markdown(source).unwrap_or_else(|_| StyledText::from_plain_text(source))
}

fn quote_body(source: &str) -> Cow<'_, str> {
    quote_body_from(source, true)
}

fn quote_body_from(source: &str, starts_line: bool) -> Cow<'_, str> {
    fn unquote(line: &str) -> &str {
        line.trim_start_matches(' ')
            .strip_prefix('>')
            .map_or(line, |line| line.strip_prefix(' ').unwrap_or(line))
    }
    if !source.contains('\n') {
        return if starts_line {
            unquote(source).into()
        } else {
            source.into()
        };
    }
    let mut result = String::with_capacity(source.len());
    for (index, line) in source.split_inclusive('\n').enumerate() {
        if index == 0 && !starts_line {
            result.push_str(line);
        } else {
            result.push_str(unquote(line));
        }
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

    fn attachment(id: &str, description: &str, previewable: bool) -> ChatAttachment {
        let name = format!("{id}.png");
        ChatAttachment {
            id: id.into(),
            name: name.as_str().into(),
            description: description.into(),
            size: "1.0 KiB".into(),
            previewable,
            byte_len: 1024,
        }
    }

    #[test]
    fn table_cells_preserve_inline_style_alignment_and_padding() {
        let body = "Before\n\n| Name | Result | Count |\n| :--- | :---: | ---: |\n| **A** | `x\\|y` | 32 |\n| B |\n\nAfter";
        let rendered = blocks(body, &[]);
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
        let rendered = blocks(&format!("{table}\nAfter"), &[]);
        assert_eq!(rendered[0].kind, ChatBlockKind::Prose);
        assert_eq!(rendered[0].text, StyledText::from_plain_text(&table));
        assert_eq!(rendered[1].text, styled("After"));
    }

    #[test]
    fn projects_headings_and_preserves_blank_lines_and_code() {
        let body = "# **Outcome**\n\nFirst paragraph.\n\n\nSecond paragraph.\n\n```sh\n  echo '**not bold**'\n\n  true\n```\n";
        let blocks = blocks(body, &[]);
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

    #[test]
    fn resolves_same_post_attachment_images_inline_and_preserves_text() {
        let rendered = blocks(
            "Before ![diagram](attachment:img-1) after\n\n![](attachment:img-2)",
            &[
                attachment("img-1", "Diagram description", true),
                attachment("img-2", "Fallback description", true),
            ],
        );
        assert_eq!(rendered.len(), 4);
        assert_eq!(rendered[0].kind, ChatBlockKind::Prose);
        assert_eq!(rendered[0].text, styled("Before"));
        assert_eq!(rendered[1].kind, ChatBlockKind::Image);
        assert_eq!(rendered[1].attachment, "img-1");
        assert_eq!(rendered[1].label, "diagram");
        assert_eq!(rendered[2].kind, ChatBlockKind::Prose);
        assert_eq!(rendered[2].text, styled("after"));
        assert_eq!(rendered[2].blank_lines, 0);
        assert_eq!(rendered[3].kind, ChatBlockKind::Image);
        assert_eq!(rendered[3].attachment, "img-2");
        assert_eq!(rendered[3].label, "Fallback description");
        assert_eq!(rendered[3].blank_lines, 1);
    }

    #[test]
    fn unknown_remote_non_png_and_nested_images_stay_plain_fallback() {
        let attachments = [
            attachment("img-1", "Description", false),
            attachment("img-2", "Description", true),
        ];
        let body = "![not eligible](attachment:img-1)\n\n![unknown](attachment:missing)\n\n![remote](https://example.test/image.png)\n\n![local](/tmp/image.png)\n\n```\n![code](attachment:img-2)\n```\n\n[![linked](attachment:img-2)](https://example.test)";
        let rendered = blocks(body, &attachments);
        assert!(
            rendered
                .iter()
                .all(|block| block.kind != ChatBlockKind::Image),
            "no unresolved or nested reference may become an image block"
        );
        assert_eq!(rendered.last().unwrap().kind, ChatBlockKind::Prose);
    }

    #[test]
    fn nested_list_and_quote_images_resolve_with_distinct_slots() {
        let attachments = [attachment("img-1", "Fallback", true)];
        let body = "- before ![List alt](attachment:img-1) after\n\n> quote ![Quote alt](attachment:img-1)\n\n![Again](attachment:img-1)";
        let rendered = blocks(body, &attachments);
        let images: Vec<_> = rendered
            .iter()
            .filter(|block| block.kind == ChatBlockKind::Image)
            .collect();
        assert_eq!(images.len(), 3);
        assert_eq!(images[0].label, "List alt");
        assert_eq!(images[1].label, "Quote alt");
        assert_eq!(images[2].label, "Again");
        assert_eq!(
            images
                .iter()
                .map(|block| block.image_slot)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn quoted_text_after_an_inline_image_keeps_literal_greater_than() {
        let attachments = [attachment("img-1", "Fallback", true)];
        let body = "> before ![Quote](attachment:img-1) >literal\n> >quoted marker\n> tail ![Again](attachment:img-1) >after";
        let rendered = blocks(body, &attachments);
        let texts: Vec<_> = rendered
            .iter()
            .filter(|block| block.kind == ChatBlockKind::Quote)
            .map(|block| block.text.clone())
            .collect();
        assert_eq!(
            texts,
            vec![
                styled("before"),
                styled(">literal\n>quoted marker\ntail"),
                styled(">after"),
            ]
        );
    }

    #[test]
    fn attachment_image_requires_exact_post_membership_and_preview_eligibility() {
        let attachments = [attachment("img-1", "", true)];
        let rendered = blocks(
            "![x](attachment:img-1)\n\n![x](attachment: img-1)",
            &attachments,
        );
        let images: Vec<_> = rendered
            .iter()
            .filter(|block| block.kind == ChatBlockKind::Image)
            .collect();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].attachment, "img-1");
        assert_eq!(images[0].label, "x");
    }
}
