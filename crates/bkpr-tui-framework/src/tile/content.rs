use super::{Actions, Card, Dimensions, Icon, Interaction, Layout, MountedIcon};
use crate::{Rect, Role, ScaledGlyph, Theme, caption_prefix, text, text_width};
use bkpr_protocol::Frame;
use std::cell::Cell;

/// A card's sanitized header, two detail lines and shared action set.
pub struct Content<'a> {
    lines: [String; 3],
    actions: &'a Actions,
    scaled_icon: Option<ScaledGlyph>,
    icon_color: Option<[u8; 3]>,
    widths: (u16, u16),
    clipped: Cell<Clipped>,
}

#[derive(Clone, Copy, Default)]
struct Clipped {
    width: u16,
    indent: u16,
    ends: [(usize, u16); 3],
}

impl<'a> Content<'a> {
    /// Reserve a stable preview slot for the icon or image. When an image is
    /// present, the icon prefixes the header instead. Measure the labels once.
    pub fn new(lines: [String; 3], actions: &'a Actions, icon: Icon) -> Self {
        let scaled_icon = ScaledGlyph::new(0, 0, icon.glyph);
        let icon_width = scaled_icon.map_or(0, ScaledGlyph::native_width);
        let columns = lines
            .iter()
            .enumerate()
            .map(|(i, line)| {
                text_width(line)
                    + if i == 0 {
                        usize::from(icon_width + 1)
                    } else {
                        0
                    }
            })
            .max()
            .unwrap_or(0);
        let columns = u16::try_from(columns).unwrap_or(u16::MAX);
        let width = |n: u16| Dimensions::card(n.max(actions.width()), true).width;
        Self {
            lines,
            actions,
            scaled_icon,
            icon_color: icon.color,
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
        Layout::new(size, origin, clip, *self.actions, true)
    }

    /// Mount visible labels and the ordinary preview icon when no image is mounted.
    /// Its optional scaled replacement belongs to the same clipped cell surface.
    /// Finish the card with [`super::RenderContext::paint`] to apply its face and icon ink.
    pub fn mount(
        &self,
        cells: &mut Frame,
        layout: Layout,
        interaction: Interaction,
        theme: &Theme,
        image_mounted: bool,
        scaled: &mut Vec<ScaledGlyph>,
    ) -> Card {
        let mut card = Card::new(layout, cells);
        if !image_mounted && let Some(glyph) = self.scaled_icon {
            card.icon = layout
                .mount_icon(cells, glyph, theme, scaled)
                .zip(self.icon_color)
                .map(|(bounds, color)| MountedIcon { bounds, color });
        }
        let rows = [0, 1, 2].map(|i| layout.text_row(i));
        let Some(width) = rows.iter().flatten().map(|rect| rect.width).next() else {
            return card;
        };
        let icon_width = self.scaled_icon.map_or(0, ScaledGlyph::native_width);
        let indent = if (image_mounted || layout.preview_width == 0)
            && icon_width > 0
            && width > icon_width + 1
        {
            icon_width + 1
        } else {
            0
        };
        let mut clipped = self.clipped.get();
        if (clipped.width, clipped.indent) != (width, indent) {
            let ends = std::array::from_fn(|i| {
                let line = &self.lines[i];
                let width = width - if i == 0 { indent } else { 0 };
                let (prefix, used) = caption_prefix(line, width);
                let (prefix, used) = if prefix.len() < line.len() && used == width {
                    caption_prefix(prefix, width.saturating_sub(1))
                } else {
                    (prefix, used)
                };
                (prefix.len(), used)
            });
            clipped = Clipped {
                width,
                indent,
                ends,
            };
            self.clipped.set(clipped);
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
            let (byte, columns) = clipped.ends[i];
            let indent = if i == 0 { indent } else { 0 };
            let truncated = byte != self.lines[i].len();
            let start = usize::from(rect.x);
            let end = start + usize::from(indent + columns) + usize::from(truncated);
            if end > row.cells.len() {
                continue;
            }
            if indent > 0
                && let Some(glyph) = self.scaled_icon
            {
                text(
                    cells,
                    rect.x,
                    rect.y,
                    glyph.glyph().encode_utf8(&mut [0; 4]),
                    false,
                );
                card.icon = self.icon_color.map(|color| MountedIcon {
                    bounds: Rect {
                        width: icon_width,
                        ..rect
                    },
                    color,
                });
            }
            text(
                cells,
                rect.x + indent,
                rect.y,
                &self.lines[i][..byte],
                false,
            );
            if truncated {
                text(cells, rect.x + indent + columns, rect.y, "…", false);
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
