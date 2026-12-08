use crate::{ChatBlock, ChatBlockKind};
use pulldown_cmark::{Event, Options, Parser, Tag};
use slint::{ModelRc, StyledText, VecModel};
use std::{borrow::Cow, ops::Range};

/// Project a UTF-8 chat body once for the shared timeline. The original body is
/// not modified, and untrusted markup cannot fetch assets or open links.
pub fn chat_markdown(body: &str) -> ModelRc<ChatBlock> {
    ModelRc::new(VecModel::from(blocks(body)))
}

fn blocks(body: &str) -> Vec<ChatBlock> {
    let mut result = Vec::new();
    let mut events = Parser::new_ext(body, Options::ENABLE_STRIKETHROUGH).into_offset_iter();
    let mut end = 0;
    while let Some((event, outer)) = events.next() {
        let gap = blank_lines(&body[end..outer.start.max(end)]);
        end = outer.end.max(end);
        let block = match event {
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
