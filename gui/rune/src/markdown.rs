//! Inline chat text: the Rune counterpart of Slint's `StyledText`.
//!
//! Block structure comes from `bkpr_mobile_core::chat_markdown`; [`Rich`] renders its inline
//! subset into text plus styled byte ranges.

use bkpr_mobile_core::chat_markdown::{self, InlineText};
use htmlparser::{Token, Tokenizer};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::ops::Range;

/// One projected block of a post body.
pub type ChatBlock = chat_markdown::ChatBlock<Rich>;

const INLINE_OPTIONS: Options = Options::ENABLE_STRIKETHROUGH;

/// Inline styling of one byte range of [`Rich::text`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Inline {
    /// Strong emphasis.
    pub bold: bool,
    /// Emphasis.
    pub italic: bool,
    /// Strikethrough.
    pub strike: bool,
    /// Inline code.
    pub code: bool,
    /// `<u>` underline.
    pub underline: bool,
    /// `<font color="…">` colour as straight sRGB with alpha.
    pub color: Option<[u8; 4]>,
    /// Link destination, reported to the caller and never fetched.
    pub link: Option<String>,
}

/// Text with styled byte ranges: the Rune counterpart of Slint's `StyledText`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Rich {
    /// Display text; paragraphs and line breaks are `\n`.
    pub text: String,
    /// Non-overlapping styled ranges in ascending order.
    pub runs: Vec<(Range<usize>, Inline)>,
}

/// Inline styling whose end is still to come.
#[derive(Clone)]
enum Open {
    Strong,
    Emphasis,
    Strike,
    Link(String),
    Underline,
    Color([u8; 4]),
}

impl Open {
    /// The styling an opening HTML tag starts: `<u>`, or `<font>` with only a `color`.
    fn from_tag(html: &str) -> Option<Self> {
        let (mut font, mut open) = (false, None);
        for token in Tokenizer::from(html) {
            match token.ok()? {
                Token::ElementStart { local, .. } if local == "u" => open = Some(Self::Underline),
                Token::ElementStart { local, .. } if local == "font" => font = true,
                Token::Attribute {
                    local,
                    value: Some(value),
                    ..
                } if font && open.is_none() && local == "color" => {
                    open = Some(Self::Color(font_color(value.as_str())?));
                }
                Token::ElementEnd { .. } => {}
                _ => return None,
            }
        }
        open
    }
}

/// A `#` colour of 3, 4, 6 or 8 digits or a lowercase CSS name, which is all Slint takes in
/// `<font>`; `parse_color` knows more of CSS.
fn font_color(value: &str) -> Option<[u8; 4]> {
    let known = match value.strip_prefix('#') {
        Some(digits) => digits.bytes().all(|digit| digit.is_ascii_hexdigit()),
        None => value != "currentcolor" && value.bytes().all(|byte| byte.is_ascii_lowercase()),
    };
    known
        .then(|| rune_svg::parse_color(value, [0; 4]))
        .flatten()
}

impl InlineText for Rich {
    fn plain(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            runs: Vec::new(),
        }
    }

    /// Accepts what Slint's `StyledText::from_markdown` does, with the same paragraph, list and
    /// break layout.
    fn from_markdown(source: &str) -> Option<Self> {
        let mut out = Rich::default();
        let mut lists: Vec<Option<u64>> = Vec::new();
        let mut styles: Vec<Open> = Vec::new();
        let mut started = false;
        let begin = |out: &mut Rich, started: &mut bool, indent: usize, marker: Option<String>| {
            if *started {
                out.text.push('\n');
            }
            *started = true;
            out.text.extend(std::iter::repeat_n("    ", indent));
            if let Some(marker) = marker {
                out.text.push_str(&marker);
            }
        };
        let style = |styles: &[Open], code: bool| {
            let mut inline = Inline {
                code,
                ..Inline::default()
            };
            for open in styles {
                match open {
                    Open::Strong => inline.bold = true,
                    Open::Emphasis => inline.italic = true,
                    Open::Strike => inline.strike = true,
                    Open::Link(url) => inline.link = Some(url.clone()),
                    Open::Underline => inline.underline = true,
                    Open::Color(color) => inline.color = Some(*color),
                }
            }
            inline
        };
        let push = |out: &mut Rich, text: &str, inline: Inline| {
            let start = out.text.len();
            out.text.push_str(text);
            if inline != Inline::default() && !text.is_empty() {
                out.runs.push((start..out.text.len(), inline));
            }
        };
        for event in Parser::new_ext(source, INLINE_OPTIONS) {
            let indent = lists.len().saturating_sub(1);
            match event {
                Event::SoftBreak | Event::HardBreak => begin(&mut out, &mut started, indent, None),
                Event::Start(Tag::Paragraph) => begin(&mut out, &mut started, indent, None),
                Event::Start(Tag::List(first)) => lists.push(first),
                Event::End(TagEnd::List(_)) => {
                    lists.pop()?;
                }
                Event::Start(Tag::Item) => {
                    let marker = match lists.last_mut() {
                        Some(Some(index)) => {
                            let marker = format!("{index}. ");
                            *index += 1;
                            marker
                        }
                        _ => ["• ", "◦ ", "▪ "][indent % 3].to_owned(),
                    };
                    begin(&mut out, &mut started, indent, Some(marker));
                }
                Event::End(TagEnd::Paragraph | TagEnd::Item) => {}
                Event::Start(Tag::Strong) => styles.push(Open::Strong),
                Event::Start(Tag::Emphasis) => styles.push(Open::Emphasis),
                Event::Start(Tag::Strikethrough) => styles.push(Open::Strike),
                Event::Start(Tag::Link { dest_url, .. }) => {
                    styles.push(Open::Link(dest_url.into_string()))
                }
                Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough)
                | Event::End(TagEnd::Link) => {
                    styles.pop()?;
                }
                Event::Text(text) => {
                    started = true;
                    push(&mut out, &text, style(&styles, false));
                }
                Event::Code(text) => {
                    started = true;
                    push(&mut out, &text, style(&styles, true));
                }
                Event::InlineHtml(html) => match html.trim() {
                    "</u>" => match styles.pop() {
                        Some(Open::Underline) => {}
                        _ => return None,
                    },
                    "</font>" => match styles.pop() {
                        Some(Open::Color(_)) => {}
                        _ => return None,
                    },
                    tag => styles.push(Open::from_tag(tag)?),
                },
                _ => return None,
            }
        }
        if styles.is_empty() { Some(out) } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_mobile_core::chat_markdown::{AttachmentCaption, chat_markdown_with_attachments};

    /// The styled parts of `source`, or `None` if it is shown as written.
    fn parts(source: &str) -> Option<Vec<(String, Inline)>> {
        let rich = Rich::from_markdown(source)?;
        let part = |(range, inline): &(Range<usize>, Inline)| {
            (rich.text[range.clone()].to_owned(), inline.clone())
        };
        Some(rich.runs.iter().map(part).collect())
    }

    fn colored(color: [u8; 4]) -> Inline {
        Inline {
            color: Some(color),
            ..Inline::default()
        }
    }

    #[test]
    fn font_tags_take_the_colors_slint_takes() {
        for (tag, color) in [
            (r##"<font color="#1a2B3c">"##, [0x1a, 0x2b, 0x3c, 255]),
            (r##"<font color="#1a2b3c80">"##, [0x1a, 0x2b, 0x3c, 0x80]),
            (r##"<font color="#f0a">"##, [255, 0, 0xaa, 255]),
            (r##"<font color="#f0a8">"##, [255, 0, 0xaa, 0x88]),
            (r##"<font color="red">"##, [255, 0, 0, 255]),
            (r##"<font color='rebeccapurple'>"##, [102, 51, 153, 255]),
            (r##"<font  color = "transparent" >"##, [0; 4]),
        ] {
            let shown = parts(&format!("a {tag}late</font> b"));
            let expected = vec![("late".to_owned(), colored(color))];
            assert_eq!(shown, Some(expected), "{tag}");
        }
    }

    #[test]
    fn a_colored_word_leaves_the_rest_of_its_paragraph_styled() {
        let source =
            r#"**Done**, see [the plan](https://example.test), <font color="red">late</font>"#;
        let bold = Inline {
            bold: true,
            ..Inline::default()
        };
        let link = Inline {
            link: Some("https://example.test".into()),
            ..Inline::default()
        };
        let expected = [
            ("Done".to_owned(), bold),
            ("the plan".to_owned(), link),
            ("late".to_owned(), colored([255, 0, 0, 255])),
        ];
        assert_eq!(parts(source).as_deref(), Some(expected.as_slice()));
    }

    #[test]
    fn other_tags_and_colors_are_shown_as_written() {
        for tag in [
            r#"<font>"#,
            r#"<font color>"#,
            r#"<font color="">"#,
            r#"<font color="reddish">"#,
            r#"<font color="Red">"#,
            r#"<font color="currentcolor">"#,
            r#"<font color="rgb(1, 2, 3)">"#,
            r##"<font color="#12345">"##,
            r##"<font color="#ggg">"##,
            r#"<font color="red" size="7">"#,
            r#"<font color="red" color="blue">"#,
            r#"<u color="red">"#,
            r#"<span color="red">"#,
            r#"<img src="https://example.test/a.png">"#,
        ] {
            for end in ["</font>", "</u>", "</span>", ""] {
                assert_eq!(parts(&format!("a {tag}b{end}")), None, "{tag} {end}");
            }
        }
        assert_eq!(parts(r#"<font color="red">a</u>"#), None);
        assert_eq!(parts(r#"<font color="red">a"#), None);
    }

    #[test]
    fn a_colored_word_does_not_change_a_caption() {
        let body = r#"<font color="transparent">late</font> then [File 1]"#;
        let start = body.find("[File 1]").expect("caption");
        let caption = AttachmentCaption {
            range: start..body.len(),
            action_key: "bkpr-inline:m:0",
            glyph: None,
        };
        let blocks: Vec<ChatBlock> = chat_markdown_with_attachments(body, &[], [caption]);
        let rich = &blocks[0].text;
        assert_eq!(rich.text, "late then [File 1]");
        let [(late, faded), caption @ ..] = rich.runs.as_slice() else {
            panic!("no runs");
        };
        assert_eq!(
            (&rich.text[late.clone()], faded),
            ("late", &colored([0; 4]))
        );
        let label: String = (caption.iter())
            .map(|(range, _)| &rich.text[range.clone()])
            .collect();
        assert_eq!(label, "File 1");
        for (_, action) in caption {
            assert_eq!(action.link.as_deref(), Some("bkpr-inline:m:0"));
            assert_eq!(action.color, None);
        }
    }
}
