//! Inline chat text: Markdown as styled byte ranges for Rune.
//!
//! Block structure comes from `bkpr_mobile_core::chat_markdown`; [`Rich`] renders its inline
//! subset into text plus styled byte ranges.

use bkpr_mobile_core::chat_history::mention_slot;
use bkpr_mobile_core::chat_markdown::{self, InlineText, visible_html};
use htmlparser::{Token, Tokenizer};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, TextMergeStream};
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
    /// The entry of the post's mentions this names.
    pub mention: Option<usize>,
}

/// Text with styled byte ranges.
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
    Mention(usize),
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

/// A `#` colour of 3, 4, 6 or 8 digits or a lowercase CSS name, which is all a post's
/// `<font>` may use; `parse_color` knows more of CSS.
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

    /// Inline Markdown with paragraphs, lists and breaks. `None` for a construct it can't show.
    fn from_markdown(source: &str) -> Option<Self> {
        let mut out = Rich::default();
        let mut lists: Vec<Option<u64>> = Vec::new();
        let mut styles: Vec<Open> = Vec::new();
        let mut started = false;
        // Where the text of the last list item starts, after its marker.
        let mut item_start = None;
        // An HTML block's source, and whether the text before it still has to end its line.
        let (mut html_block, mut ends_line) = (String::new(), false);
        // A comment with a space before it, which shows none of a space after it.
        let mut spaced_comment = false;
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
                    Open::Mention(slot) => inline.mention = Some(*slot),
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
        // An escape or entity ends a text event; merged, a link's label stays one link.
        for event in TextMergeStream::new(Parser::new_ext(source, INLINE_OPTIONS)) {
            let indent = lists.len().saturating_sub(1);
            let after_space = std::mem::take(&mut spaced_comment);
            if matches!(event, Event::Text(_) | Event::Code(_)) && std::mem::take(&mut ends_line) {
                begin(&mut out, &mut started, indent, None);
            }
            match event {
                Event::SoftBreak | Event::HardBreak => begin(&mut out, &mut started, indent, None),
                Event::Start(Tag::Paragraph) => {
                    begin(&mut out, &mut started, indent, None);
                    ends_line = false;
                }
                Event::Start(Tag::HtmlBlock) => {
                    html_block.clear();
                    ends_line = started && item_start != Some(out.text.len());
                }
                Event::Html(html) => html_block.push_str(&html),
                Event::End(TagEnd::HtmlBlock) => {
                    let shown = visible_html(&html_block)?;
                    if !shown.is_empty() {
                        if ends_line {
                            begin(&mut out, &mut started, indent, None);
                        }
                        push(&mut out, &shown, style(&styles, false));
                        started = true;
                        ends_line = true;
                    }
                }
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
                    item_start = Some(out.text.len());
                    ends_line = false;
                }
                Event::End(TagEnd::Paragraph | TagEnd::Item) => {}
                Event::Start(Tag::Strong) => styles.push(Open::Strong),
                Event::Start(Tag::Emphasis) => styles.push(Open::Emphasis),
                Event::Start(Tag::Strikethrough) => styles.push(Open::Strike),
                Event::Start(Tag::Link { dest_url, .. }) => {
                    styles.push(match mention_slot(&dest_url) {
                        Some(slot) => Open::Mention(slot),
                        None => Open::Link(dest_url.into_string()),
                    })
                }
                Event::End(TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough)
                | Event::End(TagEnd::Link) => {
                    styles.pop()?;
                }
                Event::Text(text) => {
                    started = true;
                    let text = text
                        .strip_prefix(' ')
                        .filter(|_| after_space)
                        .unwrap_or(&text);
                    push(&mut out, text, style(&styles, false));
                }
                Event::Code(text) => {
                    started = true;
                    push(&mut out, &text, style(&styles, true));
                }
                Event::InlineHtml(html) if html.starts_with("<!--") => {
                    spaced_comment = after_space || out.text.ends_with(' ');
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
    use bkpr_mobile_core::chat_markdown::{
        AttachmentCaption, MentionLabel, chat_markdown_with_annotations,
        chat_markdown_with_attachments,
    };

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
    fn font_tags_take_hex_and_named_colors() {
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
    fn a_link_is_whole_and_apart_from_its_neighbour() {
        let link = Inline {
            link: Some("https://example.test".into()),
            ..Inline::default()
        };
        let source = r"[a &amp; b\_c](https://example.test)[d](https://example.test)";
        let expected = [("a & b_c".to_owned(), link.clone()), ("d".to_owned(), link)];
        assert_eq!(parts(source).as_deref(), Some(expected.as_slice()));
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

    /// The words shown as a mention, each with its slot, in a post that says `body`, whose
    /// mentions are the occurrences of `named` there. Checks that all other text stays.
    fn mentioned(body: &str, named: &[&str]) -> Vec<(String, usize)> {
        let mut from = 0;
        let labels: Vec<_> = named
            .iter()
            .enumerate()
            .map(|(slot, name)| {
                let start = from + body[from..].find(name).expect("name in the post");
                from = start + name.len();
                (start..from, format!("bkpr-mention:{slot}"))
            })
            .collect();
        let labels = labels.iter().map(|(range, key)| MentionLabel {
            range: range.clone(),
            key,
        });
        let blocks = chat_markdown_with_annotations::<Rich>(body, &[], [], labels);
        let cells = blocks
            .iter()
            .flat_map(|block| block.table_rows.iter().flat_map(|row| &row.cells));
        let texts = blocks
            .iter()
            .map(|block| &block.text)
            .chain(cells.map(|cell| &cell.text));
        texts
            .flat_map(|rich| {
                rich.runs.iter().filter_map(|(range, inline)| {
                    assert!(
                        !(inline.link.as_deref()).is_some_and(|url| url.starts_with("bkpr-")),
                        "{body}: a mention opens as a link"
                    );
                    Some((rich.text[range.clone()].to_owned(), inline.mention?))
                })
            })
            .collect()
    }

    #[test]
    fn committed_ranges_read_as_mentions_beside_other_markup() {
        let two = [("@Mira".to_owned(), 0), ("@Ren".to_owned(), 1)];
        for body in [
            "@Mira ask @Ren",
            "**now** @Mira, `x` and\n\n- @Ren",
            "> @Mira\n\n# @Ren",
            "| a | b |\n| - | - |\n| @Mira | @Ren |",
            "é @Mira [the plan](https://example.test) @Ren",
        ] {
            assert_eq!(mentioned(body, &["@Mira", "@Ren"]), two, "{body}");
        }
        // The same name typed beside a mention names nobody.
        assert_eq!(mentioned("@Mira and @Mira", &["@Mira"]), two[..1]);
    }

    #[test]
    fn a_mention_hidden_by_markup_stays_the_authors_text() {
        for body in [
            "`@Mira`",
            "```\n@Mira\n```",
            "[@Mira](https://example.test)",
            r#"<font color="red">@Mira</font>"#,
        ] {
            assert_eq!(mentioned(body, &["@Mira"]), [], "{body}");
        }
    }

    #[test]
    fn a_comment_neither_shows_its_mentions_nor_moves_those_around_it() {
        let ren = [("@Ren".to_owned(), 1)];
        for body in [
            "<!-- @Mira --> \n\nask @Ren",
            "ask <!-- @Mira --> *or* @Ren",
            "# <!-- @Mira --> @Ren",
        ] {
            assert_eq!(mentioned(body, &["@Mira", "@Ren"]), ren, "{body}");
        }
    }

    #[test]
    fn an_author_cannot_write_a_mention() {
        for body in [
            "[@Mira](bkpr-mention:0) and @Ren",
            "[@Mira](<bkpr-mention:0>) and @Ren",
            "[@Mira][x] and @Ren\n\n[x]: bkpr-mention:0",
            "<bkpr-mention:0> and @Ren",
        ] {
            let shown = mentioned(body, &["@Ren"]);
            assert!(
                shown.iter().all(|(text, _)| text == "@Ren"),
                "{body}: {shown:?}"
            );
        }
        // The key of a mention that shows nowhere is no more free than that of one that does.
        let hidden = mentioned("`@Ren` [@Mira](bkpr-mention:0)", &["@Ren"]);
        assert_eq!(hidden, []);
        // Nor does a post without mentions show one.
        let rich = Rich::from_markdown("[@Mira](bkpr-mention:0)");
        let named = rich.is_some_and(|rich| rich.runs.iter().any(|(_, i)| i.color.is_some()));
        assert!(!named);
    }
}

#[cfg(test)]
mod block_tests {
    use super::*;
    use bkpr_mobile_core::chat_markdown::{
        AttachmentCaption, ChatAttachment, ChatBlockKind, ChatTableAlignment, TABLE_CELL_BUDGET,
        chat_markdown_with_attachments,
    };

    fn styled(source: &str) -> Rich {
        Rich::from_markdown(source).unwrap_or_else(|| Rich::plain(source))
    }

    fn blocks<'a>(
        body: &str,
        attachments: &[ChatAttachment],
        captions: impl IntoIterator<Item = AttachmentCaption<'a>>,
    ) -> Vec<ChatBlock> {
        chat_markdown_with_attachments(body, attachments, captions)
    }

    fn attachment(id: &str, description: &str, previewable: bool) -> ChatAttachment {
        ChatAttachment {
            id: id.into(),
            name: format!("{id}.png"),
            description: description.into(),
            previewable,
            widget: false,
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
        let rendered = blocks(
            body,
            &[],
            [AttachmentCaption {
                glyph: Some("◆"),
                ..caption(body, "[File 1]", "bkpr-inline:m:0")
            }],
        );
        let actual = &rendered[0].text;
        let expected = Rich::from_markdown(
            r"**Café** [File 1] then ◆ \[[**File 1**](<bkpr-inline:m:0>)\], *done*.",
        )
        .unwrap();
        assert_eq!(*actual, expected);
    }

    #[test]
    fn authored_urls_cannot_impersonate_committed_targets_elsewhere_in_the_post() {
        let body = "**See** [fake][action] and [web](https://example.test).\n\n[action]: <bkpr-inline:m:0>\n\nThen [File 1].";
        // Definitions that are outside a projected block already stay unresolved.
        let inline = "**See** [fake](<bkpr-inline:m&#58;0>) and [web](https://example.test).";
        for body in [body.to_owned(), format!("{inline}\n\nThen [File 1].")] {
            let rendered = blocks(&body, &[], [caption(&body, "[File 1]", "bkpr-inline:m:0")]);
            let expected = if body.starts_with(inline) {
                r"**See** \[fake\]\(\<bkpr\-inline\:m\&\#58\;0\>\) and [web](https://example.test)."
            } else {
                "**See** [fake][action] and [web](https://example.test)."
            };
            assert_eq!(rendered[0].text, styled(expected));
            assert_eq!(
                rendered[1].text,
                Rich::from_markdown(r"Then \[[**File 1**](<bkpr-inline:m:0>)\].").unwrap()
            );
        }
    }

    #[test]
    fn forged_and_authentic_links_in_one_paragraph_do_not_share_a_target() {
        let body = "<bkpr-inline:m:0> *before* [File 1]";
        let actual = blocks(body, &[], [caption(body, "[File 1]", "bkpr-inline:m:0")]);
        assert_eq!(
            actual[0].text,
            Rich::from_markdown(
                r"\<bkpr\-inline\:m\:0\> *before* \[[**File 1**](<bkpr-inline:m:0>)\]",
            )
            .unwrap()
        );
    }

    #[test]
    fn unsupported_markup_falls_back_to_literal_text_around_committed_caption() {
        let body = "<mark>Text</mark> [Image 1]";
        let actual = blocks(body, &[], [caption(body, "[Image 1]", "bkpr-inline:m:0")]);
        assert_eq!(
            actual[0].text,
            Rich::from_markdown(r"\<mark\>Text\<\/mark\> \[[**Image 1**](<bkpr-inline:m:0>)\]")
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
        let rendered = blocks(body, &[], captions);
        assert_eq!(
            rendered[0].text,
            Rich::from_markdown(
                r#"\[authored\]\(https\:\/\/example\.test \"\[[**File 1**](<one>)\]\"\)"#
            )
            .unwrap()
        );
        let code = &rendered[1];
        assert_eq!(code.kind, ChatBlockKind::Code);
        assert_eq!(
            code.text,
            Rich::from_markdown(r"café \[[**File 2**](<two>)\]").unwrap()
        );
    }

    #[test]
    fn keeps_offsets_through_quote_table_and_inline_code() {
        let body = "# Header [File 1]\n\n> Quote\n> next [File 2]\n\n| Code | Attachment |\n| --- | --- |\n| `a\\|b` | [File 3] |\n\n`literal [File 4]`";
        let captions = ["[File 1]", "[File 2]", "[File 3]", "[File 4]"]
            .into_iter()
            .zip(["one", "two", "three", "four"])
            .map(|(text, key)| caption(body, text, key));
        let rendered = blocks(body, &[], captions);
        assert_eq!(
            rendered[0].text,
            Rich::from_markdown(r"Header \[[**File 1**](<one>)\]").unwrap()
        );
        assert_eq!(
            rendered[1].text,
            Rich::from_markdown("Quote\nnext \\[[**File 2**](<two>)\\]\n").unwrap()
        );
        let row = &rendered[2].table_rows[1];
        assert_eq!(row.cells[0].text, styled("`a|b`"));
        assert_eq!(
            row.cells[1].text,
            Rich::from_markdown(r"\[[**File 3**](<three>)\]").unwrap()
        );
        assert_eq!(
            rendered[3].text,
            Rich::from_markdown(r"\`literal \[[**File 4**](<four>)\]\`").unwrap()
        );
    }

    #[test]
    fn preserves_omitted_reference_definitions_in_source_order() {
        let body = "[first]: /before \"[File 1]\"\n\n**Visible**\n\n[last]: /after \"[Image 2]\"";
        let rendered = blocks(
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
            rendered[0].text,
            Rich::from_markdown(r#"\[first\]\: \/before \"◆ \[[**File 1**](<first>)\]\""#).unwrap()
        );
        assert_eq!(rendered[1].text, styled("**Visible**"));
        assert_eq!(
            rendered[2].text,
            Rich::from_markdown(r#"\[last\]\: \/after \"\[[**Image 2**](<last>)\]\""#).unwrap()
        );
    }

    #[test]
    fn preserves_captions_in_excess_gfm_cells() {
        let body = "| Name |\n| --- |\n| [File 1] | [File 2] |\n\n**After**";
        let rendered = blocks(
            body,
            &[],
            [
                caption(body, "[File 1]", "one"),
                caption(body, "[File 2]", "two"),
            ],
        );
        let table_source = &rendered[0];
        assert_eq!(table_source.kind, ChatBlockKind::Prose);
        assert_eq!(
            table_source.text,
            Rich::from_markdown(
                r"\| Name \|&#10;\| \-\-\- \|&#10;\| \[[**File 1**](<one>)\] \| \[[**File 2**](<two>)\] \|&#10;",
            )
            .unwrap()
        );
        assert_eq!(rendered[1].text, styled("**After**"));
    }

    #[test]
    fn preserves_normalized_indented_code_with_captions() {
        let body = "        café [File 1]\r\n\r\n    [Image 2]\r\n\r\n**After**";
        let rendered = blocks(
            body,
            &[],
            [
                caption(body, "[File 1]", "one"),
                caption(body, "[Image 2]", "two"),
            ],
        );
        let code = &rendered[0];
        assert_eq!(code.kind, ChatBlockKind::Code);
        assert_eq!(
            code.text,
            Rich::from_markdown(
                r"&#32;&#32;&#32;&#32;café \[[**File 1**](<one>)\]&#10;&#10;\[[**Image 2**](<two>)\]",
            )
            .unwrap()
        );
        assert_eq!(rendered[1].text, styled("**After**"));
    }

    #[test]
    fn authored_font_color_cannot_override_the_caption_tint() {
        let body = r##"<font color="#ff0000">[File 1]</font> then [File 1]"##;
        let outside_font = caption(body, "[File 1]", "outside");
        let start = body.find("[File 1]").unwrap();
        let rendered = blocks(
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
            rendered[0].text,
            Rich::from_markdown(
                r##"\<font color\=\"\#ff0000\"\>\[[**File 1**](<inside>)\]\<\/font\> then \[[**File 1**](<outside>)\]"##,
            )
            .unwrap()
        );
        let outside_only = blocks(body, &[], [caption(body, "[File 1]", "outside")]);
        assert_eq!(
            outside_only[0].text,
            Rich::from_markdown(
                r##"<font color="#ff0000">[File 1]</font> then \[[**File 1**](<outside>)\]"##,
            )
            .unwrap()
        );
    }

    #[test]
    fn authored_underline_does_not_bleed_onto_the_caption_brackets() {
        let body = "<u >[File 1]</u>\n\n<u>Normal</u> [File 2]";
        let rendered = blocks(
            body,
            &[],
            [
                caption(body, "[File 1]", "one"),
                caption(body, "[File 2]", "two"),
            ],
        );
        assert_eq!(
            rendered[0].text,
            styled(r"\<u \>\[[**File 1**](<one>)\]\<\/u\>")
        );
        assert_eq!(
            rendered[1].text,
            styled(r"<u>Normal</u> \[[**File 2**](<two>)\]")
        );
    }

    #[test]
    fn table_cells_preserve_inline_style_alignment_and_padding() {
        let body = "Before\n\n| Name | Result | Count |\n| :--- | :---: | ---: |\n| **A** | `x\\|y` | 32 |\n| B |\n\nAfter";
        let rendered = blocks(body, &[], []);
        assert_eq!(rendered.len(), 3);
        assert_eq!(rendered[1].kind, ChatBlockKind::Table);
        assert_eq!(rendered[1].blank_lines, 1);
        let table = &rendered[1].table_rows;
        assert_eq!(table.len(), 3);
        let first = &table[1].cells;
        assert_eq!(first[0].text, styled("**A**"));
        let result = &first[1];
        assert_eq!(result.alignment, ChatTableAlignment::Center);
        assert_eq!(result.text, styled("`x|y`"));
        assert_eq!(first[2].alignment, ChatTableAlignment::Right);
        let sparse = &table[2].cells;
        assert_eq!(sparse.len(), 3);
        assert_eq!(sparse[2].text, styled(""));
        assert_eq!(rendered[2].text, styled("After"));
    }

    #[test]
    fn an_over_budget_table_keeps_its_source_and_does_not_consume_the_next_paragraph() {
        let row = "| value |\n";
        let table = format!("| name |\n| --- |\n{}", row.repeat(TABLE_CELL_BUDGET));
        let rendered = blocks(&format!("{table}\nAfter"), &[], []);
        assert_eq!(rendered[0].kind, ChatBlockKind::Prose);
        assert_eq!(rendered[0].text, Rich::plain(&table));
        assert_eq!(rendered[1].text, styled("After"));
    }

    #[test]
    fn projects_headings_and_preserves_blank_lines_and_code() {
        let body = "# **Outcome**\n\nFirst paragraph.\n\n\nSecond paragraph.\n\n```sh\n  echo '**not bold**'\n\n  true\n```\n";
        let blocks = blocks(body, &[], []);
        assert_eq!(blocks[0].kind, ChatBlockKind::Heading);
        assert_eq!(blocks[0].text, styled("**Outcome**"));
        assert_eq!(blocks[1].blank_lines, 1);
        assert_eq!(blocks[2].blank_lines, 2);
        assert_eq!(blocks[3].kind, ChatBlockKind::Code);
        assert_eq!(
            blocks[3].text,
            Rich::plain("  echo '**not bold**'\n\n  true")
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
            [],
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
    fn a_widget_script_gets_a_block_of_its_own() {
        let script = ChatAttachment {
            widget: true,
            ..attachment("card", "Fallback", false)
        };
        let attachments = [attachment("img-1", "", true), script];
        let body =
            "![](attachment:img-1)\n\nTry ![Pick one](attachment:card) now\n\n![](attachment:card)";
        let rendered = blocks(body, &attachments, []);
        let widgets = rendered
            .iter()
            .filter(|block| block.kind == ChatBlockKind::Widget)
            .map(|block| (block.label.as_str(), block.image_slot));
        assert_eq!(
            widgets.collect::<Vec<_>>(),
            [("Pick one", 1), ("Fallback", 2)]
        );
        assert!(rendered.iter().any(|block| block.text == styled("now")));
    }

    #[test]
    fn unknown_remote_non_png_and_nested_images_stay_plain_fallback() {
        let attachments = [
            attachment("img-1", "Description", false),
            attachment("img-2", "Description", true),
        ];
        let body = "![not eligible](attachment:img-1)\n\n![unknown](attachment:missing)\n\n![remote](https://example.test/image.png)\n\n![local](/tmp/image.png)\n\n```\n![code](attachment:img-2)\n```\n\n[![linked](attachment:img-2)](https://example.test)";
        let rendered = blocks(body, &attachments, []);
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
        let rendered = blocks(body, &attachments, []);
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
        let rendered = blocks(body, &attachments, []);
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
        let rendered = blocks(
            body,
            &attachments,
            [
                caption(body, "[File 1]", "one"),
                caption(body, "[File 2]", "two"),
                caption(body, "[File 3]", "three"),
            ],
        );
        assert_eq!(rendered.len(), 6);
        assert_eq!(rendered[0].text, styled("[File 1]"));
        let diagram = &rendered[1];
        assert_eq!(diagram.kind, ChatBlockKind::Image);
        assert_eq!(diagram.image_slot, 0);
        assert_eq!(rendered[2].text, styled(r"\[[**File 1**](<one>)\]"));
        let before = &rendered[3];
        assert_eq!(before.kind, ChatBlockKind::Quote);
        assert_eq!(before.text, styled(r"Café \[[**File 2**](<two>)\]"));
        let quote = &rendered[4];
        assert_eq!(quote.kind, ChatBlockKind::Image);
        assert_eq!(quote.image_slot, 1);
        let after = &rendered[5];
        assert_eq!(after.kind, ChatBlockKind::Quote);
        assert_eq!(after.text, styled("after\n\\[[**File 3**](<three>)\\]"));
    }

    #[test]
    fn caption_inside_image_source_remains_actionable_without_hiding_other_images() {
        let attachments = [attachment("img-1", "", true)];
        let body = "![alt](attachment:img-1 \"[File 1]\") ![Visible](attachment:img-1)";
        let rendered = blocks(body, &attachments, [caption(body, "[File 1]", "one")]);
        assert_eq!(rendered.len(), 2);
        assert_eq!(
            rendered[0].text,
            styled(r#"\!\[alt\]\(attachment\:img\-1 \"\[[**File 1**](<one>)\]\"\)"#)
        );
        let image = &rendered[1];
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
            [],
        );
        let images: Vec<_> = rendered
            .iter()
            .filter(|block| block.kind == ChatBlockKind::Image)
            .collect();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].attachment, "img-1");
        assert_eq!(images[0].label, "x");
    }

    /// The text of every block of `body`, with a table's cells as blocks of their own.
    fn shown(body: &str) -> Vec<String> {
        blocks(body, &[], [])
            .into_iter()
            .flat_map(|block| {
                let cells = block.table_rows.into_iter().flat_map(|row| row.cells);
                let cells: Vec<_> = cells.map(|cell| cell.text.text).collect();
                if cells.is_empty() {
                    vec![block.text.text]
                } else {
                    cells
                }
            })
            .collect()
    }

    #[test]
    fn comments_are_invisible_wherever_markdown_allows_them() {
        for (body, expected) in [
            ("one <!-- two --> three", &["one three"][..]),
            ("one<!-- two\ntwo -- > --> three", &["one three"]),
            ("a<!---->b<!-->c<!--->d", &["abcd"]),
            (
                "before\n\n<!-- a\n\n**b** -->\n\nafter",
                &["before", "after"],
            ),
            ("before\n<!-- a -->\nafter", &["before", "after"]),
            ("<!-- a --><!-- b -->", &[]),
            ("<!-- a --> after", &["after"]),
            ("<!-- a\n--> after\n\nlast", &["after", "last"]),
            ("# <!-- a --> Title", &["Title"]),
            ("# <!-- a -->\n\ntext", &["text"]),
            ("> <!-- a -->\n\ntext", &["text"]),
            ("> one <!-- a\n> b --> two", &["one two"]),
            ("> one\n>\n> <!-- a\n> b -->\n>\n> two", &["one\ntwo"]),
            ("- one <!-- a -->\n- <!-- b --> two", &["• one \n• two"]),
            ("- one\n  <!-- a -->\n  two", &["• one\ntwo"]),
            (
                "| a | b |\n| - | - |\n| <!-- c --> **d** | e <!-- f --> |",
                &["a", "b", "d", "e "],
            ),
        ] {
            assert_eq!(shown(body), expected, "{body:?}");
        }
    }

    #[test]
    fn markdown_around_a_comment_keeps_its_styles_and_links() {
        let body = "**one** <!-- [x](https://hidden.test) -->[two](https://example.test)";
        assert_eq!(
            blocks(body, &[], [])[0].text,
            styled("**one** [two](https://example.test)")
        );
        // Taking the comment out of the source would make a link of this.
        let [block] = &blocks("[a]<!-- b -->(https://example.test)", &[], [])[..] else {
            panic!("one block");
        };
        assert_eq!(block.text, Rich::plain("[a](https://example.test)"));
    }

    #[test]
    fn text_that_only_looks_like_a_comment_is_shown() {
        for (body, expected) in [
            ("`<!-- a -->`", "<!-- a -->"),
            ("```html\n<!-- a -->\n```", "<!-- a -->"),
            ("    <!-- a -->", "<!-- a -->"),
            (r"\<!-- a -->", "<!-- a -->"),
            ("&lt;!-- a --&gt;", "<!-- a -->"),
            ("one <!-- a", "one <!-- a"),
            ("<!-- a", "<!-- a"),
            ("one <!- a -->", "one <!- a -->"),
            (
                r#"<i title="<!-- a -->">b</i>"#,
                r#"<i title="<!-- a -->">b</i>"#,
            ),
            (
                "<div title=\"<!-- a -->\">\nb\n</div>",
                "<div title=\"<!-- a -->\">\nb\n</div>",
            ),
            (
                "<script>\n\"<!-- a -->\"\n</script>",
                "<script>\n\"<!-- a -->\"\n</script>",
            ),
        ] {
            assert_eq!(shown(body), [expected], "{body:?}");
        }
    }

    #[test]
    fn markup_shown_as_written_still_hides_its_comments() {
        for (body, expected) in [
            ("<mark>a</mark> <!-- b --> c", "<mark>a</mark> c"),
            ("<div>\n<!-- a -->b\n</div>", "<div>\nb\n</div>"),
            (
                "- a <!-- b -->c\n\n  ```\n  <!-- d -->\n  ```",
                "- a c\n\n  ```\n  <!-- d -->\n  ```",
            ),
        ] {
            assert_eq!(shown(body), [expected], "{body:?}");
        }
    }

    #[test]
    fn hidden_blocks_leave_no_extra_space() {
        let gaps = |body| -> Vec<_> {
            (blocks(body, &[], []).iter())
                .map(|block| block.blank_lines)
                .collect()
        };
        assert_eq!(gaps("<!-- a -->\n\none\n\n<!-- b -->\n\ntwo"), [0, 1]);
        assert_eq!(gaps("one\n\n\n<!-- b -->\ntwo"), [0, 2]);
    }

    #[test]
    fn nothing_inside_a_comment_can_be_pressed() {
        let attachments = [attachment("img-1", "", true)];
        let body = "<!-- [File 1] ![x](attachment:img-1) -->\n\n\
                    a <!-- [File 2] --> ![y](attachment:img-1) <!-- b --> **c** [File 3]";
        let rendered = blocks(
            body,
            &attachments,
            [
                caption(body, "[File 1]", "one"),
                caption(body, "[File 2]", "two"),
                caption(body, "[File 3]", "three"),
            ],
        );
        let [before, image, after] = &rendered[..] else {
            panic!("{rendered:?}");
        };
        assert_eq!(before.text, Rich::plain("a "));
        assert_eq!((image.label.as_str(), image.image_slot), ("y", 0));
        assert_eq!(after.text, styled(r"**c** \[[**File 3**](<three>)\]"));
    }

    #[test]
    fn captions_keep_their_place_beside_comments_in_literal_markup() {
        let body = "<mark>a</mark> <!-- b --> [File 1] <!-- c -->d";
        let rendered = blocks(body, &[], [caption(body, "[File 1]", "one")]);
        assert_eq!(
            rendered[0].text,
            styled(r"\<mark\>a\<\/mark\> \[[**File 1**](<one>)\] d")
        );
        let body = "<!-- b --> see [File 1]";
        let rendered = blocks(body, &[], [caption(body, "[File 1]", "one")]);
        assert_eq!(rendered[0].text, styled(r"see \[[**File 1**](<one>)\]"));
    }
}
