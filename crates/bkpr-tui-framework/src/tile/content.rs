use super::{Actions, Card, Dimensions, Interaction, Layout};
use crate::{Rect, Role, Theme, caption_prefix, text, text_width};
use bkpr_protocol::Frame;
use std::cell::Cell;

/// A card's sanitized header, two detail lines and shared action set.
pub struct Content<'a> {
    lines: [String; 3],
    actions: &'a Actions,
    preview: bool,
    widths: (u16, u16),
    clipped: Cell<(u16, [(usize, u16); 3])>,
}

impl<'a> Content<'a> {
    /// Measure static labels once. Reserve preview space even before its image is ready.
    pub fn new(lines: [String; 3], actions: &'a Actions, preview: bool) -> Self {
        let columns = lines.iter().map(|line| text_width(line)).max().unwrap_or(0);
        let columns = u16::try_from(columns).unwrap_or(u16::MAX);
        let width = |n: u16| Dimensions::card(n.max(actions.width()), preview).width;
        Self {
            lines,
            actions,
            preview,
            widths: (width(columns.min(24)), width(columns)),
            clipped: Cell::default(),
        }
    }

    /// Preferred packed and natural widths, including all controls and preview space.
    pub fn widths(&self) -> (u16, u16) {
        self.widths
    }

    /// Lay out this card inside the supplied viewport; return `None` when fully clipped.
    pub fn layout(&self, size: Dimensions, origin: (u16, i32), clip: Rect) -> Option<Layout> {
        Layout::new(size, origin, clip, *self.actions, self.preview)
    }

    /// Mount visible content and retain the original backdrop for subsequent face and action painting.
    pub fn mount(
        &self,
        cells: &mut Frame,
        layout: Layout,
        interaction: Interaction,
        theme: &Theme,
    ) -> Card {
        let card = Card::new(layout, cells);
        let rows = [0, 1, 2].map(|i| layout.text_row(i));
        let Some(width) = rows.iter().flatten().map(|rect| rect.width).next() else {
            return card;
        };
        let (cached_width, mut ends) = self.clipped.get();
        if cached_width != width {
            ends = self.lines.each_ref().map(|line| {
                let (prefix, used) = caption_prefix(line, width);
                let (prefix, used) = if prefix.len() < line.len() && used == width {
                    caption_prefix(prefix, width.saturating_sub(1))
                } else {
                    (prefix, used)
                };
                (prefix.len(), used)
            });
            self.clipped.set((width, ends));
        }
        let visible = if interaction.revealed(layout) { 1 } else { 3 };
        for (i, role) in [Role::Info, Role::Muted, Role::Secondary]
            .into_iter()
            .take(visible)
            .enumerate()
        {
            let Some(rect) = rows[i] else { continue };
            let Some(row) = cells.rows.get(usize::from(rect.y)) else {
                continue;
            };
            let (byte, columns) = ends[i];
            let truncated = byte != self.lines[i].len();
            let start = usize::from(rect.x);
            let end = start + usize::from(columns) + usize::from(truncated);
            if end > row.cells.len() {
                continue;
            }
            text(cells, rect.x, rect.y, &self.lines[i][..byte], false);
            if truncated {
                text(cells, rect.x + columns, rect.y, "…", false);
            }
            for cell in &mut cells.rows[usize::from(rect.y)].cells[start..end] {
                cell.style.clone_from(theme.style(role));
            }
        }
        card
    }
}

/// Pack complete cards with one gutter column. The final card on each row can use spare width.
/// Output stops when no more rows can be represented in cell coordinates.
pub fn pack(grid: &mut Vec<Rect>, width: u16, widths: impl ExactSizeIterator<Item = (u16, u16)>) {
    fn widen(grid: &mut [Rect], width: u16, natural: u16) {
        if let Some(item) = grid.last_mut() {
            item.width = item.width.max(natural.min(width - item.x));
        }
    }
    grid.clear();
    grid.reserve_exact(widths.len());
    let (mut x, mut y, mut last_width) = (0u16, 0u16, 0);
    for (packed, natural) in widths {
        let item_width = packed.min(width);
        if item_width > width - x {
            widen(grid, width, last_width);
            x = 0;
            y += Dimensions::HEIGHT;
            if y > u16::MAX - Dimensions::HEIGHT {
                return;
            }
        }
        grid.push(Rect {
            x,
            y,
            width: item_width,
            height: Dimensions::HEIGHT,
        });
        x = (x + item_width).saturating_add(1).min(width);
        last_width = natural;
    }
    widen(grid, width, last_width);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_packs_whole_cards_and_only_widens_row_end() {
        let mut grid = Vec::new();
        pack(
            &mut grid,
            58,
            [(22, 22), (31, 77), (19, 19), (19, 19), (19, 19)].into_iter(),
        );
        let bounds = |grid: &[Rect]| {
            grid.iter()
                .map(|r| (r.x, r.y, r.width, r.height))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            bounds(&grid),
            [
                (0, 0, 22, 3),
                (23, 0, 35, 3),
                (0, 3, 19, 3),
                (20, 3, 19, 3),
                (0, 6, 19, 3)
            ]
        );
        pack(&mut grid, 4, [(22, 22), (31, 77)].into_iter());
        assert_eq!(bounds(&grid), [(0, 0, 4, 3), (0, 3, 4, 3)]);
    }
}
