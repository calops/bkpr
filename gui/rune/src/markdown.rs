//! Inline chat text: the Rune counterpart of Slint's `StyledText`.
//!
//! Block structure comes from `bkpr_mobile_core::chat_markdown`; [`Rich`] renders its inline
//! subset into text plus styled byte ranges.

use bkpr_mobile_core::chat_markdown::{self, InlineText};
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
    /// `<font color="#rrggbb">` colour as packed sRGB.
    pub color: Option<u32>,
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
        #[derive(Clone)]
        enum Open {
            Strong,
            Emphasis,
            Strike,
            Link(String),
            Underline,
            Color(u32),
        }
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
                    "<u>" => styles.push(Open::Underline),
                    "</u>" => match styles.pop() {
                        Some(Open::Underline) => {}
                        _ => return None,
                    },
                    "</font>" => match styles.pop() {
                        Some(Open::Color(_)) => {}
                        _ => return None,
                    },
                    tag => {
                        let color = tag
                            .strip_prefix("<font color=\"#")
                            .and_then(|rest| rest.strip_suffix("\">"))
                            .filter(|hex| hex.len() == 6)
                            .and_then(|hex| u32::from_str_radix(hex, 16).ok())?;
                        styles.push(Open::Color(color));
                    }
                },
                _ => return None,
            }
        }
        if styles.is_empty() { Some(out) } else { None }
    }
}
