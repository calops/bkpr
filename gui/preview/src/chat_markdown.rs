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
    chat_markdown_with_attachments(body, &[], [])
}

/// A display annotation for one committed inline attachment caption.
pub struct AttachmentCaption<'a> {
    /// Exact UTF-8 byte range in the unchanged post body.
    pub range: Range<usize>,
    /// Opaque ASCII action key (`A-Z`, `a-z`, `0-9`, `.`, `_`, `:`, `-`).
    pub action_key: &'a str,
    /// Optional resolved display glyph, not part of the range or action key.
    pub glyph: Option<&'a str>,
}

/// Project previewable same-post `attachment:` images as lazy image blocks.
/// Render only the label inside each committed caption as a bold, theme-colored native link.
/// The caller must authorize each action in the displayed post before acting. Invalid ranges
/// stay inert; source that would hide an authorized caption is shown literally.
pub fn chat_markdown_with_attachments<'a>(
    body: &str,
    attachments: &[ChatAttachment],
    captions: impl IntoIterator<Item = AttachmentCaption<'a>>,
) -> ModelRc<ChatBlock> {
    let mut captions: Vec<_> = captions
        .into_iter()
        .filter(
            |AttachmentCaption {
                 range, action_key, ..
             }| {
                range.start < range.end
                    && body
                        .get(range.clone())
                        .and_then(attachment_label)
                        .is_some_and(|label| !label.is_empty() && !label.contains(['\r', '\n']))
                    && !action_key.is_empty()
                    && action_key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
            },
        )
        .collect();
    captions.sort_unstable_by_key(|caption| caption.range.start);
    let mut end = 0;
    captions.retain(|caption| {
        if caption.range.start < end {
            return false;
        }
        end = caption.range.end;
        true
    });
    ModelRc::new(VecModel::from(blocks(body, attachments, &captions)))
}

type Edit<'a> = (Range<usize>, Option<&'a AttachmentCaption<'a>>);

const INLINE_OPTIONS: Options = Options::ENABLE_STRIKETHROUGH;

fn blocks(
    body: &str,
    attachments: &[ChatAttachment],
    captions: &[AttachmentCaption<'_>],
) -> Vec<ChatBlock> {
    let mut result = Vec::new();
    let options = INLINE_OPTIONS | Options::ENABLE_TABLES;
    let mut events = Parser::new_ext(body, options).into_offset_iter();
    let mut table_cells_left = TABLE_CELL_BUDGET;
    let mut next_image_slot = 0;
    let mut end = 0;
    while let Some((event, outer)) = events.next() {
        let gap = append_gap(body, end..outer.start.max(end), captions, &mut result);
        end = outer.end.max(end);
        let mut visibility = SourceVisibility::new(&outer, captions);
        let fallback_kind = if matches!(event, Event::Start(Tag::CodeBlock(_))) {
            ChatBlockKind::Code
        } else {
            ChatBlockKind::Prose
        };
        let block = match event {
            Event::Start(Tag::Table(alignments)) => table(
                body,
                &mut events,
                &alignments,
                &mut table_cells_left,
                captions,
                &mut visibility,
            )
            .map(|rows| ChatBlock {
                kind: ChatBlockKind::Table,
                table_rows: ModelRc::new(VecModel::from(rows)),
                ..ChatBlock::default()
            }),
            Event::Start(tag) => {
                let mut code = String::new();
                let mut code_captions = Vec::new();
                let mut inner: Option<Range<usize>> = None;
                let mut depth = 1;
                let mut images: Vec<ParsedImage> = Vec::new();
                let mut active_image: Option<(usize, ParsedImage)> = None;
                let mut image_parent_depths =
                    if !attachments.is_empty() && matches!(&tag, Tag::Paragraph) {
                        vec![1]
                    } else {
                        Vec::new()
                    };
                for (event, range) in events.by_ref() {
                    match &event {
                        Event::Start(child) => {
                            if !attachments.is_empty()
                                && active_image.is_none()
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
                            if !attachments.is_empty()
                                && matches!(child, Tag::Paragraph | Tag::Item)
                            {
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
                                // Synthesized indentation has no source offsets.
                                for caption in visibility.cover(&range) {
                                    let start = code.len() + caption.range.start - range.start;
                                    code_captions
                                        .push((start..start + caption.range.len(), Some(caption)));
                                }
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
                if !images.is_empty() {
                    let source = SplitSource {
                        body,
                        outer: &outer,
                        captions,
                    };
                    let images = resolved_images(&outer, &images, attachments);
                    let mut split_visibility = visibility;
                    let blocks = if matches!(&tag, Tag::BlockQuote(_)) {
                        split_quote(source, images, &mut split_visibility)
                    } else {
                        split_paragraph(source, images, &mut split_visibility)
                    };
                    if let Some(blocks) = blocks.filter(|_| split_visibility.is_complete()) {
                        push_split_blocks(&mut result, blocks, gap, &mut next_image_slot);
                        continue;
                    }
                }
                Some(match tag {
                    Tag::Heading { level, .. } => ChatBlock {
                        kind: ChatBlockKind::Heading,
                        level: level as i32,
                        text: inner.map_or_else(StyledText::default, |range| {
                            visibility.cover(&range);
                            styled_fragment(body, range, captions, InlineSyntax::Plain)
                        }),
                        ..ChatBlock::default()
                    },
                    Tag::CodeBlock(_) => ChatBlock {
                        kind: ChatBlockKind::Code,
                        text: literal_edited(
                            code.strip_suffix('\n').unwrap_or(&code),
                            &code_captions,
                            captions,
                        ),
                        ..ChatBlock::default()
                    },
                    Tag::BlockQuote(_) => {
                        visibility.cover(&outer);
                        ChatBlock {
                            kind: ChatBlockKind::Quote,
                            text: styled_fragment(
                                body,
                                outer.clone(),
                                captions,
                                InlineSyntax::Quote {
                                    starts_line: true,
                                    trim: false,
                                },
                            ),
                            ..ChatBlock::default()
                        }
                    }
                    _ => {
                        visibility.cover(&outer);
                        ChatBlock {
                            text: styled_fragment(
                                body,
                                outer.clone(),
                                captions,
                                InlineSyntax::Plain,
                            ),
                            ..ChatBlock::default()
                        }
                    }
                })
            }
            Event::Rule => Some(ChatBlock {
                kind: ChatBlockKind::Rule,
                ..ChatBlock::default()
            }),
            _ => None,
        };
        // Use the parsed block only if its projected source covers every committed caption.
        // This also catches GFM discarding overflow cells and syntax outside inner ranges.
        let block = block
            .filter(|_| visibility.is_complete())
            .unwrap_or_else(|| ChatBlock {
                kind: fallback_kind,
                text: literal_fragment(body, outer, captions),
                ..ChatBlock::default()
            });
        result.push(ChatBlock {
            blank_lines: gap,
            ..block
        });
    }
    append_gap(body, end..body.len(), captions, &mut result);
    result
}

fn append_gap(
    body: &str,
    range: Range<usize>,
    captions: &[AttachmentCaption<'_>],
    result: &mut Vec<ChatBlock>,
) -> i32 {
    let gap = &body[range.clone()];
    // Reference definitions can occupy a source range without producing any events.
    if SourceVisibility::new(&range, captions).is_complete() {
        return blank_lines(gap);
    }
    let from_first_line = gap.trim_start_matches(['\r', '\n']);
    let source = from_first_line.trim_end_matches(['\r', '\n']);
    let leading = gap.len() - from_first_line.len();
    let start = range.start + leading;
    result.push(ChatBlock {
        text: literal_fragment(body, start..start + source.len(), captions),
        blank_lines: blank_lines(&gap[..leading]),
        ..ChatBlock::default()
    });
    (blank_lines(&from_first_line[source.len()..]) - 1).max(0)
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
    captions: &[AttachmentCaption<'_>],
    visibility: &mut SourceVisibility<'_>,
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
                let fragment = &body[range.clone()];
                let trimmed = fragment.trim_start();
                let start = range.end - trimmed.len();
                let range = start..start + trimmed.trim_end().len();
                visibility.cover(&range);
                let text = styled_fragment(body, range, captions, InlineSyntax::TableCell);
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

struct SplitSource<'a> {
    body: &'a str,
    outer: &'a Range<usize>,
    captions: &'a [AttachmentCaption<'a>],
}

fn split_paragraph(
    source: SplitSource<'_>,
    images: Vec<(&ParsedImage, &ChatAttachment)>,
    visibility: &mut SourceVisibility<'_>,
) -> Option<Vec<ChatBlock>> {
    split_images(source, images, visibility, false)
}

fn split_quote(
    source: SplitSource<'_>,
    images: Vec<(&ParsedImage, &ChatAttachment)>,
    visibility: &mut SourceVisibility<'_>,
) -> Option<Vec<ChatBlock>> {
    split_images(source, images, visibility, true)
}

fn split_images(
    source: SplitSource<'_>,
    images: Vec<(&ParsedImage, &ChatAttachment)>,
    visibility: &mut SourceVisibility<'_>,
    quoted: bool,
) -> Option<Vec<ChatBlock>> {
    let mut blocks = Vec::new();
    let mut cursor = source.outer.start;
    for (image, attachment) in images {
        if image.span.start < cursor {
            continue;
        }
        // An explicitly annotated caption takes precedence over an image that would hide it.
        let next = source
            .captions
            .partition_point(|caption| caption.range.end <= image.span.start);
        if source
            .captions
            .get(next)
            .is_some_and(|caption| caption.range.start < image.span.end)
        {
            continue;
        }
        source.push_text(cursor..image.span.start, quoted, visibility, &mut blocks);
        blocks.push(image_block(image, attachment));
        cursor = image.span.end;
    }
    if blocks.is_empty() {
        return None;
    }
    source.push_text(cursor..source.outer.end, quoted, visibility, &mut blocks);
    Some(blocks)
}

impl SplitSource<'_> {
    fn push_text(
        &self,
        mut range: Range<usize>,
        quoted: bool,
        visibility: &mut SourceVisibility<'_>,
        blocks: &mut Vec<ChatBlock>,
    ) {
        let raw = &self.body[range.clone()];
        let (kind, syntax) =
            if quoted {
                let starts_line =
                    range.start == self.outer.start || self.body[..range.start].ends_with('\n');
                if raw.lines().enumerate().all(|(index, line)| {
                    quote_line(line, starts_line || index > 0).trim().is_empty()
                }) {
                    return;
                }
                (
                    ChatBlockKind::Quote,
                    InlineSyntax::Quote {
                        starts_line,
                        trim: true,
                    },
                )
            } else {
                let trimmed = raw.trim_start();
                let start = range.end - trimmed.len();
                range = start..start + trimmed.trim_end().len();
                if range.is_empty() {
                    return;
                }
                (ChatBlockKind::Prose, InlineSyntax::Plain)
            };
        visibility.cover(&range);
        blocks.push(ChatBlock {
            kind,
            text: styled_fragment(self.body, range, self.captions, syntax),
            ..ChatBlock::default()
        });
    }
}

fn quote_body_from(source: &str, starts_line: bool) -> Cow<'_, str> {
    if !source.contains('\n') {
        return quote_line(source, starts_line).into();
    }
    let mut result = String::with_capacity(source.len());
    for (index, line) in source.split_inclusive('\n').enumerate() {
        result.push_str(quote_line(line, starts_line || index > 0));
    }
    result.into()
}

fn quote_line(line: &str, starts_line: bool) -> &str {
    if starts_line { unquote(line) } else { line }
}

fn styled(source: &str) -> StyledText {
    StyledText::from_markdown(source).unwrap_or_else(|_| StyledText::from_plain_text(source))
}

#[derive(Clone, Copy)]
enum InlineSyntax {
    Plain,
    Quote { starts_line: bool, trim: bool },
    TableCell,
}

impl InlineSyntax {
    fn normalize(self, source: &str) -> Cow<'_, str> {
        match self {
            Self::Plain => source.trim_end_matches(['\r', '\n']).into(),
            Self::Quote { starts_line, .. } => quote_body_from(source, starts_line),
            // In GFM, the pipe escape is removed even inside a code span.
            Self::TableCell if source.contains("\\|") => source.replace("\\|", "|").into(),
            Self::TableCell => source.into(),
        }
    }

    fn inline_offset(self, prefix: &str) -> usize {
        match self {
            Self::Plain => prefix.len(),
            Self::Quote { starts_line, .. } => prefix
                .split_inclusive('\n')
                .enumerate()
                .map(|(index, line)| quote_line(line, starts_line || index > 0).len())
                .sum(),
            Self::TableCell => prefix.len() - prefix.matches("\\|").count(),
        }
    }
}

fn unquote(line: &str) -> &str {
    line.trim_start_matches(' ')
        .strip_prefix('>')
        .map_or(line, |line| line.strip_prefix(' ').unwrap_or(line))
}

fn captions_in<'a>(
    outer: &Range<usize>,
    captions: &'a [AttachmentCaption<'a>],
) -> &'a [AttachmentCaption<'a>] {
    let start = captions.partition_point(|caption| caption.range.start < outer.start);
    let after_start = &captions[start..];
    &after_start[..after_start.partition_point(|caption| caption.range.end <= outer.end)]
}

// Projected children cover source in order. A skipped caption keeps this enclosing fragment
// incomplete even if later captions are visible; the caller will keep the source instead.
#[derive(Clone, Copy)]
struct SourceVisibility<'a> {
    remaining: &'a [AttachmentCaption<'a>],
}

impl<'a> SourceVisibility<'a> {
    fn new(outer: &Range<usize>, captions: &'a [AttachmentCaption<'a>]) -> Self {
        Self {
            remaining: captions_in(outer, captions),
        }
    }

    fn cover(&mut self, range: &Range<usize>) -> &'a [AttachmentCaption<'a>] {
        let count = self
            .remaining
            .iter()
            .take_while(|caption| {
                range.start <= caption.range.start && caption.range.end <= range.end
            })
            .count();
        let (covered, remaining) = self.remaining.split_at(count);
        self.remaining = remaining;
        covered
    }

    fn is_complete(&self) -> bool {
        self.remaining.is_empty()
    }
}

fn literal_fragment(
    body: &str,
    range: Range<usize>,
    captions: &[AttachmentCaption<'_>],
) -> StyledText {
    let source = &body[range.clone()];
    let edits: Vec<_> = captions_in(&range, captions)
        .iter()
        .map(|caption| {
            (
                caption.range.start - range.start..caption.range.end - range.start,
                Some(caption),
            )
        })
        .collect();
    literal_edited(source, &edits, captions)
}

fn literal_edited(
    source: &str,
    edits: &[Edit<'_>],
    captions: &[AttachmentCaption<'_>],
) -> StyledText {
    if !edits.is_empty()
        && let Some(text) = styled_edited(source, edits, captions, true)
    {
        return text;
    }
    StyledText::from_plain_text(source)
}

fn styled_fragment(
    body: &str,
    range: Range<usize>,
    captions: &[AttachmentCaption<'_>],
    syntax: InlineSyntax,
) -> StyledText {
    let untrimmed = syntax.normalize(&body[range.clone()]);
    let (normalized, leading) = if matches!(syntax, InlineSyntax::Quote { trim: true, .. }) {
        let left_trimmed = untrimmed.trim_start();
        (
            left_trimmed.trim_end(),
            untrimmed.len() - left_trimmed.len(),
        )
    } else {
        (untrimmed.as_ref(), 0)
    };
    if captions.is_empty() {
        return styled(normalized);
    }

    let exact = captions_in(&range, captions);
    let committed: Vec<_> = exact
        .iter()
        .filter_map(|caption| {
            let at = syntax
                .inline_offset(&body[range.start..caption.range.start])
                .checked_sub(leading)?;
            let span = at..at + caption.range.len();
            (normalized.get(span.clone()) == body.get(caption.range.clone()))
                .then_some((span, caption))
        })
        .collect();
    if committed.len() != exact.len() {
        return literal_fragment(body, range, captions);
    }
    if committed.is_empty() && !normalized.contains(['[', '<']) {
        return styled(normalized);
    }
    let mut candidates: Vec<_> = committed
        .iter()
        .map(|(span, key)| (span.clone(), *key, span.start))
        .collect();
    let mut edits = Vec::new();
    let mut style_depth = 0usize;
    for (event, range) in Parser::new_ext(normalized, INLINE_OPTIONS).into_offset_iter() {
        let protected = match event {
            // Authored HTML can override the native link tint or underline the decoration.
            Event::InlineHtml(html) if html.starts_with("<font") || html.starts_with("<u") => {
                style_depth += 1;
                false
            }
            Event::InlineHtml(html) if matches!(html.as_ref(), "</font>" | "</u>") => {
                style_depth = style_depth.saturating_sub(1);
                false
            }
            Event::Text(_) if style_depth == 0 => {
                for (caption, _, covered) in &mut candidates {
                    if range.start <= *covered && *covered < range.end {
                        *covered = range.end.min(caption.end);
                    }
                }
                false
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                if has_target(captions, &dest_url) {
                    edits.push((range.clone(), None));
                }
                true
            }
            Event::Start(Tag::Image { .. } | Tag::CodeBlock(_) | Tag::HtmlBlock) => true,
            _ => false,
        };
        if protected {
            candidates.retain(|(span, _, _)| span.end <= range.start || range.end <= span.start);
        }
    }
    candidates.retain(|(range, _, covered)| range.end == *covered);
    if committed.len() != candidates.len() {
        let edits = committed
            .into_iter()
            .map(|(span, key)| (span, Some(key)))
            .collect::<Vec<_>>();
        return literal_edited(normalized, &edits, captions);
    }
    edits.extend(
        candidates
            .into_iter()
            .map(|(range, key, _)| (range, Some(key))),
    );
    if edits.is_empty() {
        return styled(normalized);
    }
    edits.sort_unstable_by_key(|(range, _)| range.start);
    styled_edited(normalized, &edits, captions, false).unwrap_or_else(|| {
        edits.retain(|(_, key)| key.is_some());
        literal_edited(normalized, &edits, captions)
    })
}

fn attachment_label(caption: &str) -> Option<&str> {
    caption.strip_prefix('[')?.strip_suffix(']')
}

fn has_target(captions: &[AttachmentCaption<'_>], target: &str) -> bool {
    captions.iter().any(|caption| caption.action_key == target)
}

fn styled_edited(
    source: &str,
    edits: &[Edit<'_>],
    captions: &[AttachmentCaption<'_>],
    literal: bool,
) -> Option<StyledText> {
    let mut markdown = String::with_capacity(source.len());
    let push_source = |output: &mut String, text| {
        if literal {
            push_literal(output, text);
        } else {
            output.push_str(text);
        }
    };
    let mut generated = Vec::new();
    let mut end = 0;
    for (range, caption) in edits {
        push_source(&mut markdown, source.get(end..range.start)?);
        if let Some(caption) = caption {
            if let Some(glyph) = caption.glyph {
                push_literal(&mut markdown, glyph);
                markdown.push(' ');
            }
            markdown.push_str(r"\[");
            let start = markdown.len();
            markdown.push_str("[**");
            push_literal(&mut markdown, attachment_label(source.get(range.clone())?)?);
            markdown.push_str("**](<");
            markdown.push_str(caption.action_key);
            markdown.push_str(">)");
            generated.push((start..markdown.len(), caption.action_key));
            markdown.push_str(r"\]");
        } else {
            push_literal(&mut markdown, source.get(range.clone())?);
        }
        end = range.end;
    }
    push_source(&mut markdown, &source[end..]);

    // Slint uses the same CommonMark options. Prove that every recognized action
    // link comes from a replacement rather than from authored text or a reference.
    let mut count = 0;
    for (event, range) in Parser::new_ext(&markdown, INLINE_OPTIONS).into_offset_iter() {
        if let Event::Start(Tag::Link { dest_url, .. }) = event
            && has_target(captions, &dest_url)
        {
            if !generated
                .iter()
                .any(|(span, key)| span == &range && *key == dest_url.as_ref())
            {
                return None;
            }
            count += 1;
        }
    }
    if count != generated.len() {
        return None;
    }
    StyledText::from_markdown(&markdown).ok()
}

fn push_literal(markdown: &mut String, text: &str) {
    for ch in text.chars() {
        // Decode whitespace as text, not indentation, blank lines, or emphasis delimiters.
        let entity = match ch {
            ' ' => "&#32;",
            '\t' => "&#9;",
            '\n' => "&#10;",
            '\r' => "&#13;",
            _ => {
                if ch.is_ascii_punctuation() {
                    markdown.push('\\');
                }
                markdown.push(ch);
                continue;
            }
        };
        markdown.push_str(entity);
    }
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
        ChatAttachment {
            id: id.into(),
            name: format!("{id}.png").into(),
            description: description.into(),
            size: "1.0 KiB".into(),
            previewable,
            byte_len: 1024,
            ..Default::default()
        }
    }

    fn caption<'a>(body: &str, text: &str, action_key: &'a str) -> AttachmentCaption<'a> {
        let start = body.rfind(text).unwrap();
        AttachmentCaption {
            range: start..start + text.len(),
            action_key,
            glyph: None,
        }
    }

    #[test]
    fn links_only_the_label_inside_the_exact_committed_caption() {
        let body = "**Café** [File 1] then [File 1], *done*.";
        let rendered = chat_markdown_with_attachments(
            body,
            &[],
            [AttachmentCaption {
                glyph: Some("◆"),
                ..caption(body, "[File 1]", "bkpr-inline:m:0")
            }],
        );
        let actual = rendered.row_data(0).unwrap().text;
        let expected = StyledText::from_markdown(
            r"**Café** [File 1] then ◆ \[[**File 1**](<bkpr-inline:m:0>)\], *done*.",
        )
        .unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn authored_urls_cannot_impersonate_committed_targets_elsewhere_in_the_post() {
        let body = "**See** [fake][action] and [web](https://example.test).\n\n[action]: <bkpr-inline:m:0>\n\nThen [File 1].";
        // Definitions that are outside a projected block already stay unresolved.
        let inline = "**See** [fake](<bkpr-inline:m&#58;0>) and [web](https://example.test).";
        for body in [body.to_owned(), format!("{inline}\n\nThen [File 1].")] {
            let rendered = chat_markdown_with_attachments(
                &body,
                &[],
                [caption(&body, "[File 1]", "bkpr-inline:m:0")],
            );
            let expected = if body.starts_with(inline) {
                r"**See** \[fake\]\(\<bkpr\-inline\:m\&\#58\;0\>\) and [web](https://example.test)."
            } else {
                "**See** [fake][action] and [web](https://example.test)."
            };
            assert_eq!(rendered.row_data(0).unwrap().text, styled(expected));
            assert_eq!(
                rendered.row_data(1).unwrap().text,
                StyledText::from_markdown(r"Then \[[**File 1**](<bkpr-inline:m:0>)\].").unwrap()
            );
        }
    }

    #[test]
    fn forged_and_authentic_links_in_one_paragraph_do_not_share_a_target() {
        let body = "<bkpr-inline:m:0> *before* [File 1]";
        let actual = chat_markdown_with_attachments(
            body,
            &[],
            [caption(body, "[File 1]", "bkpr-inline:m:0")],
        );
        assert_eq!(
            actual.row_data(0).unwrap().text,
            StyledText::from_markdown(
                r"\<bkpr\-inline\:m\:0\> *before* \[[**File 1**](<bkpr-inline:m:0>)\]",
            )
            .unwrap()
        );
    }

    #[test]
    fn unsupported_markup_falls_back_to_literal_text_around_committed_caption() {
        let body = "<mark>Text</mark> [Image 1]";
        let actual = chat_markdown_with_attachments(
            body,
            &[],
            [caption(body, "[Image 1]", "bkpr-inline:m:0")],
        );
        assert_eq!(
            actual.row_data(0).unwrap().text,
            StyledText::from_markdown(
                r"\<mark\>Text\<\/mark\> \[[**Image 1**](<bkpr-inline:m:0>)\]"
            )
            .unwrap()
        );
    }

    #[test]
    fn hidden_literal_caption_does_not_turn_authored_link_into_an_action() {
        let body = "[authored](https://example.test \"[File 1]\")\n\n```txt\ncafé [File 2]\n```";
        let captions = ["[File 1]", "[File 2]"]
            .into_iter()
            .zip(["one", "two"])
            .map(|(text, key)| caption(body, text, key));
        let rendered = chat_markdown_with_attachments(body, &[], captions);
        assert_eq!(
            rendered.row_data(0).unwrap().text,
            StyledText::from_markdown(
                r#"\[authored\]\(https\:\/\/example\.test \"\[[**File 1**](<one>)\]\"\)"#
            )
            .unwrap()
        );
        let code = rendered.row_data(1).unwrap();
        assert_eq!(code.kind, ChatBlockKind::Code);
        assert_eq!(
            code.text,
            StyledText::from_markdown(r"café \[[**File 2**](<two>)\]").unwrap()
        );
    }

    #[test]
    fn keeps_offsets_through_quote_table_and_inline_code() {
        let body = "# Header [File 1]\n\n> Quote\n> next [File 2]\n\n| Code | Attachment |\n| --- | --- |\n| `a\\|b` | [File 3] |\n\n`literal [File 4]`";
        let captions = ["[File 1]", "[File 2]", "[File 3]", "[File 4]"]
            .into_iter()
            .zip(["one", "two", "three", "four"])
            .map(|(text, key)| caption(body, text, key));
        let rendered = chat_markdown_with_attachments(body, &[], captions);
        assert_eq!(
            rendered.row_data(0).unwrap().text,
            StyledText::from_markdown(r"Header \[[**File 1**](<one>)\]").unwrap()
        );
        assert_eq!(
            rendered.row_data(1).unwrap().text,
            StyledText::from_markdown("Quote\nnext \\[[**File 2**](<two>)\\]\n").unwrap()
        );
        let row = rendered
            .row_data(2)
            .unwrap()
            .table_rows
            .row_data(1)
            .unwrap();
        assert_eq!(row.cells.row_data(0).unwrap().text, styled("`a|b`"));
        assert_eq!(
            row.cells.row_data(1).unwrap().text,
            StyledText::from_markdown(r"\[[**File 3**](<three>)\]").unwrap()
        );
        assert_eq!(
            rendered.row_data(3).unwrap().text,
            StyledText::from_markdown(r"\`literal \[[**File 4**](<four>)\]\`").unwrap()
        );
    }

    #[test]
    fn preserves_omitted_reference_definitions_in_source_order() {
        let body = "[first]: /before \"[File 1]\"\n\n**Visible**\n\n[last]: /after \"[Image 2]\"";
        let rendered = chat_markdown_with_attachments(
            body,
            &[],
            [
                AttachmentCaption {
                    glyph: Some("◆"),
                    ..caption(body, "[File 1]", "first")
                },
                caption(body, "[Image 2]", "last"),
            ],
        );
        assert_eq!(
            rendered.row_data(0).unwrap().text,
            StyledText::from_markdown(r#"\[first\]\: \/before \"◆ \[[**File 1**](<first>)\]\""#)
                .unwrap()
        );
        assert_eq!(rendered.row_data(1).unwrap().text, styled("**Visible**"));
        assert_eq!(
            rendered.row_data(2).unwrap().text,
            StyledText::from_markdown(r#"\[last\]\: \/after \"\[[**Image 2**](<last>)\]\""#)
                .unwrap()
        );
    }

    #[test]
    fn preserves_captions_in_excess_gfm_cells() {
        let body = "| Name |\n| --- |\n| [File 1] | [File 2] |\n\n**After**";
        let rendered = chat_markdown_with_attachments(
            body,
            &[],
            [
                caption(body, "[File 1]", "one"),
                caption(body, "[File 2]", "two"),
            ],
        );
        let table_source = rendered.row_data(0).unwrap();
        assert_eq!(table_source.kind, ChatBlockKind::Prose);
        assert_eq!(
            table_source.text,
            StyledText::from_markdown(
                r"\| Name \|&#10;\| \-\-\- \|&#10;\| \[[**File 1**](<one>)\] \| \[[**File 2**](<two>)\] \|&#10;",
            )
            .unwrap()
        );
        assert_eq!(rendered.row_data(1).unwrap().text, styled("**After**"));
    }

    #[test]
    fn preserves_normalized_indented_code_with_captions() {
        let body = "        café [File 1]\r\n\r\n    [Image 2]\r\n\r\n**After**";
        let rendered = chat_markdown_with_attachments(
            body,
            &[],
            [
                caption(body, "[File 1]", "one"),
                caption(body, "[Image 2]", "two"),
            ],
        );
        let code = rendered.row_data(0).unwrap();
        assert_eq!(code.kind, ChatBlockKind::Code);
        assert_eq!(
            code.text,
            StyledText::from_markdown(
                r"&#32;&#32;&#32;&#32;café \[[**File 1**](<one>)\]&#10;&#10;\[[**Image 2**](<two>)\]",
            )
            .unwrap()
        );
        assert_eq!(rendered.row_data(1).unwrap().text, styled("**After**"));
    }

    #[test]
    fn authored_font_color_cannot_override_the_caption_tint() {
        let body = r#"<font color="red">[File 1]</font> then [File 1]"#;
        let outside_font = caption(body, "[File 1]", "outside");
        let start = body.find("[File 1]").unwrap();
        let rendered = chat_markdown_with_attachments(
            body,
            &[],
            [
                AttachmentCaption {
                    range: start..start + "[File 1]".len(),
                    action_key: "inside",
                    glyph: None,
                },
                outside_font,
            ],
        );
        assert_eq!(
            rendered.row_data(0).unwrap().text,
            StyledText::from_markdown(
                r#"\<font color\=\"red\"\>\[[**File 1**](<inside>)\]\<\/font\> then \[[**File 1**](<outside>)\]"#,
            )
            .unwrap()
        );
        let outside_only =
            chat_markdown_with_attachments(body, &[], [caption(body, "[File 1]", "outside")]);
        assert_eq!(
            outside_only.row_data(0).unwrap().text,
            StyledText::from_markdown(
                r#"<font color="red">[File 1]</font> then \[[**File 1**](<outside>)\]"#,
            )
            .unwrap()
        );
    }

    #[test]
    fn authored_underline_does_not_bleed_onto_the_caption_brackets() {
        let body = "<u >[File 1]</u>\n\n<u>Normal</u> [File 2]";
        let rendered = chat_markdown_with_attachments(
            body,
            &[],
            [
                caption(body, "[File 1]", "one"),
                caption(body, "[File 2]", "two"),
            ],
        );
        assert_eq!(
            rendered.row_data(0).unwrap().text,
            styled(r"\<u \>\[[**File 1**](<one>)\]\<\/u\>")
        );
        assert_eq!(
            rendered.row_data(1).unwrap().text,
            styled(r"<u>Normal</u> \[[**File 2**](<two>)\]")
        );
    }

    #[test]
    fn table_cells_preserve_inline_style_alignment_and_padding() {
        let body = "Before\n\n| Name | Result | Count |\n| :--- | :---: | ---: |\n| **A** | `x\\|y` | 32 |\n| B |\n\nAfter";
        let rendered = blocks(body, &[], &[]);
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
        let rendered = blocks(&format!("{table}\nAfter"), &[], &[]);
        assert_eq!(rendered[0].kind, ChatBlockKind::Prose);
        assert_eq!(rendered[0].text, StyledText::from_plain_text(&table));
        assert_eq!(rendered[1].text, styled("After"));
    }

    #[test]
    fn projects_headings_and_preserves_blank_lines_and_code() {
        let body = "# **Outcome**\n\nFirst paragraph.\n\n\nSecond paragraph.\n\n```sh\n  echo '**not bold**'\n\n  true\n```\n";
        let blocks = blocks(body, &[], &[]);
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
            &[],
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
        let rendered = blocks(body, &attachments, &[]);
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
        let rendered = blocks(body, &attachments, &[]);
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
        let rendered = blocks(body, &attachments, &[]);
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
    fn exact_captions_survive_paragraph_and_quote_image_splits() {
        let attachments = [attachment("img-1", "", true)];
        let body = "[File 1] ![Diagram](attachment:img-1) [File 1]\n\n\
                    > Café [File 2] ![Quote](attachment:img-1) after\n\
                    > [File 3]";
        let rendered = chat_markdown_with_attachments(
            body,
            &attachments,
            [
                caption(body, "[File 1]", "one"),
                caption(body, "[File 2]", "two"),
                caption(body, "[File 3]", "three"),
            ],
        );
        assert_eq!(rendered.row_count(), 6);
        assert_eq!(rendered.row_data(0).unwrap().text, styled("[File 1]"));
        let diagram = rendered.row_data(1).unwrap();
        assert_eq!(diagram.kind, ChatBlockKind::Image);
        assert_eq!(diagram.image_slot, 0);
        assert_eq!(
            rendered.row_data(2).unwrap().text,
            styled(r"\[[**File 1**](<one>)\]")
        );
        let before = rendered.row_data(3).unwrap();
        assert_eq!(before.kind, ChatBlockKind::Quote);
        assert_eq!(before.text, styled(r"Café \[[**File 2**](<two>)\]"));
        let quote = rendered.row_data(4).unwrap();
        assert_eq!(quote.kind, ChatBlockKind::Image);
        assert_eq!(quote.image_slot, 1);
        let after = rendered.row_data(5).unwrap();
        assert_eq!(after.kind, ChatBlockKind::Quote);
        assert_eq!(after.text, styled("after\n\\[[**File 3**](<three>)\\]"));
    }

    #[test]
    fn caption_inside_image_source_remains_actionable_without_hiding_other_images() {
        let attachments = [attachment("img-1", "", true)];
        let body = "![alt](attachment:img-1 \"[File 1]\") ![Visible](attachment:img-1)";
        let rendered =
            chat_markdown_with_attachments(body, &attachments, [caption(body, "[File 1]", "one")]);
        assert_eq!(rendered.row_count(), 2);
        assert_eq!(
            rendered.row_data(0).unwrap().text,
            styled(r#"\!\[alt\]\(attachment\:img\-1 \"\[[**File 1**](<one>)\]\"\)"#)
        );
        let image = rendered.row_data(1).unwrap();
        assert_eq!(image.kind, ChatBlockKind::Image);
        assert_eq!(image.label, "Visible");
        assert_eq!(image.image_slot, 0);
    }

    #[test]
    fn attachment_image_requires_exact_post_membership_and_preview_eligibility() {
        let attachments = [attachment("img-1", "", true)];
        let rendered = blocks(
            "![x](attachment:img-1)\n\n![x](attachment: img-1)",
            &attachments,
            &[],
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
