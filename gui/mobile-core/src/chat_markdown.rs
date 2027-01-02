//! Chat post projection: GFM block structure plus inline-styled text.
//!
//! The block walk owns structure, wrapping gaps, image slots and attachment captions. Inline
//! styling belongs to the front end's own [`InlineText`], which renders the same Markdown subset
//! into its text type. Untrusted markup never fetches assets; links are only reported.

use pulldown_cmark::{Alignment, Event, Options, Parser, Tag, TagEnd};
use std::{borrow::Cow, ops::Range};

/// A front end's inline-styled text.
pub trait InlineText: Clone + Default {
    /// Unstyled text, shown exactly as given.
    fn plain(text: &str) -> Self;
    /// Render inline CommonMark (emphasis, strong, strikethrough, code, links, lists,
    /// underline), or `None` for markup the front end cannot present, which is then shown
    /// literally. HTML comments are left out; [`visible_html`] does so for an HTML block.
    fn from_markdown(source: &str) -> Option<Self>;
}

/// What a block draws as.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ChatBlockKind {
    /// Paragraphs and lists.
    #[default]
    Prose,
    /// ATX or setext heading with its `level`.
    Heading,
    /// Fenced or indented code, literal.
    Code,
    /// Block quote.
    Quote,
    /// Thematic break.
    Rule,
    /// GFM table in `table_rows`.
    Table,
    /// A same-post previewable attachment image.
    Image,
    /// A same-post widget script, shown as its label until the reader runs it.
    Widget,
}

/// Horizontal alignment of one table column.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ChatTableAlignment {
    /// Start-aligned (the default).
    #[default]
    Left,
    /// Centred.
    Center,
    /// End-aligned.
    Right,
}

/// One table cell.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatTableCell<T> {
    /// Inline-styled cell content.
    pub text: T,
    /// Column alignment.
    pub alignment: ChatTableAlignment,
}

/// One table row; the header row comes first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatTableRow<T> {
    /// Cells in column order.
    pub cells: Vec<ChatTableCell<T>>,
}

/// One projected block of a post body.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChatBlock<T> {
    /// Inline-styled content.
    pub text: T,
    /// Presentation kind.
    pub kind: ChatBlockKind,
    /// Heading level, 1 to 6.
    pub level: i32,
    /// Source line breaks before this block, for vertical rhythm.
    pub blank_lines: i32,
    /// Table rows for [`ChatBlockKind::Table`].
    pub table_rows: Vec<ChatTableRow<T>>,
    /// Attachment ID of an image or widget block.
    pub attachment: String,
    /// Accessible label of an image or widget block.
    pub label: String,
    /// Zero-based index among the post's image and widget blocks.
    pub image_slot: i32,
}

/// The attachment facts the projection needs.
#[derive(Clone, Debug)]
pub struct ChatAttachment {
    /// Channel-scoped attachment ID.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Sender description, or empty.
    pub description: String,
    /// Whether a bounded thumbnail exists.
    pub previewable: bool,
    /// Whether it is a widget script.
    pub widget: bool,
}

/// Most table cells one post projects. GFM pads short rows with empty cells, so the expansion is
/// bounded before building UI models.
pub const TABLE_CELL_BUDGET: usize = 2048;

struct ParsedImage {
    span: Range<usize>,
    alt: String,
    destination: String,
}

/// Project a UTF-8 chat body once for the shared timeline. The original body is
/// not modified, and untrusted markup cannot fetch assets or open links.
pub fn chat_markdown<T: InlineText>(body: &str) -> Vec<ChatBlock<T>> {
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

/// A display annotation for one committed mention of a participant.
pub struct MentionLabel<'a> {
    /// Exact UTF-8 byte range in the unchanged post body.
    pub range: Range<usize>,
    /// Opaque key the front end resolves to the participant, in the alphabet of
    /// [`AttachmentCaption::action_key`].
    pub key: &'a str,
}

/// A committed range of the body shown as a link of its own.
struct Annotation<'a> {
    range: Range<usize>,
    action_key: &'a str,
    label: Label<'a>,
}

#[derive(Clone, Copy)]
enum Label<'a> {
    /// What is between the brackets of an attachment caption, behind this glyph.
    Caption(Option<&'a str>),
    /// The whole range.
    Mention,
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

/// Project same-post `attachment:` images as lazy image blocks if they are previewable, and as
/// widget blocks if they name a widget script.
/// Render only the label inside each committed caption as a bold, theme-colored native link.
/// The caller must authorize each action in the displayed post before acting. Invalid ranges
/// stay inert; source that would hide an authorized caption is shown literally, except for an HTML
/// comment, which hides its captions too.
pub fn chat_markdown_with_attachments<'a, T: InlineText>(
    body: &str,
    attachments: &[ChatAttachment],
    captions: impl IntoIterator<Item = AttachmentCaption<'a>>,
) -> Vec<ChatBlock<T>> {
    chat_markdown_with_annotations(body, attachments, captions, [])
}

/// [`chat_markdown_with_attachments`], with each committed mention as a bold link to its key.
///
/// A mention Markdown doesn't show as plain text (in code, a link or styled markup, or cut by it)
/// keeps the author's text without the link. A link to one of the keys that the author wrote is
/// shown literally, so only a committed range ever reads as a mention.
pub fn chat_markdown_with_annotations<'a, T: InlineText>(
    body: &str,
    attachments: &[ChatAttachment],
    captions: impl IntoIterator<Item = AttachmentCaption<'a>>,
    mentions: impl IntoIterator<Item = MentionLabel<'a>>,
) -> Vec<ChatBlock<T>> {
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
                    && valid_key(action_key)
            },
        )
        .map(|caption| Annotation {
            range: caption.range,
            action_key: caption.action_key,
            label: Label::Caption(caption.glyph),
        })
        .collect();
    if !captions.is_empty() {
        let comments = comments(body, BLOCK_OPTIONS);
        for caption in &mut captions {
            let range = &caption.range;
            if (comments.iter()).any(|hidden| hidden.start < range.start && range.end < hidden.end)
            {
                caption.range = NOWHERE;
            }
        }
    }
    captions.extend(placed_mentions(body, mentions));
    captions.sort_unstable_by_key(|caption| caption.range.start);
    let mut end = 0;
    captions.retain(|caption| {
        if caption.range.start < end {
            return false;
        }
        end = caption.range.end;
        true
    });
    blocks(body, attachments, &captions)
}

/// The mentions at their range where all of that is plain text in the rendered body, and past every
/// block elsewhere: there they show nowhere, but still keep the author from linking to their key.
fn placed_mentions<'a>(
    body: &str,
    mentions: impl IntoIterator<Item = MentionLabel<'a>>,
) -> Vec<Annotation<'a>> {
    let mut mentions: Vec<_> = mentions
        .into_iter()
        .filter(|mention| {
            valid_key(mention.key)
                && (body.get(mention.range.clone()))
                    .is_some_and(|text| !text.is_empty() && !text.contains(['\r', '\n']))
        })
        .map(|mention| (mention.range.start, mention))
        .collect();
    if mentions.is_empty() {
        return Vec::new();
    }
    let (mut hidden, mut styled) = (0..0, 0_usize);
    for (event, range) in Parser::new_ext(body, BLOCK_OPTIONS).into_offset_iter() {
        match event {
            Event::Start(
                Tag::Link { .. } | Tag::Image { .. } | Tag::CodeBlock(_) | Tag::HtmlBlock,
            ) if range.end > hidden.end => hidden = range,
            Event::InlineHtml(html) if html.starts_with("<font") || html.starts_with("<u") => {
                styled += 1;
            }
            Event::InlineHtml(html) if matches!(html.as_ref(), "</font>" | "</u>") => {
                styled = styled.saturating_sub(1);
            }
            Event::Text(_) if styled == 0 && !hidden.contains(&range.start) => {
                for (covered, mention) in &mut mentions {
                    if range.contains(covered) {
                        *covered = range.end.min(mention.range.end);
                    }
                }
            }
            _ => {}
        }
    }
    mentions
        .into_iter()
        .map(|(covered, mention)| Annotation {
            range: if covered == mention.range.end {
                mention.range
            } else {
                NOWHERE
            },
            action_key: mention.key,
            label: Label::Mention,
        })
        .collect()
}

type Edit<'a> = (Range<usize>, Option<&'a Annotation<'a>>);

const INLINE_OPTIONS: Options = Options::ENABLE_STRIKETHROUGH;
const BLOCK_OPTIONS: Options = INLINE_OPTIONS.union(Options::ENABLE_TABLES);

/// Where an annotation goes that shows nowhere but still reserves its key: past every block.
const NOWHERE: Range<usize> = usize::MAX..usize::MAX;

/// What an HTML block that starts with a comment shows as literal text, or `None` for any other
/// block.
pub fn visible_html(html: &str) -> Option<String> {
    comment_length(html.trim_start())?;
    let shown: String = visible(html, 0..html.len(), &html_comments(html)).collect();
    Some(shown.trim().to_owned())
}

/// The comments in the source of an HTML block, in order, without what is only text in a tag's
/// attribute or a script.
fn html_comments(html: &str) -> Vec<Range<usize>> {
    let mut comments = Vec::new();
    let mut at = 0;
    while let Some(next) = html[at..].find('<') {
        at += next;
        let rest = &html[at..];
        if let Some(length) = comment_length(rest) {
            comments.push(at..at + length);
            at += length;
        } else if rest.starts_with("<!--") || holds_raw_text(rest) {
            break;
        } else {
            at += tag_length(rest);
        }
    }
    comments
}

/// The length of the HTML comment `source` starts with.
fn comment_length(source: &str) -> Option<usize> {
    let inside = source.strip_prefix("<!--")?;
    if let Some(empty) = ["<!-->", "<!--->"]
        .into_iter()
        .find(|empty| source.starts_with(empty))
    {
        return Some(empty.len());
    }
    Some("<!--".len() + inside.find("-->")? + "-->".len())
}

/// Whether `source` starts with a tag whose content is text, where nothing is a comment.
fn holds_raw_text(source: &str) -> bool {
    ["script", "style", "textarea", "title"].iter().any(|name| {
        source
            .get(1..=name.len())
            .is_some_and(|tag| tag.eq_ignore_ascii_case(name))
            && !source[1 + name.len()..].starts_with(|ch: char| ch.is_ascii_alphanumeric())
    })
}

/// The length of the tag `source` starts with, whose quoted attributes may contain `>`, or of its
/// `<` if it starts with none. A tag without an end takes all of `source`.
fn tag_length(source: &str) -> usize {
    if !source[1..].starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '/') {
        return 1;
    }
    let mut quote = None;
    for (at, byte) in source.bytes().enumerate() {
        match (quote, byte) {
            (None, b'>') => return at + 1,
            (None, b'"' | b'\'') => quote = Some(byte),
            (Some(open), _) if open == byte => quote = None,
            _ => {}
        }
    }
    source.len()
}

/// The HTML comments of Markdown `source`, in order.
fn comments(source: &str, options: Options) -> Vec<Range<usize>> {
    if !source.contains("<!--") {
        return Vec::new();
    }
    let mut comments = Vec::new();
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        match event {
            Event::InlineHtml(html) if html.starts_with("<!--") => comments.push(range),
            Event::Start(Tag::HtmlBlock) => comments.extend(
                html_comments(&source[range.clone()])
                    .into_iter()
                    .map(|inner| range.start + inner.start..range.start + inner.end),
            ),
            _ => {}
        }
    }
    comments
}

/// The parts of `source` in `range` outside `comments`. Of the spaces on both sides of a comment,
/// one remains, or none where the comment starts a line.
fn visible<'a>(
    source: &'a str,
    range: Range<usize>,
    comments: &[Range<usize>],
) -> impl Iterator<Item = &'a str> {
    let mut parts = Vec::new();
    let mut at = range.start;
    for comment in comments {
        if comment.end <= at || range.end <= comment.start {
            continue;
        }
        parts.push(&source[at..comment.start.max(at)]);
        at = comment.end.min(range.end);
        let before = &source[..comment.start];
        if (before.is_empty() || before.ends_with([' ', '\n']))
            && source[at..range.end].starts_with(' ')
        {
            at += 1;
        }
    }
    parts.push(&source[at..range.end]);
    parts.into_iter()
}

/// Whether `source` has comments and nothing else to show.
fn only_comments(source: &str, comments: &[Range<usize>]) -> bool {
    !comments.is_empty()
        && visible(source, 0..source.len(), comments).all(|part| part.trim().is_empty())
}

/// How much of inline `source` is comments and the space around them, before anything else. Alone,
/// a fragment that starts with a comment would parse as an HTML block.
fn leading_comments(source: &str) -> usize {
    let mut length = 0;
    loop {
        let rest = source[length..].trim_start_matches([' ', '\t']);
        let Some(comment) = comment_length(rest) else {
            return if length == 0 {
                0
            } else {
                source.len() - rest.len()
            };
        };
        length = source.len() - rest.len() + comment;
    }
}

fn blocks<T: InlineText>(
    body: &str,
    attachments: &[ChatAttachment],
    captions: &[Annotation<'_>],
) -> Vec<ChatBlock<T>> {
    let mut result = Vec::new();
    let mut events = Parser::new_ext(body, BLOCK_OPTIONS).into_offset_iter();
    let mut table_cells_left = TABLE_CELL_BUDGET;
    let mut next_image_slot = 0;
    let mut end = 0;
    // The gap before a block of comments, which the block after it takes over.
    let mut hidden_gap = None;
    while let Some((event, outer)) = events.next() {
        let gap = append_gap(body, end..outer.start.max(end), captions, &mut result);
        let gap = match hidden_gap.take() {
            Some(_) if result.is_empty() => 0,
            Some(before) => gap.max(before),
            None => gap,
        };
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
                table_rows: rows,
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
                let (kind, level, text) = match tag {
                    Tag::Heading { level, .. } => {
                        let text = inner.map_or_else(
                            || Some(T::default()),
                            |mut range| {
                                visibility.cover(&range);
                                range.start += leading_comments(&body[range.clone()]);
                                if range.is_empty() {
                                    return None;
                                }
                                styled_fragment(body, range, captions, InlineSyntax::Plain)
                            },
                        );
                        (ChatBlockKind::Heading, level as i32, text)
                    }
                    Tag::CodeBlock(_) => {
                        let code = code.strip_suffix('\n').unwrap_or(&code);
                        let text = literal_edited(code, &code_captions, captions, &[]);
                        (ChatBlockKind::Code, 0, Some(text))
                    }
                    Tag::BlockQuote(_) => {
                        visibility.cover(&outer);
                        let syntax = InlineSyntax::Quote {
                            starts_line: true,
                            trim: false,
                        };
                        let text = styled_fragment(body, outer.clone(), captions, syntax);
                        (ChatBlockKind::Quote, 0, text)
                    }
                    _ => {
                        visibility.cover(&outer);
                        let text =
                            styled_fragment(body, outer.clone(), captions, InlineSyntax::Plain);
                        (ChatBlockKind::Prose, 0, text)
                    }
                };
                let Some(text) = text else {
                    hidden_gap = Some(gap);
                    continue;
                };
                Some(ChatBlock {
                    kind,
                    level,
                    text,
                    ..ChatBlock::default()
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
            .unwrap_or_else(|| {
                let comments = match fallback_kind {
                    ChatBlockKind::Code => Vec::new(),
                    _ => comments(&body[outer.clone()], BLOCK_OPTIONS),
                };
                ChatBlock {
                    kind: fallback_kind,
                    text: literal_fragment(body, outer, captions, &comments),
                    ..ChatBlock::default()
                }
            });
        result.push(ChatBlock {
            blank_lines: gap,
            ..block
        });
    }
    append_gap(body, end..body.len(), captions, &mut result);
    result
}

fn append_gap<T: InlineText>(
    body: &str,
    range: Range<usize>,
    captions: &[Annotation<'_>],
    result: &mut Vec<ChatBlock<T>>,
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
        text: literal_fragment(body, start..start + source.len(), captions, &[]),
        blank_lines: blank_lines(&gap[..leading]),
        ..ChatBlock::default()
    });
    (blank_lines(&from_first_line[source.len()..]) - 1).max(0)
}

fn push_split_blocks<T: InlineText>(
    result: &mut Vec<ChatBlock<T>>,
    blocks: Vec<ChatBlock<T>>,
    gap: i32,
    next_image_slot: &mut i32,
) {
    let mut first = true;
    for mut block in blocks {
        if matches!(block.kind, ChatBlockKind::Image | ChatBlockKind::Widget) {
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

fn table<'a, T: InlineText>(
    body: &'a str,
    events: &mut impl Iterator<Item = (Event<'a>, Range<usize>)>,
    alignments: &[Alignment],
    cells_left: &mut usize,
    captions: &[Annotation<'_>],
    visibility: &mut SourceVisibility<'_>,
) -> Option<Vec<ChatTableRow<T>>> {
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
                let mut range = start..start + trimmed.trim_end().len();
                visibility.cover(&range);
                range.start += leading_comments(&body[range.clone()]);
                let text = styled_fragment(body, range, captions, InlineSyntax::TableCell)
                    .unwrap_or_default();
                cells.push(ChatTableCell { text, alignment });
            }
            Event::End(TagEnd::TableHead | TagEnd::TableRow) if !cut_off => {
                rows.push(ChatTableRow {
                    cells: std::mem::take(&mut cells),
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
        let Some(attachment) = attachments.iter().find(|attachment| {
            attachment.id == id && (attachment.previewable || attachment.widget)
        }) else {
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

fn image_block<T: InlineText>(image: &ParsedImage, attachment: &ChatAttachment) -> ChatBlock<T> {
    let alt = image.alt.trim();
    let label = if !alt.is_empty() {
        alt.to_owned()
    } else if !attachment.description.is_empty() {
        attachment.description.clone()
    } else {
        attachment.name.clone()
    };
    ChatBlock {
        kind: if attachment.widget {
            ChatBlockKind::Widget
        } else {
            ChatBlockKind::Image
        },
        attachment: attachment.id.clone(),
        label: label.clone(),
        text: T::plain(label.as_str()),
        ..Default::default()
    }
}

struct SplitSource<'a> {
    body: &'a str,
    outer: &'a Range<usize>,
    captions: &'a [Annotation<'a>],
}

fn split_paragraph<T: InlineText>(
    source: SplitSource<'_>,
    images: Vec<(&ParsedImage, &ChatAttachment)>,
    visibility: &mut SourceVisibility<'_>,
) -> Option<Vec<ChatBlock<T>>> {
    split_images(source, images, visibility, false)
}

fn split_quote<T: InlineText>(
    source: SplitSource<'_>,
    images: Vec<(&ParsedImage, &ChatAttachment)>,
    visibility: &mut SourceVisibility<'_>,
) -> Option<Vec<ChatBlock<T>>> {
    split_images(source, images, visibility, true)
}

fn split_images<T: InlineText>(
    source: SplitSource<'_>,
    images: Vec<(&ParsedImage, &ChatAttachment)>,
    visibility: &mut SourceVisibility<'_>,
    quoted: bool,
) -> Option<Vec<ChatBlock<T>>> {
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
    fn push_text<T: InlineText>(
        &self,
        mut range: Range<usize>,
        quoted: bool,
        visibility: &mut SourceVisibility<'_>,
        blocks: &mut Vec<ChatBlock<T>>,
    ) {
        visibility.cover(&range);
        range.start += leading_comments(&self.body[range.clone()]);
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
        if let Some(text) = styled_fragment(self.body, range, self.captions, syntax) {
            blocks.push(ChatBlock {
                kind,
                text,
                ..ChatBlock::default()
            });
        }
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

fn styled<T: InlineText>(source: &str, comments: &[Range<usize>]) -> T {
    T::from_markdown(source).unwrap_or_else(|| plain(source, comments))
}

fn plain<T: InlineText>(source: &str, comments: &[Range<usize>]) -> T {
    if comments.is_empty() {
        return T::plain(source);
    }
    T::plain(&visible(source, 0..source.len(), comments).collect::<String>())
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

fn captions_in<'a>(outer: &Range<usize>, captions: &'a [Annotation<'a>]) -> &'a [Annotation<'a>] {
    let start = captions.partition_point(|caption| caption.range.start < outer.start);
    let after_start = &captions[start..];
    &after_start[..after_start.partition_point(|caption| caption.range.end <= outer.end)]
}

// Projected children cover source in order. A skipped caption keeps this enclosing fragment
// incomplete even if later captions are visible; the caller will keep the source instead.
#[derive(Clone, Copy)]
struct SourceVisibility<'a> {
    remaining: &'a [Annotation<'a>],
}

impl<'a> SourceVisibility<'a> {
    fn new(outer: &Range<usize>, captions: &'a [Annotation<'a>]) -> Self {
        Self {
            remaining: captions_in(outer, captions),
        }
    }

    fn cover(&mut self, range: &Range<usize>) -> &'a [Annotation<'a>] {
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

/// `comments` are ranges of the fragment, as for the functions below.
fn literal_fragment<T: InlineText>(
    body: &str,
    range: Range<usize>,
    captions: &[Annotation<'_>],
    comments: &[Range<usize>],
) -> T {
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
    literal_edited(source, &edits, captions, comments)
}

fn literal_edited<T: InlineText>(
    source: &str,
    edits: &[Edit<'_>],
    captions: &[Annotation<'_>],
    comments: &[Range<usize>],
) -> T {
    if !edits.is_empty()
        && let Some(text) = styled_edited(source, edits, captions, comments, true)
    {
        return text;
    }
    plain(source, comments)
}

/// The styled source in `range`, or `None` if that is nothing but comments.
fn styled_fragment<T: InlineText>(
    body: &str,
    range: Range<usize>,
    captions: &[Annotation<'_>],
    syntax: InlineSyntax,
) -> Option<T> {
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
    let comments = comments(normalized, INLINE_OPTIONS);
    if only_comments(normalized, &comments) {
        return None;
    }
    if captions.is_empty() {
        return Some(styled(normalized, &comments));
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
        let comments = self::comments(&body[range.clone()], BLOCK_OPTIONS);
        return Some(literal_fragment(body, range, captions, &comments));
    }
    if committed.is_empty() && !normalized.contains(['[', '<']) {
        return Some(styled(normalized, &comments));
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
        return Some(literal_edited(normalized, &edits, captions, &comments));
    }
    edits.extend(
        candidates
            .into_iter()
            .map(|(range, key, _)| (range, Some(key))),
    );
    if edits.is_empty() {
        return Some(styled(normalized, &comments));
    }
    edits.sort_unstable_by_key(|(range, _)| range.start);
    let text = styled_edited(normalized, &edits, captions, &comments, false);
    Some(text.unwrap_or_else(|| {
        edits.retain(|(_, key)| key.is_some());
        literal_edited(normalized, &edits, captions, &comments)
    }))
}

fn attachment_label(caption: &str) -> Option<&str> {
    caption.strip_prefix('[')?.strip_suffix(']')
}

fn has_target(captions: &[Annotation<'_>], target: &str) -> bool {
    captions.iter().any(|caption| caption.action_key == target)
}

fn styled_edited<T: InlineText>(
    source: &str,
    edits: &[Edit<'_>],
    captions: &[Annotation<'_>],
    comments: &[Range<usize>],
    literal: bool,
) -> Option<T> {
    let mut markdown = String::with_capacity(source.len());
    let push_visible = |output: &mut String, range| {
        for part in visible(source, range, comments) {
            push_literal(output, part);
        }
    };
    let push_source = |output: &mut String, range: Range<usize>| {
        if literal {
            push_visible(output, range);
        } else {
            output.push_str(&source[range]);
        }
    };
    let mut generated = Vec::new();
    let mut end = 0;
    for (range, caption) in edits {
        source.get(end..range.start)?;
        push_source(&mut markdown, end..range.start);
        if let Some(caption) = caption {
            let text = source.get(range.clone())?;
            let (text, close) = match caption.label {
                Label::Caption(glyph) => {
                    if let Some(glyph) = glyph {
                        push_literal(&mut markdown, glyph);
                        markdown.push(' ');
                    }
                    markdown.push_str(r"\[");
                    (attachment_label(text)?, r"\]")
                }
                Label::Mention => (text, ""),
            };
            let start = markdown.len();
            markdown.push_str("[**");
            push_literal(&mut markdown, text);
            markdown.push_str("**](<");
            markdown.push_str(caption.action_key);
            markdown.push_str(">)");
            generated.push((start..markdown.len(), caption.action_key));
            markdown.push_str(close);
        } else {
            push_visible(&mut markdown, range.clone());
        }
        end = range.end;
    }
    push_source(&mut markdown, end..source.len());

    // The app uses the same CommonMark options. Prove that every recognized action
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
    T::from_markdown(&markdown)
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
