//! Markdown tables (`markdown-table.slint`): a ruled grid sized by its content, scrolling
//! sideways across the whole screen when it is wider than the text column.

use super::post::{GUTTER, rich_text};
use crate::app::AppState;
use crate::markdown::ChatBlock;
use crate::theme::Palette;
use bkpr_mobile_core::chat_markdown::ChatTableAlignment;
use rune::{Align, El, GridTrack, Live, ScrollPos, Tx, col};

/// Widest table column.
const COLUMN: f32 = 252.0;
/// Width of the rules.
const RULE: f32 = 1.0;

/// Horizontal scroll state of one table.
#[derive(Clone)]
pub struct TableScroll {
    /// Points the table reaches past its viewport.
    pub overflow: f32,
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

/// The table of `block`, keyed `key`, in a text column `width` wide.
pub fn table(s: &AppState, key: String, block: &ChatBlock, width: f32, p: &Palette) -> El {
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
                    .child(rich_text(&cell.text, 14.0, false, p.ink, p).align(align)),
            );
        }
    }
    let scroll = s.tables.get(&key).filter(|scroll| scroll.overflow > 0.0);
    let observed = key.clone();
    let mut table = col().key(key.clone()).w_full().child(
        // The clip is the screen's edge, not the text column's.
        col()
            .key("table-viewport")
            .role("region")
            .label(if scroll.is_some() {
                "Horizontally scrollable table"
            } else {
                "Table"
            })
            .mx(-GUTTER)
            .scroll_x()
            .on_scroll_offset_state(move |s: &mut AppState, at: ScrollPos, tx: &mut Tx| {
                scrolled(s, &observed, width, at, tx);
            })
            .child(rune::row().px(GUTTER).child(grid)),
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

fn scrolled(s: &mut AppState, key: &str, width: f32, at: ScrollPos, tx: &mut Tx) {
    let overflow = at.max[0].max(0.0);
    let known = s.tables.get(key);
    let changed =
        known.is_none_or(|known| known.overflow != overflow || known.viewport != at.viewport[0]);
    if changed {
        s.tables.insert(
            key.to_owned(),
            TableScroll {
                overflow,
                viewport: at.viewport[0],
                indicator: known.map_or_else(|| Live::new([0.0; 2]), |k| k.indicator.clone()),
            },
        );
    }
    let scroll = &s.tables[key];
    if overflow > 0.0 {
        let travel = width - scroll.indicator_width(width);
        let fraction = (at.offset[0] / overflow).clamp(0.0, 1.0);
        scroll.indicator.set([fraction * travel, 0.0]);
    }
    if !changed {
        tx.live_only();
    }
}
