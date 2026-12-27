//! Posts of the transcript: header, tags, Markdown blocks and attachments.

use super::table::table;
use super::{hold, save, widget};
use crate::app::AppState;
use crate::chat::{Card, CardContent, Chat, Row, card_key, post_key};
use crate::fonts::block_line;
use crate::icons;
use crate::markdown::{ChatBlock, Inline, Rich};
use crate::theme::{self, Palette};
use crate::ui::{
    BLOCK_ROUNDING, action_surface, announced, body, card_reveal, mono, pill, sans, spinner,
};
use bkpr_foreground_transport::PostIntent;
use bkpr_mobile_core::chat_history::PostAttachment;
use bkpr_mobile_core::chat_images::{ImageState, Key};
use bkpr_mobile_core::chat_markdown::ChatBlockKind;
use bkpr_mobile_core::chat_widgets;
use bkpr_mobile_core::links::external_link_url;
use rune::{
    Align, Color, El, IntersectionEntry, IntersectionSpec, Link, Pixels, Span, SurfaceFit, Tx, col,
    icon, memo, rich, row, text,
};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

/// Side margin of the transcript's text.
pub const GUTTER: f32 = 18.0;
/// Tallest image inside a post.
const IMAGE_HEIGHT: f32 = 260.0;
/// Side of an attachment thumbnail.
const THUMBNAIL: f32 = 56.0;
/// Image occurrences of attachment cards start here, after those of the post's body.
const CARD_OCCURRENCE: i32 = 100_000;

/// What a post reads from the chat besides its own content.
struct Context<'a> {
    s: &'a AppState,
    chat: &'a Chat,
    row: &'a Row,
    width: f32,
    p: &'a Palette,
}

/// One post in a text column `width` wide, built again only when something it shows changes.
pub fn post(s: &AppState, chat: &Chat, row: &Row, width: f32, p: &Palette) -> El {
    let context = Context {
        s,
        chat,
        row,
        width,
        p,
    };
    let version = context.version();
    memo(post_key(row.sequence), version, || context.view())
}

impl Context<'_> {
    /// Everything the view of this post depends on.
    fn version(&self) -> u64 {
        let mut hash = DefaultHasher::new();
        let glass = self.p.appearance;
        (
            self.p.dark,
            glass.glass,
            glass.blur.to_bits(),
            glass.tint_percent.to_bits(),
            self.width.to_bits(),
            self.chat.live(),
            self.chat.may_transfer(),
            self.chat.expanded.contains(&self.row.sequence),
            self.s.tables.epoch(),
            &self.row.id,
            self.row.body.len(),
        )
            .hash(&mut hash);
        for (index, block) in self.row.body.iter().enumerate() {
            if block.kind == ChatBlockKind::Table {
                self.s.tables.geometry(self.row, index).hash(&mut hash);
            }
            if block.kind == ChatBlockKind::Widget {
                let (key, widgets) = (self.widget_key(block), &self.chat.widgets);
                widgets.hash_view(&key, &self.s.model.widget_support, &mut hash);
                let run = widgets.run(&key);
                run.map(|run| self.s.widgets.stamp(run)).hash(&mut hash);
                self.s.widgets.last(&key).is_some().hash(&mut hash);
                self.chat.awaits(&key).hash(&mut hash);
                self.s.type_scale.get().to_bits().hash(&mut hash);
            }
        }
        if !self.row.attachments.is_empty() {
            self.chat.reader.images.visit().hash(&mut hash);
        }
        for attachment in &self.row.attachments {
            if attachment.previewable {
                for full in [false, true] {
                    let key = Key::new(&self.row.id, &attachment.id, full);
                    let state = self.chat.image(&key);
                    (
                        state.image.is_some(),
                        state.busy,
                        state.failed,
                        state.status,
                        state.aspect.to_bits(),
                    )
                        .hash(&mut hash);
                }
            }
            match self.card(attachment).map(|card| &card.shows) {
                None => 0_u8.hash(&mut hash),
                Some(CardContent::Preview) => 1_u8.hash(&mut hash),
                Some(CardContent::Saving) => 2_u8.hash(&mut hash),
                Some(CardContent::SaveFailed(error)) => error.hash(&mut hash),
            }
        }
        hash.finish()
    }

    fn card(&self, attachment: &PostAttachment) -> Option<&Card> {
        self.chat.card_of(&self.row.id, &attachment.id)
    }

    fn view(&self) -> El {
        let (row, p) = (self.row, self.p);
        let mut post = col().w_full().gap(5.0).child(self.header());
        let tags = self.tags();
        if !tags.is_empty() {
            post = post.child(rune::row().key("tags").gap(5.0).children(tags));
        }
        if !row.body.is_empty() {
            post = post.child(
                col().key("blocks").w_full().children(
                    row.body
                        .iter()
                        .enumerate()
                        .map(|(index, block)| self.block(index, block)),
                ),
            );
        }
        if row.attachments.is_empty() {
            return post;
        }
        let open = self.chat.expanded.contains(&row.sequence);
        post.child(attachments_toggle(
            row.sequence,
            row.attachments.len(),
            open,
            self.width,
            p,
        ))
        .child(
            card_reveal(
                "attachment-list",
                open,
                col().w_full().gap(5.0).children(
                    row.attachments
                        .iter()
                        .enumerate()
                        .map(|(index, attachment)| self.attachment(index, attachment)),
                ),
            )
            .frame_motion(theme::FEEDBACK),
        )
    }

    fn header(&self) -> El {
        let (row, p) = (self.row, self.p);
        let font = mono(13.0, 700.0);
        let header = rune::row().w_full().gap(8.0).center_y().child(
            text(row.author.clone())
                .min_h(block_line(&font))
                .font(font)
                .color(p.ink)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        );
        if row.timestamp.is_empty() {
            return header;
        }
        header.child(
            text(row.timestamp.clone())
                .font(sans(12.0, 400.0))
                .color(p.muted),
        )
    }

    fn tags(&self) -> Vec<El> {
        let (row, p) = (self.row, self.p);
        let intent = match row.intent {
            PostIntent::Report => Some(("Report", p.green)),
            PostIntent::Question => Some(("Question", p.amber)),
            PostIntent::Note => None,
        };
        intent
            .into_iter()
            .chain(row.reply.then_some(("Reply", p.secondary)))
            .chain(row.source.then_some(("Linked context", p.accent)))
            .chain(row.backend.then_some(("Bkpr event", p.secondary)))
            .chain(row.coordinator.then_some(("Coordinator", p.info)))
            .map(|(label, tint)| tag(label, tint, p))
            .collect()
    }

    fn block(&self, index: usize, block: &ChatBlock) -> El {
        let p = self.p;
        let prose = |size, color| rich_text(&block.text, size, false, color, p);
        let element = match block.kind {
            ChatBlockKind::Rule => rune::el().w_full().h(1.0).fill(p.rule),
            ChatBlockKind::Table => table(self.s, self.row, index, self.width, p),
            ChatBlockKind::Image => self.image(block),
            ChatBlockKind::Widget => self.widget(block),
            ChatBlockKind::Code => col()
                .w_full()
                .radius(theme::TILE_RADIUS)
                .fill(p.inset)
                .px(9.0)
                .py(8.0)
                .child(rich_text(&block.text, 13.0, true, p.ink, p)),
            ChatBlockKind::Quote => col()
                .w_full()
                .pl(9.0)
                .child(
                    rune::el()
                        .w(2.0)
                        .fill(p.rule)
                        .pin(Some(0.0), Some(0.0), None, Some(0.0)),
                )
                .child(prose(theme::BODY_SIZE, p.secondary)),
            ChatBlockKind::Heading => prose((23.0 - block.level as f32 * 2.0).max(16.0), p.ink),
            ChatBlockKind::Prose => prose(theme::BODY_SIZE, p.ink),
        };
        col()
            .key(format!("block-{index}"))
            .w_full()
            .pt(block.blank_lines.max(0) as f32 * 9.0)
            .child(element)
    }

    fn widget_key(&self, block: &ChatBlock) -> chat_widgets::Key {
        chat_widgets::Key {
            post: self.row.id.clone(),
            slot: block.image_slot,
        }
    }

    /// A widget shown in the body where the author placed it.
    fn widget(&self, block: &ChatBlock) -> El {
        let mut files = self.row.attachments.iter();
        let Some(attachment) = files.find(|file| file.id == block.attachment) else {
            return body(block.label.clone(), 14.0, self.p.ink);
        };
        let key = self.widget_key(block);
        widget::inline(self.s, key, &block.label, attachment, self.width, self.p)
    }

    /// An attachment image shown in the body where the author placed it.
    fn image(&self, block: &ChatBlock) -> El {
        let p = self.p;
        let key = Key::full(&self.row.id, &block.attachment);
        let state = self.chat.image(&key);
        let limit = IMAGE_HEIGHT.min(self.width * 0.75);
        let height = if state.aspect > 0.0 {
            limit.min(self.width * state.aspect)
        } else {
            limit
        };
        let slot = col().w_full().h(height).center();
        let slot = match &state.image {
            Some(image) => slot.pixels_fit(image, SurfaceFit::Fit),
            None => {
                let line =
                    |label: &str| body(label.to_owned(), 13.0, p.secondary).align(Align::Center);
                let mut slot = slot.gap(2.0).px(10.0).clip_y();
                if !block.label.is_empty() {
                    slot = slot.child(line(&block.label));
                }
                if state.busy {
                    slot = slot.child(line("Loading image…"));
                } else if state.failed && !state.status.is_empty() {
                    slot = slot.child(announced(line(&state.status)));
                }
                slot
            }
        };
        self.image_slot(slot, "image", key, block.image_slot, &block.label)
    }

    /// `slot` as a button opening the image `key` full screen, loading it while on screen.
    fn image_slot(&self, slot: El, name: &str, key: Key, occurrence: i32, label: &str) -> El {
        let live = self.chat.live();
        let visit = self.chat.reader.images.visit();
        let press = key.clone();
        // A new visit, or a channel that is live again, asks every slot to report afresh.
        let id = format!(
            "{name}-{}-{}-{occurrence}-{}",
            key.post,
            key.attachment,
            if live { visit } else { -1 }
        );
        let slot = action_surface(
            slot,
            &id,
            &format!("Open image: {label}"),
            live,
            self.p,
            move |s: &mut AppState| {
                s.chat(|chat, _| chat.open_image(&press.post, &press.attachment));
            },
        );
        if !live {
            return slot;
        }
        slot.on_intersection(
            IntersectionSpec::new(),
            move |s: &mut AppState, seen: IntersectionEntry, _: &mut Tx| {
                s.chat(|chat, _| chat.image_seen(&key, occurrence, seen.is_intersecting, visit));
            },
        )
    }

    fn attachment(&self, index: usize, attachment: &PostAttachment) -> El {
        let p = self.p;
        let card = self.card(attachment);
        let mut summary = row().w_full().gap(9.0);
        if attachment.previewable {
            summary = summary.child(self.thumbnail(index, attachment));
        }
        let mut name = row().w_full().gap(5.0);
        if !attachment.glyph.is_empty() {
            name = name.child(
                text(attachment.glyph.clone())
                    .font(mono(14.0, 400.0))
                    .color(p.secondary),
            );
        }
        let mut details = col()
            .grow(1.0)
            .min_w(0.0)
            .gap(3.0)
            .child(
                name.child(
                    text(attachment.name.clone())
                        .font(sans(14.0, 700.0))
                        .color(p.ink)
                        .wrap_anywhere()
                        .grow(1.0)
                        .min_w(0.0),
                ),
            )
            .child(
                text(attachment.size.clone())
                    .font(sans(12.0, 400.0))
                    .color(p.secondary),
            );
        if !attachment.description.is_empty() {
            details = details
                .child(body(attachment.description.clone(), 13.0, p.secondary).key("description"));
        }
        details = details.child(self.attachment_actions(attachment, card));
        let id = card_key(&self.row.id, &attachment.id);
        col()
            .key(id)
            .w_full()
            .padding(8.0)
            .gap(6.0)
            .radius(theme::TILE_RADIUS)
            .border(1.0, p.rule)
            .fill(p.pill_tint)
            .child(summary.child(details))
            .child(card_reveal(
                "card-content",
                card.is_some(),
                self.card_content(attachment, card),
            ))
    }

    fn thumbnail(&self, index: usize, attachment: &PostAttachment) -> El {
        let p = self.p;
        let key = Key::new(&self.row.id, &attachment.id, false);
        let state = self.chat.image(&key);
        let slot = row()
            .size(THUMBNAIL, THUMBNAIL)
            .radius(theme::TILE_RADIUS)
            .fill(p.inset)
            .border(1.0, p.rule)
            .center();
        let slot = match &state.image {
            Some(image) => slot.child(
                rune::el()
                    .size(THUMBNAIL - 2.0, THUMBNAIL - 2.0)
                    .pixels_fit(image, SurfaceFit::Fit),
            ),
            None if state.busy => slot.child(spinner(18.0, p)),
            None => slot.child(text("PNG").font(sans(10.0, 700.0)).color(p.muted)),
        };
        let index = i32::try_from(index).unwrap_or(i32::MAX - CARD_OCCURRENCE);
        self.image_slot(
            slot,
            "thumbnail",
            key,
            CARD_OCCURRENCE + index,
            described(attachment),
        )
    }

    fn attachment_actions(&self, attachment: &PostAttachment, card: Option<&Card>) -> El {
        let p = self.p;
        let enabled = self.chat.may_transfer();
        let key = Key::full(&self.row.id, &attachment.id);
        let mut actions = row().gap(5.0);
        if attachment.previewable {
            let key = key.clone();
            // A failed save shows in the card too, and its button then hides it.
            let open = card.is_some_and(|card| card.shows != CardContent::Saving);
            actions = actions.child(pill(
                &format!("preview-{}-{}", key.post, key.attachment),
                None,
                if open { "Hide preview" } else { "Show preview" },
                false,
                enabled,
                p,
                move |s: &mut AppState, tx: &mut Tx| {
                    hold(s, tx);
                    s.chat(|chat, _| chat.toggle_preview(&key.post, &key.attachment));
                },
            ));
        }
        actions.child(pill(
            &format!("save-{}-{}", key.post, key.attachment),
            None,
            "Save file",
            false,
            enabled,
            p,
            move |s: &mut AppState, tx: &mut Tx| save(s, &key, tx),
        ))
    }

    /// What the open card shows below its details.
    fn card_content(&self, attachment: &PostAttachment, card: Option<&Card>) -> El {
        let p = self.p;
        let content = col().w_full();
        match card.map(|card| &card.shows) {
            None => content,
            Some(CardContent::Saving) => content.child(busy("Downloading…", p)),
            Some(CardContent::SaveFailed(error)) => {
                content.child(announced(body(error.clone(), 13.0, p.secondary)))
            }
            Some(CardContent::Preview) => {
                let key = Key::full(&self.row.id, &attachment.id);
                match self.chat.image(&key) {
                    ImageState {
                        image: Some(image),
                        aspect,
                        ..
                    } => content.child(self.preview(key, &image, aspect, described(attachment))),
                    state if state.busy => content.child(busy("Loading preview…", p)),
                    state if !state.status.is_empty() => {
                        content.child(announced(body(state.status, 13.0, p.secondary)))
                    }
                    _ => content.child(announced(body(
                        "No image preview is available.",
                        13.0,
                        p.secondary,
                    ))),
                }
            }
        }
    }

    fn preview(&self, key: Key, image: &Pixels, aspect: f32, label: &str) -> El {
        // The card's padding and border are outside the image.
        let width = self.width - 18.0;
        action_surface(
            rune::el()
                .w_full()
                .h(IMAGE_HEIGHT.min(width * aspect))
                .pixels_fit(image, SurfaceFit::Fit),
            &format!("open-{}-{}", key.post, key.attachment),
            &format!("Open image: {label}"),
            self.chat.live(),
            self.p,
            move |s: &mut AppState| {
                s.chat(|chat, _| chat.open_image(&key.post, &key.attachment));
            },
        )
    }
}

fn described(attachment: &PostAttachment) -> &str {
    if attachment.description.is_empty() {
        &attachment.name
    } else {
        &attachment.description
    }
}

fn busy(label: &str, p: &Palette) -> El {
    row()
        .h(24.0)
        .gap(8.0)
        .center_y()
        .child(spinner(18.0, p))
        .child(body(label, 13.0, p.secondary))
}

fn tag(label: &str, tint: Color, p: &Palette) -> El {
    row()
        .h(19.0)
        .px(6.0)
        .radius(9.5)
        .fill(tint.alpha(if p.dark { 0.13 } else { 0.09 }))
        .center()
        .child(text(label.to_owned()).font(sans(11.0, 700.0)).color(tint))
}

fn attachments_toggle(sequence: u64, count: usize, open: bool, width: f32, p: &Palette) -> El {
    let badge = match count {
        0..=9 => 22.0,
        10..=99 => 28.0,
        _ => 34.0,
    };
    let state = if open { "expanded" } else { "collapsed" };
    let boxed = |glyph: El, side: f32| row().size(side, side).center().child(glyph);
    action_surface(
        row()
            .w(width.min(190.0))
            .h(32.0)
            .radius(16.0)
            .px(9.0)
            .gap(6.0)
            .center_y()
            .child(boxed(
                icon(&icons::PAPERCLIP, 16.0).color(p.secondary),
                18.0,
            ))
            .child(
                text("Attachments")
                    .font(sans(13.0, 400.0))
                    .color(p.secondary)
                    .truncate()
                    .min_w(0.0)
                    .pr(BLOCK_ROUNDING),
            )
            .child(
                row()
                    .size(badge, 20.0)
                    .radius(10.0)
                    .fill(p.pill_tint)
                    .center()
                    .child(
                        text(count.to_string())
                            .font(sans(12.0, 700.0))
                            .color(p.secondary),
                    ),
            )
            .child(boxed(
                icon(&icons::CHEVRON_DOWN, 12.0)
                    .key(format!("attachments-{sequence}-chevron"))
                    .color(p.secondary)
                    .rotate(if open { std::f32::consts::PI } else { 0.0 })
                    .rotate_motion(theme::FEEDBACK),
                16.0,
            )),
        &format!("attachments-{sequence}"),
        &format!("Attachments, {count}, {state}"),
        true,
        p,
        move |s: &mut AppState, tx: &mut Tx| {
            hold(s, tx);
            s.chat(|chat, _| chat.toggle_attachments(sequence));
        },
    )
    .expanded(open)
}

/// The look of one styled range in text of `size` and `color`. A link keeps its own colour and
/// underline whatever the author asked for, so none is invisible.
fn text_span(range: &Range<usize>, inline: &Inline, size: f32, color: Color, p: &Palette) -> Span {
    let mut span = Span::new(range.start, range.end);
    if inline.bold {
        span = span.weight(700.0);
    }
    if inline.italic {
        span = span.italic();
    }
    if inline.code {
        span = span.mono().size(size * 0.85).bg(p.code_chip().0, 0.0);
    }
    if let Some([r, g, b, a]) = inline.color {
        span = span.color(Color::srgba_u8(r, g, b, a));
    }
    if inline.underline {
        span = span.underline(color);
    }
    if inline.link.is_some() {
        span = span.color(p.accent).underline(p.accent);
    }
    span
}

/// Selectable Rune rich text for a projected Markdown run list.
pub fn rich_text(value: &Rich, size: f32, mono_face: bool, color: Color, p: &Palette) -> El {
    let mut spans = Vec::new();
    let mut strikes = Vec::new();
    let mut rings = Vec::new();
    let mut links = Vec::new();
    for (range, inline) in &value.runs {
        if inline.code {
            rings.push((range.start, range.end, p.code_chip().1));
        }
        if let Some(link) = &inline.link {
            links.push(Link::new(range.clone(), link.clone()));
        }
        if inline.strike {
            strikes.push((range.start, range.end, None));
        }
        spans.push(text_span(range, inline, size, color, p));
    }
    let font = if mono_face {
        mono(size, 400.0)
    } else {
        sans(size, 400.0)
    };
    let mut element = rich(value.text.clone(), spans)
        .min_h(block_line(&font))
        .pb(BLOCK_ROUNDING)
        .font(font)
        .color(color)
        .wrap_anywhere()
        .selectable(true)
        .strikes(strikes)
        .span_radius(4.0);
    for (start, end, ring) in rings {
        element = element.span_ring(start, end, ring, 1.0);
    }
    for link in links {
        element = element.link(link);
    }
    element.on_link(follow_link)
}

fn follow_link(s: &mut AppState, link: &str, tx: &mut Tx) {
    if link.starts_with("bkpr-inline:") {
        follow_caption(s, link, tx);
        return;
    }
    match external_link_url(link) {
        Some(url) => {
            if tx.open_url(&url).is_err() {
                s.model.show_toast("Could not open link");
            }
        }
        None => s
            .model
            .show_toast("Only http and https links open from chat."),
    }
}

/// Show the image an attachment caption names in its card, or save another file.
fn follow_caption(s: &mut AppState, action: &str, tx: &mut Tx) {
    let Some(chat) = s.model.chat.as_ref().filter(|chat| chat.may_transfer()) else {
        return;
    };
    let Some((row, attachment)) = chat.caption(action) else {
        return;
    };
    let key = Key::full(&row.id, &attachment.id);
    if attachment.previewable {
        s.chat(|chat, _| chat.reveal_preview(&key.post, &key.attachment));
    } else {
        save(s, &key, tx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bkpr_mobile_core::chat_markdown::InlineText;

    #[test]
    fn authored_colors_keep_their_alpha_but_never_hide_a_link() {
        let p = Palette::with(true, crate::appearance::defaults());
        let source = concat!(
            r##"<font color="#ff000080">half</font>"##,
            r##"<font color="transparent">[site](https://example.test)</font>"##,
        );
        let value = Rich::from_markdown(source).expect("supported");
        let looks = value.runs.iter().map(|(range, inline)| {
            let span = text_span(range, inline, 15.0, p.ink, &p);
            (&value.text[range.clone()], span.color, span.underline)
        });
        let half = Color::srgba_u8(255, 0, 0, 128);
        assert_eq!(
            looks.collect::<Vec<_>>(),
            [
                ("half", Some(half), None),
                ("site", Some(p.accent), Some(p.accent)),
            ]
        );
    }
}
