use crate::{
    ChatAttachment, ChatBlock, ChatBlockKind, ChatTableAlignment, ChatTableCell, ChatTableRow,
};
pub use bkpr_mobile_core::chat_markdown::AttachmentCaption;
use bkpr_mobile_core::chat_markdown::{self as core, InlineText};
use slint::{ModelRc, StyledText, VecModel};

/// Slint's inline text for the shared Markdown projection.
#[derive(Clone, Default)]
pub struct Styled(StyledText);

impl InlineText for Styled {
    fn plain(text: &str) -> Self {
        Self(StyledText::from_plain_text(text))
    }

    fn from_markdown(source: &str) -> Option<Self> {
        StyledText::from_markdown(source).ok().map(Self)
    }
}

/// Project a UTF-8 chat body once for the shared timeline. The original body is
/// not modified, and untrusted markup cannot fetch assets or open links.
pub fn chat_markdown(body: &str) -> ModelRc<ChatBlock> {
    chat_markdown_with_attachments(body, &[], [])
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
    let attachments: Vec<_> = attachments
        .iter()
        .map(|attachment| core::ChatAttachment {
            id: attachment.id.to_string(),
            name: attachment.name.to_string(),
            description: attachment.description.to_string(),
            previewable: attachment.previewable,
        })
        .collect();
    chat_blocks(core::chat_markdown_with_attachments(
        body,
        &attachments,
        captions,
    ))
}

/// Present blocks of the shared Markdown projection.
pub fn chat_blocks(blocks: Vec<core::ChatBlock<Styled>>) -> ModelRc<ChatBlock> {
    model(blocks.into_iter().map(block))
}

fn model<T: Clone + 'static>(rows: impl Iterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(rows.collect::<VecModel<_>>())
}

fn block(block: core::ChatBlock<Styled>) -> ChatBlock {
    ChatBlock {
        text: block.text.0,
        kind: match block.kind {
            core::ChatBlockKind::Prose => ChatBlockKind::Prose,
            core::ChatBlockKind::Heading => ChatBlockKind::Heading,
            core::ChatBlockKind::Code => ChatBlockKind::Code,
            core::ChatBlockKind::Quote => ChatBlockKind::Quote,
            core::ChatBlockKind::Rule => ChatBlockKind::Rule,
            core::ChatBlockKind::Table => ChatBlockKind::Table,
            core::ChatBlockKind::Image => ChatBlockKind::Image,
        },
        level: block.level,
        blank_lines: block.blank_lines,
        table_rows: model(block.table_rows.into_iter().map(|row| ChatTableRow {
            cells: model(row.cells.into_iter().map(|cell| ChatTableCell {
                text: cell.text.0,
                alignment: match cell.alignment {
                    core::ChatTableAlignment::Left => ChatTableAlignment::Left,
                    core::ChatTableAlignment::Center => ChatTableAlignment::Center,
                    core::ChatTableAlignment::Right => ChatTableAlignment::Right,
                },
            })),
        })),
        attachment: block.attachment.into(),
        label: block.label.into(),
        image_slot: block.image_slot,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_mobile_core::chat_markdown::TABLE_CELL_BUDGET;
    use slint::Model as _;

    fn styled(source: &str) -> StyledText {
        StyledText::from_markdown(source).unwrap_or_else(|_| StyledText::from_plain_text(source))
    }

    fn blocks(
        body: &str,
        attachments: &[ChatAttachment],
        captions: &[AttachmentCaption<'_>],
    ) -> Vec<ChatBlock> {
        assert!(captions.is_empty(), "captions go through the public entry");
        chat_markdown_with_attachments(body, attachments, [])
            .iter()
            .collect()
    }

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
