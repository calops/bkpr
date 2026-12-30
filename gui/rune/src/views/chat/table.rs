//! Markdown tables: a ruled grid sized by its content, scrolling
//! sideways across the whole screen when it is wider than the text column.

use super::post::{GUTTER, POST_INSET, rich_text};
use crate::app::AppState;
use crate::chat::{Chat, Row};
use crate::model::Occurrence;
use crate::theme::Palette;
use bkpr_foreground_transport::ChannelId;
use bkpr_mobile_core::chat_markdown::{ChatBlockKind, ChatTableAlignment};
use rune::{Align, El, GridTrack, Live, ScrollPos, Tx, col};
use std::collections::{HashMap, hash_map::Entry};
use std::rc::Rc;

/// Widest table column.
const COLUMN: f32 = 252.0;
/// Width of the rules.
const RULE: f32 = 1.0;

type Slot = (u64, usize);

/// Horizontal scroll measurements for wide tables in one channel's retained history window.
#[derive(Default)]
pub(crate) struct Tables {
    scope: Option<(Occurrence, ChannelId)>,
    epoch: u64,
    entries: HashMap<Slot, TableScroll>,
}

impl Tables {
    /// Retire the measurements of a channel that is no longer shown.
    pub(crate) fn follow(&mut self, chat: Option<&Chat>) {
        let next =
            chat.and_then(|chat| Some((chat.occurrence, &chat.reader.selected.as_ref()?.id)));
        let current = self
            .scope
            .as_ref()
            .map(|(visit, channel)| (*visit, channel));
        if current != next {
            self.scope = next.map(|(visit, channel)| (visit, channel.clone()));
            self.epoch += 1;
            self.entries.clear();
        }
    }

    /// Retire the measurements of posts that left the retained history.
    pub(crate) fn prune(&mut self, chat: &Chat) {
        self.entries
            .retain(|&slot, scroll| has_table(chat, slot, &scroll.post));
    }

    /// The selection occurrence owning the table view and its scroll callbacks.
    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    fn get(&self, row: &Row, index: usize) -> Option<&TableScroll> {
        self.entries
            .get(&(row.sequence, index))
            .filter(|scroll| scroll.post.as_ref() == row.id)
    }

    /// The measured overflow and viewport width for the post's memo version.
    pub(crate) fn geometry(&self, row: &Row, index: usize) -> Option<(u32, u32)> {
        let scroll = self.get(row, index)?;
        Some((scroll.overflow.to_bits(), scroll.viewport.to_bits()))
    }
}

fn has_table(chat: &Chat, (sequence, index): Slot, post: &str) -> bool {
    chat.reader
        .history
        .pages
        .iter()
        .find(|page| (page.first..=page.last).contains(&sequence))
        .and_then(|page| {
            let at = page
                .rows
                .binary_search_by_key(&sequence, |row| row.sequence)
                .ok()?;
            page.rows.get(at)
        })
        .is_some_and(|row| {
            row.id == post
                && row
                    .body
                    .get(index)
                    .is_some_and(|block| block.kind == ChatBlockKind::Table)
        })
}

struct TableScroll {
    post: Rc<str>,
    overflow: f32,
    viewport: f32,
    /// Offset of the scroll indicator, following the scroll without a rebuild.
    indicator: Live<[f32; 2]>,
}

impl TableScroll {
    fn indicator_width(&self, width: f32) -> f32 {
        (width * self.viewport / (self.viewport + self.overflow))
            .max(20.0)
            .min(width)
    }
}

/// The table in block `index` of `row`, in a text column `width` wide.
pub(super) fn table(
    s: &AppState,
    row: &Row,
    index: usize,
    width: f32,
    p: &Palette,
    text_scale: f32,
) -> El {
    let (block, mentions) = (&row.body[index], &row.mentions);
    let columns = block
        .table_rows
        .iter()
        .map(|row| row.cells.len())
        .max()
        .unwrap_or(0);
    let mut grid = col()
        .grid_columns(&vec![GridTrack::auto(); columns])
        .gap(RULE)
        .padding(RULE)
        .fill(p.rule);
    for (index, row) in block.table_rows.iter().enumerate() {
        for (column, cell) in row.cells.iter().enumerate() {
            let align = match cell.alignment {
                ChatTableAlignment::Left => Align::Start,
                ChatTableAlignment::Center => Align::Center,
                ChatTableAlignment::Right => Align::End,
            };
            grid = grid.child(
                col()
                    .grid_place(column, 1, index, 1)
                    .max_w(COLUMN)
                    .px(10.0)
                    .py(7.0)
                    .fill(if index == 0 {
                        p.table_heading()
                    } else {
                        p.card_face
                    })
                    .child(
                        rich_text(&cell.text, mentions, 14.0 * text_scale, false, p.ink, p)
                            .align(align),
                    ),
            );
        }
    }
    let scroll = s.tables.get(row, index);
    let epoch = s.tables.epoch();
    let slot = (row.sequence, index);
    let post: Rc<str> = row.id.as_str().into();
    let mut table = col().w_full().child(
        // The clip is the screen's edge, not the text column's.
        col()
            .key(format!(
                "table-viewport-{epoch}-{}-{post}-{index}",
                row.sequence
            ))
            .role("region")
            .label(if scroll.is_some() {
                "Horizontally scrollable table"
            } else {
                "Table"
            })
            .mx(-(GUTTER + POST_INSET))
            .scroll_x()
            .on_scroll_offset_state(move |s: &mut AppState, at: ScrollPos, tx: &mut Tx| {
                scrolled(s, epoch, slot, &post, width, at, tx);
            })
            .child(rune::row().px(GUTTER + POST_INSET).child(grid)),
    );
    if let Some(scroll) = scroll {
        table = table.pb(7.0).child(
            rune::el()
                .key("table-indicator")
                .pin(Some(0.0), None, None, Some(1.0))
                .w(scroll.indicator_width(width))
                .h(2.0)
                .radius(1.0)
                .fill(p.muted.alpha(0.55))
                .live_offset(&scroll.indicator),
        );
    }
    table
}

fn scrolled(
    s: &mut AppState,
    epoch: u64,
    slot: Slot,
    post: &Rc<str>,
    width: f32,
    at: ScrollPos,
    tx: &mut Tx,
) {
    if s.tables.scope.is_none() || s.tables.epoch() != epoch {
        tx.live_only();
        return;
    }
    let overflow = at.max[0].max(0.0);
    let scroll = match s.tables.entries.entry(slot) {
        Entry::Occupied(entry) => {
            if entry.get().post != *post {
                tx.live_only();
                return;
            }
            if overflow == 0.0 {
                entry.remove();
                return;
            }
            let scroll = entry.into_mut();
            if scroll.overflow == overflow && scroll.viewport == at.viewport[0] {
                tx.live_only();
            }
            scroll.overflow = overflow;
            scroll.viewport = at.viewport[0];
            scroll
        }
        Entry::Vacant(entry) => {
            // A callback from a disappearing post must not repopulate the cache.
            if overflow == 0.0
                || !s
                    .model
                    .chat
                    .as_ref()
                    .is_some_and(|chat| has_table(chat, slot, post))
            {
                tx.live_only();
                return;
            }
            entry.insert(TableScroll {
                post: Rc::clone(post),
                overflow,
                viewport: at.viewport[0],
                indicator: Live::new([0.0; 2]),
            })
        }
    };
    let travel = width - scroll.indicator_width(width);
    let fraction = (at.offset[0] / overflow).clamp(0.0, 1.0);
    scroll.indicator.set([fraction * travel, 0.0]);
}
