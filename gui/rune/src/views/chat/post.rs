//! Posts of the transcript: header, tags, Markdown blocks and attachments.

use super::table::table;
use super::{form, hold, save, widget};
use crate::app::AppState;
use crate::chat::{Card, CardContent, Chat, Row, card_key, post_key};
use crate::fonts::block_line;
use crate::icons;
use crate::markdown::{ChatBlock, Inline, Rich};
use crate::motion;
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
use bkpr_protocol::channels::{Participant, ParticipantKind};
use rune::{
    Align, Color, El, IntersectionEntry, IntersectionSpec, Link, Pixels, Span, SurfaceFit, Tx, col,
    icon, memo, rich, row, text,
};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

/// Side margin of the transcript's text.
pub const GUTTER: f32 = 18.0;
/// Inset shared by post content and tables that can scroll to the screen edge.
pub(super) const POST_INSET: f32 = 12.0;

/// The width inside the transcript margins, before a post's text inset.
pub(crate) fn column_width(viewport: f32) -> f32 {
    viewport - 2.0 * GUTTER
}

/// Tallest image inside a post.
const IMAGE_HEIGHT: f32 = 260.0;
/// Side of an attachment thumbnail.
const THUMBNAIL: f32 = 56.0;
/// Image occurrences of attachment cards start here, after those of the post's body.
const CARD_OCCURRENCE: i32 = 100_000;
const CONTENT: &str = "post-content";
const BLOCKS: &str = "blocks";
const HEADER: &str = "header";

/// The post's prose and inline content, independent of the author header and dividers.
pub(super) fn body_path(post: &str) -> String {
    format!("{post}/{CONTENT}/{BLOCKS}")
}

/// Who wrote the post, at its top.
pub(super) fn author_path(post: &str) -> String {
    format!("{post}/{CONTENT}/{HEADER}")
}

/// What a post reads from the chat besides its own content.
struct Context<'a> {
    s: &'a AppState,
    chat: &'a Chat,
    row: &'a Row,
    width: f32,
    p: &'a Palette,
    follow_up: bool,
    text_scale: f32,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Placement {
    AfterDay,
    Turn,
    Divided,
    FollowUp,
}

/// Lay out the visible history in order, preserving a separate keyed root for every message.
pub(super) fn transcript<'a>(
    s: &'a AppState,
    chat: &'a Chat,
    viewport_width: f32,
    p: &'a Palette,
    text_scale: f32,
) -> impl Iterator<Item = El> + 'a {
    let width = column_width(viewport_width) - 2.0 * POST_INSET;
    let mut previous: Option<&Row> = None;
    let arriving = s.chat_arrivals.sequences(chat);
    chat.rows().flat_map(move |message| {
        let earlier = previous.replace(message);
        let date = message.timestamp.as_ref().map(|time| time.date_naive());
        let day = date.filter(|&date| {
            earlier.is_none_or(|earlier| {
                earlier
                    .timestamp
                    .as_ref()
                    .is_none_or(|time| time.date_naive() != date)
            })
        });
        let placement = match earlier {
            _ if day.is_some() => Placement::AfterDay,
            Some(earlier) if follows(message, earlier) => Placement::FollowUp,
            Some(earlier) if !human(earlier) && !human(message) => Placement::Divided,
            _ => Placement::Turn,
        };
        let day = day.map(|date| {
            row()
                .key(format!("day-{}", message.sequence))
                .no_scroll_anchor()
                .mount_whole()
                .transition(rune::Transition::none())
                .w_full()
                .pt(if earlier.is_some() { 14.0 } else { 0.0 })
                .pb(7.0)
                .gap(11.0)
                .center_y()
                .child(rune::el().h(1.0).grow(1.0).fill(p.rule))
                .child(
                    text(date.format("%b %-d").to_string())
                        .font(sans(11.5 * text_scale, 700.0))
                        .color(p.muted),
                )
                .child(rune::el().h(1.0).grow(1.0).fill(p.rule))
        });
        let context = Context {
            s,
            chat,
            row: message,
            width,
            p,
            follow_up: placement == Placement::FollowUp,
            text_scale,
        };
        let enters = arriving
            .is_some_and(|(first, end)| first < message.sequence && message.sequence <= end);
        let version = (context.version(), enters);
        let post = memo(post_key(message.sequence), version, || {
            let post = context.view();
            if enters {
                motion::message(post)
            } else {
                post.mount_whole().transition(rune::Transition::none())
            }
        });
        day.into_iter()
            .chain(leading(message.sequence, placement, p))
            .chain(std::iter::once(post))
    })
}

fn leading(sequence: u64, placement: Placement, p: &Palette) -> Option<El> {
    let (space, divided) = match placement {
        Placement::AfterDay => return None,
        Placement::Turn => (8.0, false),
        Placement::Divided => (8.0, true),
        Placement::FollowUp => (0.0, true),
    };
    Some(
        col()
            .key(format!("post-leading-{sequence}"))
            .no_scroll_anchor()
            .mount_whole()
            .transition(rune::Transition::none())
            .w_full()
            .px(POST_INSET)
            .pt(space)
            .children(divided.then(|| rune::el().w_full().h(1.0).fill(p.rule))),
    )
}

fn human(message: &Row) -> bool {
    message
        .author_identity
        .as_ref()
        .is_some_and(|author| author.kind == ParticipantKind::User)
}

fn follows(message: &Row, previous: &Row) -> bool {
    let (Some(author), Some(last_author)) = (&message.author_identity, &previous.author_identity)
    else {
        return false;
    };
    author.kind == ParticipantKind::Agent
        && author == last_author
        && message.author == previous.author
        && previous.sequence.checked_add(1) == Some(message.sequence)
        && message.coordinator == previous.coordinator
        && message.intent == PostIntent::Note
        && message.form.is_none()
        && message.answer.is_none()
        && !message.reply
        && !message.source
        && message.attachments.is_empty()
        && matches!(message.body.as_slice(), [block] if block.kind == ChatBlockKind::Prose && block.blank_lines == 0)
        && message
            .timestamp
            .as_ref()
            .zip(previous.timestamp.as_ref())
            .is_some_and(|(now, then)| {
                now.date_naive() == then.date_naive()
                    && (0..=300_000).contains(&(now.timestamp_millis() - then.timestamp_millis()))
            })
}

fn timestamp(message: &Row, p: &Palette, text_scale: f32) -> Option<El> {
    let time = message.timestamp.as_ref()?;
    Some(
        text(time.format("%H:%M").to_string())
            .key("time")
            .label(time.format("%b %-d · %H:%M").to_string())
            .font(sans(12.0 * text_scale, 400.0))
            .color(p.muted),
    )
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
            (
                self.width.to_bits(),
                self.text_scale.to_bits(),
                self.follow_up,
            ),
            self.chat.live(),
            self.chat.may_transfer(),
            self.chat.expanded.contains(&self.row.sequence),
            self.s.tables.epoch(),
            &self.row.id,
            self.row.body.len(),
        )
            .hash(&mut hash);
        self.row
            .author_identity
            .as_ref()
            .map(|author| {
                (
                    author.id.as_ref(),
                    author.kind as u8,
                    author.harness.map(|kind| kind.as_str()),
                    author
                        .model
                        .as_deref()
                        .map(|model| (model.kind as u8, &model.id, &model.provider, &model.label)),
                )
            })
            .hash(&mut hash);
        form::hash_view(self.s, self.chat, self.row, &mut hash);
        self.row.coordinator.hash(&mut hash);
        for recipient in &self.row.recipients {
            recipient.hash(&mut hash);
            if recipient.name_at_commit.is_none() {
                self.chat.member_name(&recipient.id).hash(&mut hash);
            }
        }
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
        let p = self.p;
        let post = col().w_full();
        let mut content = col().key(CONTENT).mount_whole().w_full().px(POST_INSET);
        if self.follow_up {
            let block = self.block(0, &self.row.body[0]);
            let time = timestamp(self.row, p, self.text_scale);
            let line = if self.width < 120.0 * self.text_scale {
                col()
                    .w_full()
                    .gap(3.0)
                    .child(block)
                    .child(row().w_full().justify_end().children(time))
            } else {
                row()
                    .w_full()
                    .gap(8.0)
                    .items_start()
                    .child(block.grow(1.0).min_w(0.0).shrink())
                    .children(time)
            };
            return post.child(
                content
                    .py(7.0)
                    .gap(3.0)
                    .children(self.recipients())
                    .child(line.key(BLOCKS)),
            );
        }
        if let Some(answer) = &self.row.answer {
            return post.py(4.0).child(form::answer_line(
                self.chat,
                self.row,
                answer,
                timestamp(self.row, p, self.text_scale),
                || self.blocks(),
                p,
                self.text_scale,
            ));
        }
        content = content.py(11.0).gap(5.0);
        if human(self.row) {
            let (_, face, rim) = p.chat_user();
            content = content.child(
                rune::el()
                    .key("user-backing")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .radius(14.0)
                    .fill(face)
                    .border(1.0, rim)
                    .a11y_hidden(),
            );
        }
        post.child(self.message(content))
    }

    fn message(&self, mut post: El) -> El {
        let (row, p) = (self.row, self.p);
        post = post.child(self.header());
        let tags = self.tags();
        if !tags.is_empty() {
            post = post.child(
                rune::row()
                    .key("tags")
                    .w_full()
                    .gap(5.0)
                    .flex_wrap()
                    .children(tags),
            );
        }
        post = post.children(self.recipients());
        if !row.body.is_empty() {
            post = post.child(self.blocks());
        }
        if let Some(form) = &row.form {
            let (s, chat) = (self.s, self.chat);
            post = post.child(form::card(s, chat, row, form, p, self.text_scale));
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
            self.text_scale,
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

    fn blocks(&self) -> El {
        col().key(BLOCKS).w_full().children(
            (self.row.body.iter().enumerate()).map(|(index, block)| self.block(index, block)),
        )
    }

    fn header(&self) -> El {
        const GAP: f32 = 8.0;
        const MARK: f32 = 17.0;

        let (message, p) = (self.row, self.p);
        let author = message.author_identity.as_ref();
        let (ink, mark) = match author.map(|author| (author.kind, author)) {
            Some((ParticipantKind::User, _)) => {
                let ink = p.chat_user().0;
                (
                    ink,
                    Some(icon(&icons::PERSON, MARK).color(ink).a11y_hidden()),
                )
            }
            Some((ParticipantKind::Agent, author)) => {
                let ink = p.chat_agent(author.id.as_ref());
                (
                    ink,
                    author.harness.map(|harness| {
                        icons::harness(harness, MARK, ink, p.dark).label(harness.display_name())
                    }),
                )
            }
            _ => (p.ink, None),
        };
        let name_size = 13.5 * self.text_scale;
        let name_cap = self.width * 0.42;
        let font = mono(name_size, 700.0);
        let model = author.and_then(|author| author.model.as_deref());
        let mark_room = mark.as_ref().map_or(0.0, |_| MARK + GAP);
        let mut name = text(message.author.clone())
            .key("author")
            .min_h(block_line(&font))
            .font(font)
            .color(ink)
            .truncate()
            .shrink()
            .min_w(0.0);
        if model.is_some() {
            name = name.max_w(name_cap).shrink_by(0.0);
        }
        let identity = row()
            .key("identity")
            .gap(GAP)
            .center_y()
            .grow(1.0)
            .min_w(0.0)
            .children(mark.map(|mark| mark.key("author-mark")))
            .child(name)
            .children(model.map(|model| {
                text(model.display_name().to_owned())
                    .key("author-model")
                    .font(sans(12.0 * self.text_scale, 400.0))
                    .color(p.muted)
                    .truncate()
                    .shrink()
                    .min_w(0.0)
            }));
        let badge = message.coordinator.then(|| {
            let font = sans(11.0 * self.text_scale, 700.0);
            row()
                .key("coordinator")
                .min_h(block_line(&font) + 2.0)
                .px(6.0)
                .center()
                .radius(5.0)
                .fill(p.pill_tint)
                .border(1.0, p.rule)
                .child(text("Coordinator").font(font).color(p.ink))
        });
        let clock = timestamp(message, p, self.text_scale);
        let header = row().w_full().gap(GAP).center_y();
        let mut one_line = (if badge.is_some() { 165.0 } else { 107.0 }
            + if model.is_some() { 100.0 } else { 0.0 })
            * self.text_scale;
        if model.is_some() {
            // Reserve the protected name and a readable model prefix before keeping the
            // accessories inline. Bytes conservatively budget fallback glyphs without shaping.
            let name_room = (message.author.len() as f32 * name_size * 0.61)
                .ceil()
                .min(name_cap);
            let model_room = GAP + 40.0 * self.text_scale;
            let badge_room = badge
                .as_ref()
                .map_or(0.0, |_| GAP + 12.0 + 76.0 * self.text_scale);
            let clock_room = clock.as_ref().map_or(0.0, |_| GAP + 40.0 * self.text_scale);
            one_line = one_line.max(mark_room + name_room + model_room + badge_room + clock_room);
        }
        if self.width < one_line && (badge.is_some() || clock.is_some()) {
            col()
                .key(HEADER)
                .w_full()
                .gap(3.0)
                .child(header.child(identity))
                .child(
                    row()
                        .w_full()
                        .gap(GAP)
                        .center_y()
                        .justify_end()
                        .flex_wrap()
                        .children(badge)
                        .child(rune::el().grow(1.0))
                        .children(clock),
                )
        } else {
            header
                .key(HEADER)
                .child(identity.children(badge))
                .children(clock)
        }
    }

    fn recipients(&self) -> Option<El> {
        let line = self.row.recipient_line(|id| self.chat.member_name(id))?;
        Some(
            body(line, 12.0 * self.text_scale, self.p.secondary)
                .key("recipients")
                .w_full(),
        )
    }

    fn tags(&self) -> Vec<El> {
        let (row, p) = (self.row, self.p);
        let intent = match row.intent {
            PostIntent::Report => Some(("Report", p.green)),
            // The card says so itself.
            PostIntent::Question if row.form.is_some() => None,
            PostIntent::Question => Some(("Question", p.amber)),
            PostIntent::Note => None,
        };
        intent
            .into_iter()
            .chain(row.reply.then_some(("Reply", p.secondary)))
            .chain(row.source.then_some(("Linked context", p.accent)))
            .chain(
                row.author_identity
                    .as_ref()
                    .is_some_and(|author| author.kind == ParticipantKind::System)
                    .then_some(("Bkpr event", p.secondary)),
            )
            .map(|(label, tint)| tag(label, tint, p, self.text_scale))
            .collect()
    }

    fn block(&self, index: usize, block: &ChatBlock) -> El {
        let p = self.p;
        let prose = |size, color| {
            rich_text(
                &block.text,
                &self.row.mentions,
                size * self.text_scale,
                false,
                color,
                p,
            )
        };
        let element = match block.kind {
            ChatBlockKind::Rule => rune::el().w_full().h(1.0).fill(p.rule),
            ChatBlockKind::Table => table(self.s, self.row, index, self.width, p, self.text_scale),
            ChatBlockKind::Image => self.image(block),
            ChatBlockKind::Widget => self.widget(block),
            ChatBlockKind::Code => col()
                .w_full()
                .radius(theme::TILE_RADIUS)
                .fill(p.inset)
                .px(9.0)
                .py(8.0)
                .child(rich_text(
                    &block.text,
                    &self.row.mentions,
                    13.0 * self.text_scale,
                    true,
                    p.ink,
                    p,
                )),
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
        widget::inline(
            self.s,
            key,
            &block.label,
            attachment,
            self.width + 2.0 * POST_INSET,
            self.p,
        )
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
                let line = |label: &str| {
                    body(label.to_owned(), 13.0 * self.text_scale, p.secondary).align(Align::Center)
                };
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
                    .font(mono(14.0 * self.text_scale, 400.0))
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
                        .font(sans(14.0 * self.text_scale, 700.0))
                        .color(p.ink)
                        .wrap_anywhere()
                        .grow(1.0)
                        .min_w(0.0),
                ),
            )
            .child(
                text(attachment.size.clone())
                    .font(sans(12.0 * self.text_scale, 400.0))
                    .color(p.secondary),
            );
        if !attachment.description.is_empty() {
            details = details.child(
                body(
                    attachment.description.clone(),
                    13.0 * self.text_scale,
                    p.secondary,
                )
                .key("description"),
            );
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
        let mut actions = row().w_full().gap(5.0).flex_wrap();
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
            Some(CardContent::Saving) => content.child(busy("Downloading…", p, self.text_scale)),
            Some(CardContent::SaveFailed(error)) => content.child(announced(body(
                error.clone(),
                13.0 * self.text_scale,
                p.secondary,
            ))),
            Some(CardContent::Preview) => {
                let key = Key::full(&self.row.id, &attachment.id);
                match self.chat.image(&key) {
                    ImageState {
                        image: Some(image),
                        aspect,
                        ..
                    } => content.child(self.preview(key, &image, aspect, described(attachment))),
                    state if state.busy => {
                        content.child(busy("Loading preview…", p, self.text_scale))
                    }
                    state if !state.status.is_empty() => content.child(announced(body(
                        state.status,
                        13.0 * self.text_scale,
                        p.secondary,
                    ))),
                    _ => content.child(announced(body(
                        "No image preview is available.",
                        13.0 * self.text_scale,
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

fn busy(label: &str, p: &Palette, text_scale: f32) -> El {
    row()
        .min_h(24.0)
        .gap(8.0)
        .center_y()
        .child(spinner(18.0, p))
        .child(body(label, 13.0 * text_scale, p.secondary))
}

fn tag(label: &str, tint: Color, p: &Palette, text_scale: f32) -> El {
    let font = sans(11.0 * text_scale, 700.0);
    row()
        .min_h(19.0)
        .py(2.0)
        .px(6.0)
        .radius(9.5)
        .fill(tint.alpha(if p.dark { 0.13 } else { 0.09 }))
        .center()
        .child(text(label.to_owned()).font(font).color(tint))
}

fn attachments_toggle(
    sequence: u64,
    count: usize,
    open: bool,
    width: f32,
    p: &Palette,
    text_scale: f32,
) -> El {
    let badge = match count {
        0..=9 => 22.0,
        10..=99 => 28.0,
        _ => 34.0,
    };
    let state = if open { "expanded" } else { "collapsed" };
    let boxed = |glyph: El, side: f32| row().size(side, side).center().child(glyph);
    let font = sans(13.0 * text_scale, 400.0);
    let height = 32.0_f32.max(block_line(&font) + 8.0);
    action_surface(
        row()
            .w(width.min(190.0 * text_scale))
            .h(height)
            .radius(height / 2.0)
            .px(9.0)
            .gap(6.0)
            .center_y()
            .child(boxed(
                icon(&icons::PAPERCLIP, 16.0).color(p.secondary),
                18.0,
            ))
            .child(
                text("Attachments")
                    .font(font)
                    .color(p.secondary)
                    .truncate()
                    .min_w(0.0)
                    .pr(BLOCK_ROUNDING),
            )
            .child(
                row()
                    .size(badge * text_scale, 20.0 * text_scale)
                    .radius(10.0 * text_scale)
                    .fill(p.pill_tint)
                    .center()
                    .child(
                        text(count.to_string())
                            .font(sans(12.0 * text_scale, 700.0))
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
fn text_span(
    range: &Range<usize>,
    inline: &Inline,
    mentions: &[Participant],
    size: f32,
    color: Color,
    p: &Palette,
) -> Span {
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
    if let Some(participant) = inline.mention.and_then(|slot| mentions.get(slot)) {
        span = span.color(p.chat_name(participant));
    }
    span
}

/// Selectable Rune rich text for a projected Markdown run list of a post with these `mentions`.
pub fn rich_text(
    value: &Rich,
    mentions: &[Participant],
    size: f32,
    mono_face: bool,
    color: Color,
    p: &Palette,
) -> El {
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
        spans.push(text_span(range, inline, mentions, size, color, p));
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
            #[cfg(target_os = "android")]
            s.open_chat_web_link(&url, tx);
            #[cfg(not(target_os = "android"))]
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
            let span = text_span(range, inline, &[], 15.0, p.ink, &p);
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
